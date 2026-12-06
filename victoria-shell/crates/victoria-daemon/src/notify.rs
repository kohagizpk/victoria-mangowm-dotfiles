//! `org.freedesktop.Notifications`: store, D-Bus server and popup cards.
//!
//! * Notify (with `replaces_id`), CloseNotification, GetCapabilities and
//!   GetServerInformation; ActionInvoked and NotificationClosed signals with
//!   the spec's reasons (1 expired, 2 dismissed, 3 closed by call).
//! * History in memory: at most 100 entries and 1 MiB of text/metadata;
//!   decoded images are bounded and evicted least-recently-used first.
//! * Timeout -1 uses the preference (0 = persistent), 0 persists; critical
//!   urgency without an explicit timeout persists. DND hides normal popups,
//!   critical ones pass.
//! * Hover pauses a card: `remaining = deadline − now`; leaving resumes with
//!   `deadline = now + remaining`. One timer for the next deadline.
//!
//! The service lives as long as the daemon, even without a notifications
//! chip.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;

pub const MAX_ENTRIES: usize = 100;
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_IMAGE_SIDE: u32 = 96;
pub const MAX_POPUPS: usize = 5;
pub const PATH: &str = "/org/freedesktop/Notifications";
pub const NAME: &str = "org.freedesktop.Notifications";

pub const REASON_EXPIRED: u32 = 1;
pub const REASON_DISMISSED: u32 = 2;
pub const REASON_CLOSED: u32 = 3;

/// Premultiplied RGBA, already reduced to at most `MAX_IMAGE_SIDE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    /// Convert `image-data` (iiibiiay) to a small premultiplied RGBA image.
    pub fn from_hint(
        width: i32,
        height: i32,
        rowstride: i32,
        has_alpha: bool,
        bits: i32,
        channels: i32,
        data: &[u8],
    ) -> Option<Image> {
        if width <= 0 || height <= 0 || bits != 8 || !(channels == 3 || channels == 4) {
            return None;
        }
        let (w, h, stride, ch) = (
            width as usize,
            height as usize,
            rowstride as usize,
            channels as usize,
        );
        if w > 4096 || h > 4096 || rowstride <= 0 || stride < w * ch {
            return None;
        }
        let required = stride.checked_mul(h - 1)?.checked_add(w * ch)?;
        if data.len() < required {
            return None;
        }
        let scale = (w.max(h) as f64 / MAX_IMAGE_SIDE as f64).max(1.0);
        let ow = ((w as f64 / scale).round() as usize).max(1);
        let oh = ((h as f64 / scale).round() as usize).max(1);
        let mut rgba = Vec::with_capacity(ow * oh * 4);
        for y in 0..oh {
            let sy = ((y as f64 * scale) as usize).min(h - 1);
            for x in 0..ow {
                let sx = ((x as f64 * scale) as usize).min(w - 1);
                let i = sy * stride + sx * ch;
                let a = if has_alpha && ch == 4 {
                    data[i + 3]
                } else {
                    255
                };
                let pm = |c: u8| ((c as u16 * a as u16 + 127) / 255) as u8;
                rgba.extend_from_slice(&[pm(data[i]), pm(data[i + 1]), pm(data[i + 2]), a]);
            }
        }
        Some(Image {
            width: ow as u32,
            height: oh as u32,
            rgba,
        })
    }

    pub fn bytes(&self) -> usize {
        self.rgba.len()
    }
}

#[derive(Debug, Clone, Default)]
pub struct NotifyRequest {
    pub app_name: String,
    pub replaces_id: u32,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub actions: Vec<String>,
    pub urgency: u8,
    pub expire_timeout: i32,
    pub image: Option<Image>,
    pub transient: bool,
    pub resident: bool,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub id: u32,
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub actions: Vec<(String, String)>,
    pub urgency: u8,
    pub created: SystemTime,
    pub deadline: Option<Instant>,
    /// Paused (pointer over the card): time left.
    pub remaining: Option<Duration>,
    pub popup: bool,
    pub transient: bool,
    pub resident: bool,
    pub image: Option<Arc<Image>>,
    image_used: u64,
}

impl Entry {
    fn text_bytes(&self) -> usize {
        self.app_name.len()
            + self.app_icon.len()
            + self.summary.len()
            + self.body.len()
            + self
                .actions
                .iter()
                .map(|(k, l)| k.len() + l.len())
                .sum::<usize>()
            + 128
    }

    pub fn has_default_action(&self) -> bool {
        self.actions.iter().any(|(k, _)| k == "default")
    }
}

/// Strip simple markup (`<b>`, `<a href>`…) and decode basic entities.
pub fn plain_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[derive(Debug)]
pub struct Store {
    entries: VecDeque<Entry>,
    next_id: u32,
    tick: u64,
    pub dnd: bool,
    /// Preference for timeout -1, in seconds (0 = persistent).
    pub default_timeout_s: u32,
    pub images_enabled: bool,
}

impl Default for Store {
    fn default() -> Self {
        Store {
            entries: VecDeque::new(),
            next_id: 1,
            tick: 0,
            dnd: false,
            default_timeout_s: 3,
            images_enabled: true,
        }
    }
}

impl Store {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, id: u32) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    pub fn text_bytes(&self) -> usize {
        self.entries.iter().map(Entry::text_bytes).sum()
    }

    pub fn image_bytes(&self) -> usize {
        self.entries
            .iter()
            .filter_map(|e| e.image.as_ref())
            .map(|i| i.bytes())
            .sum()
    }

    fn timeout(&self, req: &NotifyRequest) -> Option<Duration> {
        match req.expire_timeout {
            t if t > 0 => Some(Duration::from_millis(t as u64)),
            0 => None,
            _ if req.urgency >= 2 => None,
            _ if self.default_timeout_s == 0 => None,
            _ => Some(Duration::from_secs(self.default_timeout_s as u64)),
        }
    }

    /// Returns the id and whether an existing entry was replaced.
    pub fn notify(&mut self, req: NotifyRequest, now: Instant) -> (u32, bool) {
        self.tick += 1;
        let deadline = self.timeout(&req).map(|d| now + d);
        let popup = !self.dnd || req.urgency >= 2;
        let mut actions = Vec::new();
        for pair in req.actions.chunks(2) {
            if let [key, label] = pair {
                actions.push((clip(key, 64), clip(&plain_text(label), 128)));
            }
        }
        actions.truncate(8);
        let image = if self.images_enabled {
            req.image.map(Arc::new)
        } else {
            None
        };
        let replaced = req.replaces_id != 0 && self.entries.iter().any(|e| e.id == req.replaces_id);
        let id = if replaced {
            req.replaces_id
        } else {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            id
        };
        let entry = Entry {
            id,
            app_name: clip(&req.app_name, 256),
            app_icon: clip(&req.app_icon, 512),
            summary: clip(&plain_text(&req.summary), 1024),
            body: clip(&plain_text(&req.body), 16 * 1024),
            actions,
            urgency: req.urgency.min(2),
            created: SystemTime::now(),
            deadline,
            remaining: None,
            popup,
            transient: req.transient,
            resident: req.resident,
            image,
            image_used: self.tick,
        };
        if replaced {
            if let Some(slot) = self.entries.iter_mut().find(|e| e.id == id) {
                *slot = entry;
            }
        } else {
            self.entries.push_front(entry);
        }
        self.enforce_limits();
        (id, replaced)
    }

    fn enforce_limits(&mut self) {
        while self.entries.len() > MAX_ENTRIES
            || (self.text_bytes() > MAX_TEXT_BYTES && self.entries.len() > 1)
        {
            self.entries.pop_back();
        }
        while self.image_bytes() > MAX_IMAGE_BYTES {
            let oldest = self
                .entries
                .iter_mut()
                .filter(|e| e.image.is_some())
                .min_by_key(|e| e.image_used);
            match oldest {
                Some(e) => e.image = None,
                None => break,
            }
        }
    }

    /// Remove an entry (CloseNotification, dismiss). False when unknown.
    pub fn close(&mut self, id: u32) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.id != id);
        before != self.entries.len()
    }

    /// The popup timed out: hide it, keep it in history unless transient.
    pub fn expire(&mut self, now: Instant) -> Vec<u32> {
        let mut expired = Vec::new();
        for e in self.entries.iter_mut() {
            if e.remaining.is_none() && e.deadline.is_some_and(|d| d <= now) {
                e.deadline = None;
                if e.popup {
                    e.popup = false;
                }
                expired.push(e.id);
            }
        }
        self.entries
            .retain(|e| !(e.transient && expired.contains(&e.id)));
        expired
    }

    pub fn pause(&mut self, id: u32, now: Instant) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
            if let (Some(deadline), None) = (e.deadline, e.remaining) {
                e.remaining = Some(deadline.saturating_duration_since(now));
            }
        }
    }

    pub fn resume(&mut self, id: u32, now: Instant) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
            if let Some(rem) = e.remaining.take() {
                e.deadline = Some(now + rem);
            }
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.entries
            .iter()
            .filter(|e| e.remaining.is_none())
            .filter_map(|e| e.deadline)
            .min()
    }

    pub fn popups(&self) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| e.popup)
            .take(MAX_POPUPS)
            .collect()
    }

    pub fn hide_popup(&mut self, id: u32) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
            e.popup = false;
            e.deadline = None;
            e.remaining = None;
        }
    }

    pub fn clear(&mut self) -> Vec<u32> {
        let ids = self.entries.iter().map(|e| e.id).collect();
        self.entries.clear();
        ids
    }

    pub fn snapshot(&self) -> Value {
        Value::Array(
            self.entries
                .iter()
                .map(|e| {
                    let created = e
                        .created
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    json!({
                        "id": e.id,
                        "app": e.app_name,
                        "icon": e.app_icon,
                        "summary": e.summary,
                        "body": e.body,
                        "urgency": e.urgency,
                        "actions": e.actions.iter().map(|(k, l)| json!({"key": k, "label": l})).collect::<Vec<_>>(),
                        "created_unix": created,
                        "popup": e.popup,
                        "image": e.image.is_some(),
                    })
                })
                .collect(),
        )
    }
}

// ---------------------------------------------------------------------------
// D-Bus server (runs on the D-Bus thread)
// ---------------------------------------------------------------------------

pub type SharedStore = Arc<Mutex<Store>>;

#[derive(Debug, Clone)]
pub enum NotifyCmd {
    /// Emit NotificationClosed.
    Closed { id: u32, reason: u32 },
    /// Emit ActionInvoked.
    Action { id: u32, key: String },
}

pub struct Server {
    pub store: SharedStore,
    pub events: crate::EventSender,
}

fn hint_image(hints: &HashMap<String, OwnedValue>) -> Option<Image> {
    for key in ["image-data", "image_data", "icon_data"] {
        let Some(v) = hints.get(key) else { continue };
        let Ok(owned) = v.try_clone() else { continue };
        type Raw = (i32, i32, i32, bool, i32, i32, Vec<u8>);
        if let Ok((w, h, stride, alpha, bits, ch, data)) = Raw::try_from(owned) {
            return Image::from_hint(w, h, stride, alpha, bits, ch, &data);
        }
    }
    None
}

fn hint_bool(hints: &HashMap<String, OwnedValue>, key: &str) -> bool {
    hints
        .get(key)
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let urgency = hints
            .get("urgency")
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(1);
        let req = NotifyRequest {
            app_name,
            replaces_id,
            app_icon,
            summary,
            body,
            actions,
            urgency,
            expire_timeout,
            image: hint_image(&hints),
            transient: hint_bool(&hints, "transient"),
            resident: hint_bool(&hints, "resident"),
        };
        let id = match self.store.lock() {
            Ok(mut store) => store.notify(req, Instant::now()).0,
            Err(_) => 0,
        };
        let _ = self.events.send(crate::DbusEvent::NotificationsChanged);
        id
    }

    async fn close_notification(
        &self,
        id: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let removed = self.store.lock().map(|mut s| s.close(id)).unwrap_or(false);
        if removed {
            let _ = Server::notification_closed(&emitter, id, REASON_CLOSED).await;
            let _ = self.events.send(crate::DbusEvent::NotificationsChanged);
        }
        Ok(())
    }

    fn get_capabilities(&self) -> Vec<String> {
        ["actions", "body", "persistence", "icon-static"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "Victoria".into(),
            "Victoria".into(),
            env!("CARGO_PKG_VERSION").into(),
            "1.2".into(),
        )
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;
}

/// Serve the interface and own the name. Returns whether the name is ours.
pub async fn serve(
    conn: &zbus::Connection,
    store: SharedStore,
    events: crate::EventSender,
) -> zbus::Result<bool> {
    conn.object_server()
        .at(PATH, Server { store, events })
        .await?;
    let reply = conn
        .request_name_with_flags(
            NAME,
            zbus::fdo::RequestNameFlags::ReplaceExisting | zbus::fdo::RequestNameFlags::DoNotQueue,
        )
        .await;
    Ok(matches!(
        reply,
        Ok(zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner)
    ))
}

pub async fn handle(conn: &zbus::Connection, cmd: NotifyCmd) {
    let Ok(iface) = conn.object_server().interface::<_, Server>(PATH).await else {
        return;
    };
    let emitter = iface.signal_emitter();
    match cmd {
        NotifyCmd::Closed { id, reason } => {
            let _ = Server::notification_closed(emitter, id, reason).await;
        }
        NotifyCmd::Action { id, key } => {
            let _ = Server::action_invoked(emitter, id, &key).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(summary: &str) -> NotifyRequest {
        NotifyRequest {
            app_name: "test".into(),
            summary: summary.into(),
            expire_timeout: -1,
            urgency: 1,
            ..NotifyRequest::default()
        }
    }

    #[test]
    fn replaces_id_keeps_the_id() {
        let mut s = Store::default();
        let now = Instant::now();
        let (a, replaced) = s.notify(req("one"), now);
        assert!(!replaced);
        let mut r = req("two");
        r.replaces_id = a;
        let (b, replaced) = s.notify(r, now);
        assert_eq!((a, replaced), (b, true));
        assert_eq!(s.len(), 1);
        assert_eq!(s.get(a).unwrap().summary, "two");
        // Unknown replaces_id: a new notification.
        let mut r = req("three");
        r.replaces_id = 999;
        let (c, replaced) = s.notify(r, now);
        assert!(!replaced && c != 999);
    }

    #[test]
    fn timeouts_follow_the_spec() {
        let mut s = Store {
            default_timeout_s: 3,
            ..Store::default()
        };
        let now = Instant::now();
        let (a, _) = s.notify(req("pref"), now);
        assert_eq!(
            s.get(a).unwrap().deadline,
            Some(now + Duration::from_secs(3))
        );
        let mut r = req("persist");
        r.expire_timeout = 0;
        let (b, _) = s.notify(r, now);
        assert_eq!(s.get(b).unwrap().deadline, None);
        let mut r = req("explicit");
        r.expire_timeout = 1500;
        let (c, _) = s.notify(r, now);
        assert_eq!(
            s.get(c).unwrap().deadline,
            Some(now + Duration::from_millis(1500))
        );
        let mut r = req("critical");
        r.urgency = 2;
        let (d, _) = s.notify(r, now);
        assert_eq!(s.get(d).unwrap().deadline, None);
        s.default_timeout_s = 0;
        let (e, _) = s.notify(req("pref zero"), now);
        assert_eq!(s.get(e).unwrap().deadline, None);
    }

    #[test]
    fn hover_pause_three_cycles_keeps_the_duration() {
        let mut s = Store::default();
        let t0 = Instant::now();
        let (id, _) = s.notify(req("x"), t0); // 3 s
        let mut now = t0;
        for _ in 0..3 {
            now += Duration::from_millis(500);
            s.pause(id, now);
            assert!(
                s.expire(now + Duration::from_secs(60)).is_empty(),
                "paused cards never expire"
            );
            now += Duration::from_secs(10);
            s.resume(id, now);
        }
        // 1.5 s consumed in total; 1.5 s left.
        assert_eq!(
            s.get(id).unwrap().deadline,
            Some(now + Duration::from_millis(1500))
        );
        assert!(s.expire(now + Duration::from_millis(1499)).is_empty());
        assert_eq!(s.expire(now + Duration::from_millis(1500)), vec![id]);
        assert!(!s.get(id).unwrap().popup, "expired popups stay in history");
    }

    #[test]
    fn replacement_resets_but_timeout_zero_persists() {
        let mut s = Store::default();
        let t0 = Instant::now();
        let mut r = req("x");
        r.expire_timeout = 0;
        let (id, _) = s.notify(r, t0);
        s.pause(id, t0);
        s.resume(id, t0 + Duration::from_secs(5));
        assert_eq!(s.get(id).unwrap().deadline, None);
        assert_eq!(s.next_deadline(), None);
    }

    #[test]
    fn dnd_hides_normal_but_not_critical() {
        let mut s = Store {
            dnd: true,
            ..Store::default()
        };
        let now = Instant::now();
        s.notify(req("quiet"), now);
        let mut r = req("loud");
        r.urgency = 2;
        s.notify(r, now);
        let popups = s.popups();
        assert_eq!(popups.len(), 1);
        assert_eq!(popups[0].summary, "loud");
        assert_eq!(s.len(), 2, "both kept in history");
    }

    #[test]
    fn history_limits() {
        let mut s = Store::default();
        let now = Instant::now();
        for i in 0..150 {
            s.notify(req(&format!("n{i}")), now);
        }
        assert_eq!(s.len(), MAX_ENTRIES);
        let mut big = req("big");
        big.body = "x".repeat(20 * 1024);
        for _ in 0..80 {
            s.notify(big.clone(), now);
        }
        assert!(s.text_bytes() <= MAX_TEXT_BYTES);
        let image = Image {
            width: 96,
            height: 96,
            rgba: vec![0; 96 * 96 * 4],
        };
        for _ in 0..100 {
            let mut r = req("img");
            r.image = Some(image.clone());
            s.notify(r, now);
        }
        assert!(s.image_bytes() <= MAX_IMAGE_BYTES);
    }

    #[test]
    fn actions_markup_and_transient() {
        let mut s = Store::default();
        let now = Instant::now();
        let mut r = req("<b>Hi</b> &amp; bye");
        r.actions = vec!["default".into(), "Open".into(), "dangling".into()];
        r.transient = true;
        let (id, _) = s.notify(r, now);
        let e = s.get(id).unwrap();
        assert_eq!(e.summary, "Hi & bye");
        assert_eq!(e.actions, vec![("default".to_string(), "Open".to_string())]);
        assert!(e.has_default_action());
        assert_eq!(s.expire(now + Duration::from_secs(10)), vec![id]);
        assert!(s.get(id).is_none(), "transient notifications leave history");
        assert!(!s.close(id));
    }

    #[test]
    fn image_hint_conversion() {
        // 2×1 RGB, rowstride 6.
        let img = Image::from_hint(2, 1, 6, false, 8, 3, &[255, 0, 0, 0, 255, 0]).unwrap();
        assert_eq!(img.rgba, vec![255, 0, 0, 255, 0, 255, 0, 255]);
        // Large image is reduced.
        let data = vec![128u8; 400 * 200 * 4];
        let img = Image::from_hint(400, 200, 1600, true, 8, 4, &data).unwrap();
        assert_eq!((img.width, img.height), (96, 48));
        assert!(Image::from_hint(2, 2, -1, true, 8, 4, &[0; 16]).is_none());
        assert!(Image::from_hint(10, 10, 5, false, 8, 3, &[0; 10]).is_none());
    }
}

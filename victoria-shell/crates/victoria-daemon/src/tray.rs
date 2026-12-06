//! System tray: StatusNotifierWatcher / StatusNotifierHost and dbusmenu.
//!
//! When no watcher owns `org.kde.StatusNotifierWatcher` the daemon becomes the
//! watcher (accepts registrations, follows NameOwnerChanged and Items);
//! otherwise it registers as a host of the existing one. Pixmaps are cached
//! within a byte budget. Menus are read on demand (AboutToShow/GetLayout) and
//! driven with Event. Without a tray chip or lease every name, proxy and match
//! rule is released; an external watcher keeps its name.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures_lite::StreamExt;
use serde_json::{json, Map, Value};
use tokio::task::JoinHandle;
use victoria_common::ipc::{ErrorBody, ErrorCode};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value as ZValue};
use zbus::{MatchRule, MessageStream};

use crate::server::Responder;
use crate::{DbusEvent, EventSender};

pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";
pub const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const ITEM_IFACE: &str = "org.kde.StatusNotifierItem";
const MENU_IFACE: &str = "com.canonical.dbusmenu";
pub const ICON_BUDGET: usize = 512 * 1024;
pub const ICON_MAX: u32 = 64;

/// Premultiplied RGBA icon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Icon {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct TrayItem {
    pub id: String,
    pub service: String,
    pub path: String,
    pub title: String,
    pub status: String,
    pub icon_name: String,
    pub menu: Option<String>,
    pub item_is_menu: bool,
    pub icon: Option<Arc<Icon>>,
}

impl TrayItem {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "service": self.service, "path": self.path, "title": self.title,
            "status": self.status, "icon_name": self.icon_name, "menu": self.menu,
            "item_is_menu": self.item_is_menu, "has_icon": self.icon.is_some(),
        })
    }
}

/// `bus/path` from a registration: a bus name, or an object path whose bus is
/// the sender.
pub fn split_service(service: &str, sender: Option<&str>) -> Option<(String, String)> {
    if service.starts_with('/') {
        return Some((sender?.to_owned(), service.to_owned()));
    }
    match service.find('/') {
        Some(i) => Some((service[..i].to_owned(), service[i..].to_owned())),
        None => Some((service.to_owned(), "/StatusNotifierItem".to_owned())),
    }
}

/// ARGB32 (network byte order) pixmaps: pick the smallest one at least
/// `want` pixels, else the largest; convert to premultiplied RGBA.
pub fn pick_pixmap(list: &[(i32, i32, Vec<u8>)], want: u32) -> Option<Icon> {
    let valid: Vec<&(i32, i32, Vec<u8>)> = list
        .iter()
        .filter(|(w, h, d)| {
            *w > 0 && *h > 0 && *w <= 1024 && *h <= 1024 && d.len() >= (*w * *h * 4) as usize
        })
        .collect();
    let best = valid
        .iter()
        .filter(|(w, _, _)| *w as u32 >= want)
        .min_by_key(|(w, _, _)| *w)
        .or_else(|| valid.iter().max_by_key(|(w, _, _)| *w))?;
    let (w, h, data) = (best.0 as u32, best.1 as u32, &best.2);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for px in data.chunks_exact(4).take((w * h) as usize) {
        let (a, r, g, b) = (px[0], px[1], px[2], px[3]);
        let pm = |c: u8| ((c as u16 * a as u16 + 127) / 255) as u8;
        rgba.extend_from_slice(&[pm(r), pm(g), pm(b), a]);
    }
    Some(downscale(
        Icon {
            width: w,
            height: h,
            rgba,
        },
        ICON_MAX,
    ))
}

/// Nearest-neighbour reduction to at most `max` pixels per side.
pub fn downscale(icon: Icon, max: u32) -> Icon {
    if icon.width <= max && icon.height <= max {
        return icon;
    }
    let scale = icon.width.max(icon.height) as f64 / max as f64;
    let w = ((icon.width as f64 / scale).round() as u32).max(1);
    let h = ((icon.height as f64 / scale).round() as u32).max(1);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let sy = ((y as f64 * scale) as u32).min(icon.height - 1);
        for x in 0..w {
            let sx = ((x as f64 * scale) as u32).min(icon.width - 1);
            let i = ((sy * icon.width + sx) * 4) as usize;
            rgba.extend_from_slice(&icon.rgba[i..i + 4]);
        }
    }
    Icon {
        width: w,
        height: h,
        rgba,
    }
}

fn icon_theme() -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    for file in [
        ".config/gtk-3.0/settings.ini",
        ".config/gtk-4.0/settings.ini",
    ] {
        if let Ok(text) = std::fs::read_to_string(home.join(file)) {
            for line in text.lines() {
                if let Some(v) = line.trim().strip_prefix("gtk-icon-theme-name") {
                    let v = v.trim_start_matches([' ', '=']).trim();
                    if !v.is_empty() {
                        return Some(v.to_owned());
                    }
                }
            }
        }
    }
    None
}

/// Find a PNG for an icon name (SVG-only icons fall back to a letter).
pub fn find_icon(name: &str, theme_path: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains("..") {
        return None;
    }
    if name.starts_with('/') {
        let p = PathBuf::from(name);
        return (p.extension().is_some_and(|e| e == "png") && p.is_file()).then_some(p);
    }
    let mut bases: Vec<PathBuf> = Vec::new();
    if !theme_path.is_empty() {
        bases.push(PathBuf::from(theme_path));
    }
    if let Some(home) = std::env::var_os("HOME") {
        bases.push(Path::new(&home).join(".local/share/icons"));
        bases.push(Path::new(&home).join(".icons"));
    }
    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in data_dirs.split(':').filter(|d| !d.is_empty()) {
        bases.push(Path::new(d).join("icons"));
    }
    let mut themes: Vec<String> = Vec::new();
    if let Some(t) = icon_theme() {
        themes.push(t);
    }
    themes.extend([
        "hicolor".to_string(),
        "Adwaita".to_string(),
        "breeze".to_string(),
        "Papirus".to_string(),
    ]);
    let file = format!("{name}.png");
    for base in &bases {
        if base.join(&file).is_file() {
            return Some(base.join(&file));
        }
        for theme in &themes {
            for size in [
                "22x22", "24x24", "32x32", "48x48", "16x16", "64x64", "128x128", "256x256",
            ] {
                let dir = base.join(theme).join(size);
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for e in entries.flatten() {
                    let p = e.path().join(&file);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }
    let p = Path::new("/usr/share/pixmaps").join(&file);
    p.is_file().then_some(p)
}

fn load_png(path: &Path) -> Option<Icon> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 2 * 1024 * 1024 {
        return None;
    }
    let pixmap = tiny_skia::Pixmap::load_png(path).ok()?;
    Some(downscale(
        Icon {
            width: pixmap.width(),
            height: pixmap.height(),
            rgba: pixmap.data().to_vec(),
        },
        ICON_MAX,
    ))
}

/// zvariant → JSON, used for dbusmenu layouts.
pub fn zvalue_json(v: &ZValue<'_>) -> Value {
    match v {
        ZValue::U8(x) => json!(x),
        ZValue::Bool(x) => json!(x),
        ZValue::I16(x) => json!(x),
        ZValue::U16(x) => json!(x),
        ZValue::I32(x) => json!(x),
        ZValue::U32(x) => json!(x),
        ZValue::I64(x) => json!(x),
        ZValue::U64(x) => json!(x),
        ZValue::F64(x) => json!(x),
        ZValue::Str(s) => json!(s.as_str()),
        ZValue::Signature(s) => json!(s.to_string()),
        ZValue::ObjectPath(p) => json!(p.as_str()),
        ZValue::Value(inner) => zvalue_json(inner),
        ZValue::Array(a) => {
            // Icon bytes are not useful to clients; keep the payload small.
            if a.len() > 4096 {
                return json!(format!("<{} bytes>", a.len()));
            }
            Value::Array(a.iter().map(zvalue_json).collect())
        }
        ZValue::Dict(d) => {
            let mut map = Map::new();
            for (k, v) in d.iter() {
                let key = match k {
                    ZValue::Str(s) => s.to_string(),
                    other => zvalue_json(other).to_string(),
                };
                map.insert(key, zvalue_json(v));
            }
            Value::Object(map)
        }
        ZValue::Structure(s) => Value::Array(s.fields().iter().map(zvalue_json).collect()),
        #[allow(unreachable_patterns)]
        _ => Value::Null,
    }
}

/// dbusmenu node `(id, props, children)` → `{id, props, children}`.
pub fn menu_node(v: &Value) -> Value {
    match v {
        Value::Array(fields) if fields.len() == 3 => json!({
            "id": fields[0],
            "props": fields[1],
            "children": fields[2].as_array().map(|c| c.iter().map(menu_node).collect::<Vec<_>>()).unwrap_or_default(),
        }),
        other => other.clone(),
    }
}

#[derive(Debug)]
pub enum TrayCmd {
    Enable(bool),
    Activate {
        id: String,
        x: i32,
        y: i32,
        kind: Click,
    },
    Scroll {
        id: String,
        delta: i32,
    },
    Menu {
        service: String,
        path: String,
        item: i32,
        event: String,
        reply: Option<Responder>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    Primary,
    Secondary,
    Context,
}

// ---------------------------------------------------------------------------
// Watcher interface
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Internal {
    Added(String, String),
}

struct Watcher {
    items: Arc<Mutex<Vec<String>>>,
    tx: tokio::sync::mpsc::UnboundedSender<Internal>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    async fn register_status_notifier_item(
        &self,
        service: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = header.sender().map(|s| s.to_string());
        let Some((bus, path)) = split_service(&service, sender.as_deref()) else {
            return Err(zbus::fdo::Error::InvalidArgs("unknown sender".into()));
        };
        let id = format!("{bus}{path}");
        let new = self.items.lock().map(|mut l| {
            if l.contains(&id) {
                false
            } else {
                l.push(id.clone());
                true
            }
        });
        if new.unwrap_or(false) {
            let _ = Watcher::status_notifier_item_registered(&emitter, &id).await;
            let _ = self.tx.send(Internal::Added(bus, path));
        }
        Ok(())
    }

    async fn register_status_notifier_host(
        &self,
        _service: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        let _ = Watcher::status_notifier_host_registered(&emitter).await;
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items.lock().map(|l| l.clone()).unwrap_or_default()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_unregistered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

// ---------------------------------------------------------------------------
// Host
// ---------------------------------------------------------------------------

type Items = Arc<Mutex<BTreeMap<String, TrayItem>>>;

fn send_items(items: &Items, events: &EventSender) {
    let list: Vec<TrayItem> = items
        .lock()
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    let _ = events.send(DbusEvent::Tray(list));
}

fn prop<T: TryFrom<OwnedValue>>(props: &HashMap<String, OwnedValue>, key: &str) -> Option<T> {
    props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| T::try_from(v).ok())
}

async fn fetch_item(conn: &zbus::Connection, bus: &str, path: &str) -> Option<TrayItem> {
    let reply = conn
        .call_method(
            Some(bus),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &(ITEM_IFACE,),
        )
        .await
        .ok()?;
    let props: HashMap<String, OwnedValue> = reply.body().deserialize().ok()?;
    let mut item = TrayItem {
        id: format!("{bus}{path}"),
        service: bus.to_owned(),
        path: path.to_owned(),
        title: prop::<String>(&props, "Title").unwrap_or_default(),
        status: prop::<String>(&props, "Status").unwrap_or_else(|| "Active".into()),
        icon_name: prop::<String>(&props, "IconName").unwrap_or_default(),
        menu: prop::<zbus::zvariant::OwnedObjectPath>(&props, "Menu").map(|p| p.to_string()),
        item_is_menu: prop::<bool>(&props, "ItemIsMenu").unwrap_or(false),
        icon: None,
    };
    if item.title.is_empty() {
        item.title = prop::<String>(&props, "Id").unwrap_or_default();
    }
    let attention = item.status == "NeedsAttention";
    let pixmaps: Option<Vec<(i32, i32, Vec<u8>)>> = if attention {
        prop(&props, "AttentionIconPixmap").or_else(|| prop(&props, "IconPixmap"))
    } else {
        prop(&props, "IconPixmap")
    };
    item.icon = pixmaps.and_then(|p| pick_pixmap(&p, 22)).map(Arc::new);
    if item.icon.is_none() {
        let theme_path = prop::<String>(&props, "IconThemePath").unwrap_or_default();
        let name = if attention {
            prop::<String>(&props, "AttentionIconName")
                .filter(|n| !n.is_empty())
                .unwrap_or(item.icon_name.clone())
        } else {
            item.icon_name.clone()
        };
        // A few stat() calls on the D-Bus thread; never on the drawing thread.
        let path = find_icon(&name, &theme_path);
        item.icon = path.and_then(|p| load_png(&p)).map(Arc::new);
    }
    Some(item)
}

fn enforce_icon_budget(items: &Items) {
    if let Ok(mut map) = items.lock() {
        let mut total: usize = map
            .values()
            .filter_map(|i| i.icon.as_ref())
            .map(|i| i.rgba.len())
            .sum();
        let ids: Vec<String> = map.keys().cloned().collect();
        for id in ids.iter().rev() {
            if total <= ICON_BUDGET {
                break;
            }
            if let Some(item) = map.get_mut(id) {
                if let Some(icon) = item.icon.take() {
                    total -= icon.rgba.len();
                }
            }
        }
    }
}

async fn follow_item(
    conn: zbus::Connection,
    bus: String,
    path: String,
    items: Items,
    events: EventSender,
    watcher: Option<Arc<Mutex<Vec<String>>>>,
) {
    let id = format!("{bus}{path}");
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(bus.as_str())
        .and_then(|b| b.path(path.as_str()))
        .and_then(|b| b.interface(ITEM_IFACE))
        .map(|b| b.build());
    let gone_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .and_then(|b| b.member("NameOwnerChanged"))
        .and_then(|b| b.arg(0, bus.as_str()))
        .map(|b| b.build());
    let (Ok(rule), Ok(gone_rule)) = (rule, gone_rule) else {
        return;
    };
    let Ok(mut changes) = MessageStream::for_match_rule(rule, &conn, Some(8)).await else {
        return;
    };
    let Ok(mut gone) = MessageStream::for_match_rule(gone_rule, &conn, Some(4)).await else {
        return;
    };
    match fetch_item(&conn, &bus, &path).await {
        Some(item) => {
            if let Ok(mut map) = items.lock() {
                map.insert(id.clone(), item);
            }
            enforce_icon_budget(&items);
            send_items(&items, &events);
        }
        None => return,
    }
    loop {
        tokio::select! {
            msg = changes.next() => {
                if msg.is_none() { break; }
                if let Some(item) = fetch_item(&conn, &bus, &path).await {
                    if let Ok(mut map) = items.lock() {
                        map.insert(id.clone(), item);
                    }
                    enforce_icon_budget(&items);
                    send_items(&items, &events);
                }
            }
            msg = gone.next() => {
                let vanished = match msg {
                    Some(Ok(m)) => m.body().deserialize::<(String, String, String)>().map(|(_, _, new)| new.is_empty()).unwrap_or(false),
                    _ => true,
                };
                if vanished { break; }
            }
        }
    }
    // The application restarted or quit: its entry goes away.
    if let Ok(mut map) = items.lock() {
        map.remove(&id);
    }
    if let Some(list) = watcher {
        if let Ok(mut l) = list.lock() {
            l.retain(|x| x != &id);
        }
        if let Ok(iface) = conn
            .object_server()
            .interface::<_, Watcher>(WATCHER_PATH)
            .await
        {
            let _ = Watcher::status_notifier_item_unregistered(iface.signal_emitter(), &id).await;
        }
    }
    send_items(&items, &events);
}

#[derive(Default)]
pub struct Tray {
    active: Option<Active>,
}

struct Active {
    tasks: Vec<JoinHandle<()>>,
    items: Items,
    owns_watcher: bool,
    host_name: String,
}

impl Tray {
    pub async fn handle(&mut self, conn: &zbus::Connection, cmd: TrayCmd, events: &EventSender) {
        match cmd {
            TrayCmd::Enable(true) => {
                if self.active.is_none() {
                    self.start(conn, events).await;
                }
            }
            TrayCmd::Enable(false) => self.stop(conn, events).await,
            TrayCmd::Activate { id, x, y, kind } => {
                if let Some((bus, path)) = self.lookup(&id) {
                    let method = match kind {
                        Click::Primary => "Activate",
                        Click::Secondary => "SecondaryActivate",
                        Click::Context => "ContextMenu",
                    };
                    let _ = conn
                        .call_method(
                            Some(bus.as_str()),
                            path.as_str(),
                            Some(ITEM_IFACE),
                            method,
                            &(x, y),
                        )
                        .await;
                }
            }
            TrayCmd::Scroll { id, delta } => {
                if let Some((bus, path)) = self.lookup(&id) {
                    let _ = conn
                        .call_method(
                            Some(bus.as_str()),
                            path.as_str(),
                            Some(ITEM_IFACE),
                            "Scroll",
                            &(delta, "vertical"),
                        )
                        .await;
                }
            }
            TrayCmd::Menu {
                service,
                path,
                item,
                event,
                reply,
            } => {
                let result = self.menu(conn, &service, &path, item, &event).await;
                if let Some(reply) = reply {
                    let _ = events.send(DbusEvent::Reply(reply, result));
                }
            }
        }
    }

    fn lookup(&self, id: &str) -> Option<(String, String)> {
        let active = self.active.as_ref()?;
        let map = active.items.lock().ok()?;
        map.get(id).map(|i| (i.service.clone(), i.path.clone()))
    }

    async fn menu(
        &self,
        conn: &zbus::Connection,
        service: &str,
        path: &str,
        item: i32,
        event: &str,
    ) -> Result<Value, ErrorBody> {
        let known = self.active.as_ref().is_some_and(|a| {
            a.items
                .lock()
                .map(|m| {
                    m.values()
                        .any(|i| i.service == service && i.menu.as_deref() == Some(path))
                })
                .unwrap_or(false)
        });
        if !known {
            return Err(ErrorBody::invalid("no such tray menu"));
        }
        let err = |e: zbus::Error| ErrorBody::new(ErrorCode::Unavailable, e.to_string());
        match event {
            "layout" | "about-to-show" => {
                if event == "about-to-show" {
                    let _ = conn
                        .call_method(
                            Some(service),
                            path,
                            Some(MENU_IFACE),
                            "AboutToShow",
                            &(item,),
                        )
                        .await;
                }
                let props: Vec<&str> = vec![];
                let reply = conn
                    .call_method(
                        Some(service),
                        path,
                        Some(MENU_IFACE),
                        "GetLayout",
                        &(item, -1i32, props),
                    )
                    .await
                    .map_err(err)?;
                let body = reply.body();
                type Node = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
                let (revision, (id, props, children)): (u32, Node) =
                    body.deserialize().map_err(err)?;
                let props: serde_json::Map<_, _> = props
                    .iter()
                    .map(|(k, v)| (k.clone(), zvalue_json(v)))
                    .collect();
                let children: Vec<_> = children
                    .iter()
                    .map(|v| menu_node(&zvalue_json(v)))
                    .collect();
                Ok(
                    json!({"revision":revision,"layout":{"id":id,"props":props,"children":children}}),
                )
            }
            other => {
                let data = ZValue::from(0i32);
                let stamp = 0u32;
                conn.call_method(
                    Some(service),
                    path,
                    Some(MENU_IFACE),
                    "Event",
                    &(item, other, data, stamp),
                )
                .await
                .map_err(err)?;
                Ok(json!({"sent": other}))
            }
        }
    }

    async fn start(&mut self, conn: &zbus::Connection, events: &EventSender) {
        let items: Items = Arc::default();
        let mut tasks = Vec::new();
        let list: Arc<Mutex<Vec<String>>> = Arc::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let host_name = format!("org.kde.StatusNotifierHost-{}-1", std::process::id());
        let _ = conn.request_name(host_name.as_str()).await;
        // Become the watcher only when nobody else is.
        let mut owns_watcher = false;
        if conn
            .object_server()
            .at(
                WATCHER_PATH,
                Watcher {
                    items: list.clone(),
                    tx: tx.clone(),
                },
            )
            .await
            .is_ok()
        {
            let reply = conn
                .request_name_with_flags(WATCHER, zbus::fdo::RequestNameFlags::DoNotQueue.into())
                .await;
            owns_watcher = matches!(reply, Ok(zbus::fdo::RequestNameReply::PrimaryOwner));
            if !owns_watcher {
                let _ = conn
                    .object_server()
                    .remove::<Watcher, _>(WATCHER_PATH)
                    .await;
            }
        }
        let watcher_list = owns_watcher.then(|| list.clone());
        {
            let (c, i, e, w) = (
                conn.clone(),
                items.clone(),
                events.clone(),
                watcher_list.clone(),
            );
            tasks.push(tokio::spawn(async move {
                let mut followed: HashSet<String> = HashSet::new();
                while let Some(Internal::Added(bus, path)) = rx.recv().await {
                    let id = format!("{bus}{path}");
                    if followed.insert(id) {
                        tokio::spawn(follow_item(
                            c.clone(),
                            bus,
                            path,
                            i.clone(),
                            e.clone(),
                            w.clone(),
                        ));
                    }
                }
            }));
        }
        if !owns_watcher {
            // Host of the external watcher.
            let _ = conn
                .call_method(
                    Some(WATCHER),
                    WATCHER_PATH,
                    Some(WATCHER),
                    "RegisterStatusNotifierHost",
                    &(host_name.as_str(),),
                )
                .await;
            if let Ok(reply) = conn
                .call_method(
                    Some(WATCHER),
                    WATCHER_PATH,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(WATCHER, "RegisteredStatusNotifierItems"),
                )
                .await
            {
                if let Ok(v) = reply.body().deserialize::<OwnedValue>() {
                    if let Ok(list) = Vec::<String>::try_from(v) {
                        for s in list {
                            if let Some((bus, path)) = split_service(&s, None) {
                                let _ = tx.send(Internal::Added(bus, path));
                            }
                        }
                    }
                }
            }
            let rule = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface(WATCHER)
                .and_then(|b| b.member("StatusNotifierItemRegistered"))
                .map(|b| b.build());
            if let Ok(rule) = rule {
                if let Ok(mut stream) = MessageStream::for_match_rule(rule, conn, Some(16)).await {
                    let tx2 = tx.clone();
                    tasks.push(tokio::spawn(async move {
                        while let Some(Ok(msg)) = stream.next().await {
                            if let Ok(s) = msg.body().deserialize::<String>() {
                                if let Some((bus, path)) = split_service(&s, None) {
                                    let _ = tx2.send(Internal::Added(bus, path));
                                }
                            }
                        }
                    }));
                }
            }
        }
        self.active = Some(Active {
            tasks,
            items,
            owns_watcher,
            host_name,
        });
        send_items(&self.active.as_ref().expect("set").items, events);
    }

    async fn stop(&mut self, conn: &zbus::Connection, events: &EventSender) {
        let Some(active) = self.active.take() else {
            return;
        };
        for t in active.tasks {
            t.abort();
        }
        if active.owns_watcher {
            let _ = conn.release_name(WATCHER).await;
            let _ = conn
                .object_server()
                .remove::<Watcher, _>(WATCHER_PATH)
                .await;
        }
        let _ = conn.release_name(active.host_name.as_str()).await;
        if let Ok(mut m) = active.items.lock() {
            m.clear();
        }
        let _ = events.send(DbusEvent::Tray(Vec::new()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_forms() {
        assert_eq!(
            split_service("/org/ayatana/NotificationItem/x", Some(":1.5")),
            Some((":1.5".into(), "/org/ayatana/NotificationItem/x".into()))
        );
        assert_eq!(
            split_service("org.kde.StatusNotifierItem-1-1", None),
            Some((
                "org.kde.StatusNotifierItem-1-1".into(),
                "/StatusNotifierItem".into()
            ))
        );
        assert_eq!(
            split_service(":1.9/StatusNotifierItem", None),
            Some((":1.9".into(), "/StatusNotifierItem".into()))
        );
        assert_eq!(split_service("/path", None), None);
    }

    #[test]
    fn pixmap_choice_and_conversion() {
        let small = (16, 16, [255u8, 255, 0, 0].repeat(256));
        let big = (32, 32, [128u8, 0, 255, 0].repeat(1024));
        let icon = pick_pixmap(&[small.clone(), big.clone()], 22).unwrap();
        assert_eq!((icon.width, icon.height), (32, 32));
        assert_eq!(
            &icon.rgba[..4],
            &[0, 128, 0, 128],
            "ARGB → premultiplied RGBA"
        );
        let icon = pick_pixmap(&[small], 22).unwrap();
        assert_eq!(icon.width, 16, "largest available when none is big enough");
        assert!(pick_pixmap(&[(4, 4, vec![0; 3])], 22).is_none());
        let huge = Icon {
            width: 256,
            height: 128,
            rgba: vec![1; 256 * 128 * 4],
        };
        let d = downscale(huge, 64);
        assert_eq!((d.width, d.height), (64, 32));
    }

    #[test]
    fn menu_json() {
        let leaf = ZValue::from(zbus::zvariant::Structure::from((
            3i32,
            HashMap::<String, ZValue>::from([("label".to_string(), ZValue::from("Quit"))]),
            Vec::<ZValue>::new(),
        )));
        let j = menu_node(&zvalue_json(&leaf));
        assert_eq!(j["id"], json!(3));
        assert_eq!(j["props"]["label"], json!("Quit"));
        assert_eq!(j["children"], json!([]));
    }
}

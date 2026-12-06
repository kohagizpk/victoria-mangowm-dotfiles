//! MangoWM state through exactly three streams: `mmsg watch all-monitors`,
//! `mmsg watch all-tags` and `mmsg watch all-clients`. One in-memory cache
//! feeds the bar (tags, keyboard layout, focus), the layout OSD and the
//! PiP/OAuth watcher; no `mmsg get` per window. `all-monitors` does not emit
//! when the view moves to an empty tag, so the per-output tag state comes from
//! `all-tags` (as the Quickshell bar did). If one stream ends all are
//! restarted and the watcher takes a fresh initial snapshot.

use std::collections::HashMap;

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use smithay_client_toolkit::reexports::calloop::{
    generic::Generic,
    timer::{TimeoutAction, Timer},
    Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};

use crate::App;

/// Snapshot lines are bounded; a larger one means a broken stream.
pub const MAX_SNAPSHOT: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tag {
    pub index: u8,
    pub is_active: bool,
    pub is_urgent: bool,
    pub client_count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActiveClient {
    pub id: u64,
    pub title: String,
    pub appid: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Monitor {
    pub name: String,
    pub active: bool,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub layout_symbol: String,
    pub tags: Vec<Tag>,
    pub active_client: Option<ActiveClient>,
    pub keyboardlayout: String,
    pub keymode: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Client {
    pub id: u64,
    pub title: String,
    pub appid: String,
    pub monitor: String,
    pub tags: Vec<u8>,
    pub is_floating: bool,
    pub is_fullscreen: bool,
    pub is_maximized: bool,
    pub is_overlay: bool,
    pub is_global: bool,
    pub is_focused: bool,
    pub is_xwayland: bool,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Payload {
    Monitors(Vec<Monitor>),
    Clients(Vec<Client>),
    /// `all_tags`: (output name, its tags).
    Tags(Vec<(String, Vec<Tag>)>),
}

/// The streams the daemon keeps open (order: geometry before clients).
pub const WATCHES: [&str; 3] = ["all-monitors", "all-tags", "all-clients"];

/// Parse one stream line; entries that do not parse are skipped, not fatal.
pub fn parse_line(line: &[u8]) -> Option<Payload> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let obj = value.as_object()?;
    if let Some(Value::Array(list)) = obj.get("monitors") {
        return Some(Payload::Monitors(
            list.iter()
                .filter_map(|m| serde_json::from_value(m.clone()).ok())
                .collect(),
        ));
    }
    if let Some(Value::Array(list)) = obj.get("all_tags") {
        return Some(Payload::Tags(
            list.iter()
                .filter_map(|m| {
                    let name = m.get("monitor")?.as_str()?.to_owned();
                    let tags = m
                        .get("tags")?
                        .as_array()?
                        .iter()
                        .filter_map(|t| serde_json::from_value(t.clone()).ok())
                        .collect();
                    Some((name, tags))
                })
                .collect(),
        ));
    }
    if let Some(Value::Array(list)) = obj.get("clients") {
        return Some(Payload::Clients(
            list.iter()
                .filter_map(|c| serde_json::from_value(c.clone()).ok())
                .collect(),
        ));
    }
    None
}

#[derive(Debug, Default)]
pub struct MangoCache {
    pub monitors: Vec<Monitor>,
    pub clients: Vec<Client>,
    /// Live tag state per output name, from `watch all-tags`.
    pub tags: HashMap<String, Vec<Tag>>,
    pub monitors_seen: bool,
    pub clients_seen: bool,
}

impl MangoCache {
    pub fn monitor(&self, name: &str) -> Option<&Monitor> {
        self.monitors.iter().find(|m| m.name == name)
    }

    /// Tags of exactly this output: the `all-tags` stream first, then the
    /// monitor snapshot. Never another output's tags.
    pub fn tags_of(&self, output: &str) -> Option<&[Tag]> {
        self.tags
            .get(output)
            .map(Vec::as_slice)
            .or_else(|| self.monitor(output).map(|m| m.tags.as_slice()))
    }

    /// Apply an `all_tags` event; true if any output's tags changed.
    pub fn apply_tags(&mut self, list: Vec<(String, Vec<Tag>)>) -> bool {
        let mut changed = false;
        for (name, tags) in list {
            if let Some(m) = self.monitors.iter_mut().find(|m| m.name == name) {
                if m.tags != tags {
                    m.tags = tags.clone();
                }
            }
            if self.tags.get(&name) != Some(&tags) {
                self.tags.insert(name, tags);
                changed = true;
            }
        }
        changed
    }

    pub fn active_monitor(&self) -> Option<&Monitor> {
        self.monitors
            .iter()
            .find(|m| m.active)
            .or_else(|| self.monitors.first())
    }

    /// Keyboard layout of the active output (all outputs share it).
    pub fn keyboard_layout(&self) -> &str {
        self.active_monitor()
            .map(|m| m.keyboardlayout.as_str())
            .unwrap_or("")
    }

    pub fn focused(&self) -> Option<&Client> {
        self.clients.iter().find(|c| c.is_focused)
    }
}

/// argv for a tag click, as the Quickshell bar does it.
pub fn tag_commands(output: &str, index: u8, toggle: bool) -> Vec<Vec<String>> {
    if toggle {
        vec![
            vec![
                "mmsg".into(),
                "dispatch".into(),
                format!("focusmon,{output}"),
            ],
            vec![
                "mmsg".into(),
                "dispatch".into(),
                format!("toggleview,{index}"),
            ],
        ]
    } else {
        vec![vec![
            "mmsg".into(),
            "dispatch".into(),
            format!("viewcrossmon,{index},{output}"),
        ]]
    }
}

/// Short label of a keyboard layout ("English (US, intl.)" → "us").
pub fn layout_label(layout: &str) -> String {
    let lower = layout.to_lowercase();
    if let Some(start) = layout.find('(') {
        let inner = &layout[start + 1..];
        let code: String = inner
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        if (2..=3).contains(&code.len()) {
            return code.to_lowercase();
        }
    }
    for (name, code) in [
        ("portuguese", "pt"),
        ("brazil", "br"),
        ("english", "en"),
        ("german", "de"),
        ("french", "fr"),
        ("spanish", "es"),
        ("italian", "it"),
        ("russian", "ru"),
        ("japanese", "jp"),
    ] {
        if lower.contains(name) {
            return code.into();
        }
    }
    lower.chars().take(3).collect()
}

/// One running `mmsg watch` stream.
pub struct Stream {
    pub pid: u32,
    token: Option<RegistrationToken>,
}

/// The streams and their restart state.
#[derive(Default)]
pub struct Streams {
    streams: Vec<Stream>,
    restart: Option<RegistrationToken>,
    pub restarts: u32,
}

impl Streams {
    pub fn running(&self) -> usize {
        self.streams.len()
    }

    pub fn pids(&self) -> Vec<u32> {
        self.streams.iter().map(|s| s.pid).collect()
    }
}

fn spawn_watch(what: &str) -> io::Result<(u32, OwnedFd)> {
    let mut child = Command::new("mmsg")
        .args(["watch", what])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no stdout"))?;
    let fd: OwnedFd = stdout.into();
    rustix::fs::fcntl_setfl(&fd, rustix::fs::OFlags::NONBLOCK)?;
    Ok((child.id(), fd))
}

/// Start the streams (monitors first, so geometry is usually cached before
/// the first PiP).
pub fn start(app: &mut App, handle: &LoopHandle<'static, App>) {
    stop(app, handle);
    app.popup.reset();
    for what in WATCHES {
        match spawn_watch(what) {
            Ok((pid, fd)) => {
                app.children.insert(pid, crate::ChildKind::Mmsg);
                let mut buf: Vec<u8> = Vec::new();
                let source = Generic::new(fd, Interest::READ, Mode::Level);
                let token = handle
                    .insert_source(source, move |_, fd, app: &mut App| {
                        let mut chunk = [0u8; 65536];
                        loop {
                            match rustix::io::read(fd.as_fd(), &mut chunk) {
                                Ok(0) => {
                                    app.mango_stream_ended(pid);
                                    return Ok(PostAction::Remove);
                                }
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                                        let line: Vec<u8> = buf.drain(..=pos).collect();
                                        if let Some(payload) = parse_line(&line) {
                                            app.on_mango(payload);
                                        }
                                    }
                                    if buf.len() > MAX_SNAPSHOT {
                                        buf.clear();
                                    }
                                }
                                Err(rustix::io::Errno::AGAIN) => return Ok(PostAction::Continue),
                                Err(rustix::io::Errno::INTR) => continue,
                                Err(_) => {
                                    app.mango_stream_ended(pid);
                                    return Ok(PostAction::Remove);
                                }
                            }
                        }
                    })
                    .ok();
                app.streams.streams.push(Stream { pid, token });
            }
            Err(_) => {
                schedule_restart(app, handle);
                return;
            }
        }
    }
}

/// Terminate all streams and drop their sources.
pub fn stop(app: &mut App, handle: &LoopHandle<'static, App>) {
    for s in app.streams.streams.drain(..) {
        if let Some(t) = s.token {
            handle.remove(t);
        }
        crate::terminate(s.pid);
    }
    if let Some(t) = app.streams.restart.take() {
        handle.remove(t);
    }
}

/// One stream ended (mmsg restarted, compositor gone): restart all after 1 s.
pub fn schedule_restart(app: &mut App, handle: &LoopHandle<'static, App>) {
    if app.streams.restart.is_some() {
        return;
    }
    let token = handle
        .insert_source(
            Timer::from_duration(Duration::from_secs(1)),
            |_, _, app: &mut App| {
                app.streams.restart = None;
                app.streams.restarts += 1;
                let handle = app.handle.clone();
                start(app, &handle);
                TimeoutAction::Drop
            },
        )
        .ok();
    app.streams.restart = token;
}

pub fn ended(app: &mut App, pid: u32) {
    let handle = app.handle.clone();
    if app.streams.streams.iter().any(|s| s.pid == pid) {
        stop(app, &handle);
        schedule_restart(app, &handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITORS: &str = include_str!("../../../fixtures/monitors.json");
    const CLIENTS: &str = include_str!("../../../fixtures/clients.json");

    fn compact(text: &str) -> Vec<u8> {
        let v: Value = serde_json::from_str(text).unwrap();
        serde_json::to_vec(&v).unwrap()
    }

    #[test]
    fn parse_fixture_snapshots() {
        let Some(Payload::Monitors(m)) = parse_line(&compact(MONITORS)) else {
            panic!("monitors")
        };
        assert_eq!(m.len(), 2);
        let dp1 = m.iter().find(|x| x.name == "DP-1").unwrap();
        assert_eq!((dp1.x, dp1.width), (0, 1920));
        assert!((dp1.scale - 4.0 / 3.0).abs() < 1e-3);
        assert_eq!(dp1.tags.len(), 9);
        let Some(Payload::Clients(c)) = parse_line(&compact(CLIENTS)) else {
            panic!("clients")
        };
        assert!(c.iter().any(|x| x.appid == "helium"));
        assert!(parse_line(b"{\"other\":1}").is_none());
        assert!(parse_line(b"garbage").is_none());
    }

    #[test]
    fn all_tags_per_output() {
        let line = br#"{"all_tags":[{"monitor":"DP-3","tags":[{"index":1,"is_active":false,"is_urgent":false,"layout":"T","client_count":0},{"index":4,"is_active":true,"is_urgent":false,"layout":"T","client_count":0}]},{"monitor":"DP-1","tags":[{"index":2,"is_active":true,"is_urgent":false,"layout":"T","client_count":3}]}]}"#;
        let Some(Payload::Tags(list)) = parse_line(line) else {
            panic!("tags")
        };
        let mut cache = MangoCache {
            monitors: vec![
                Monitor {
                    name: "DP-1".into(),
                    active: true,
                    ..Monitor::default()
                },
                Monitor {
                    name: "DP-3".into(),
                    ..Monitor::default()
                },
            ],
            ..MangoCache::default()
        };
        assert!(cache.apply_tags(list.clone()));
        assert!(!cache.apply_tags(list));
        // DP-3 switched to the empty tag 4: its own state, not DP-1's.
        let dp3 = cache.tags_of("DP-3").unwrap();
        assert!(dp3.iter().any(|t| t.index == 4 && t.is_active));
        let dp1 = cache.tags_of("DP-1").unwrap();
        assert!(dp1.iter().any(|t| t.index == 2 && t.is_active));
        assert!(cache.tags_of("HDMI-A-1").is_none());
    }

    #[test]
    fn tag_click_commands() {
        assert_eq!(
            tag_commands("DP-3", 2, false),
            vec![vec!["mmsg", "dispatch", "viewcrossmon,2,DP-3"]]
        );
        assert_eq!(
            tag_commands("DP-1", 4, true)[1],
            vec!["mmsg", "dispatch", "toggleview,4"]
        );
    }

    #[test]
    fn keyboard_labels() {
        assert_eq!(layout_label("English (US, intl., with dead keys)"), "us");
        assert_eq!(layout_label("Portuguese (Brazil)"), "pt");
        assert_eq!(layout_label("German"), "de");
    }
}

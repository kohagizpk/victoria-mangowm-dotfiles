mod calendar;
mod capture;
mod clipboard;
mod control;
mod icons;
mod launcher;
mod media;
mod mixer;
mod surface;
mod tray;

use chrono::NaiveDate;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    ops::{Deref, DerefMut},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use victoria_common::{
    ipc::{Client, PanelKind, DEFAULT_DEADLINE},
    paths,
};
use victoria_ui::sctk::reexports::calloop::channel;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Sender = channel::Sender<Update>;

// Short-lived helpers must relinquish their pipes if a panel is killed mid-read.
pub fn ephemeral(cmd: &mut Command) -> &mut Command {
    let parent = std::process::id();
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(std::io::Error::other("panel exited"));
            }
            Ok(())
        })
    }
}
#[derive(Debug, Clone, PartialEq)]
enum Slider {
    Volume(&'static str, Value),
    Temperature,
    Seek(String, String, i64),
}
#[derive(Debug, Clone, PartialEq)]
enum Action {
    None,
    Rpc(&'static str, Value, bool),
    Script(&'static str),
    /// Run a victoria-action.sh toggle and keep the panel open (refreshes status).
    Run(&'static str),
    /// Switch the Wi-Fi radio or Bluetooth adapters on/off.
    Radio(&'static str, bool),
    Power(&'static str, &'static str),
    Month(i32),
    Today,
    View(String),
    Launch(String),
    Result(String),
    Copy(u64),
    Wipe,
    Expand(&'static str),
    Connect(&'static str, control::Device),
    ClearNotifications,
    Media(String, &'static str, Value),
    TrayOpen(String),
    Menu(i32, bool),
    Back,
    Adjust(Slider),
    /// Cycle the power profile.
    NextProfile,
    Close,
    Spawn(&'static str),
}
/// How a cell looks (the design system of `surface.rs`).
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    /// List row; without an action it is plain secondary text.
    Plain,
    /// Secondary text.
    Text,
    /// Micro section title (uppercase, spaced).
    Section,
    /// Avatar + name + subtitle.
    Header(String),
    /// Icon-only round button (label = glyph).
    Icon,
    /// Big quick-setting tile: badge icon, subtitle, chevron.
    Tile {
        icon: String,
        sub: String,
        chevron: bool,
    },
    /// Square icon badge (mute button of a volume row).
    Badge(String),
    /// Name, subtitle and value above a thin slider.
    Volume { sub: String, value: String },
    /// Compact text chip with an icon.
    Chip(String),
    /// 42×42 action square with a caption below.
    Square(String),
    /// Now-playing summary inside a media card (label = title).
    Media(String),
    /// Media transport button; `true` = filled accent.
    Play(bool),
    /// Notification card (label = summary).
    Note(String),
    /// Calendar day; `true` = weekday heading.
    Day(bool),
    /// Month title of the calendar.
    Month,
    /// List item with an icon badge and an optional subtitle.
    Item { icon: String, sub: String },
    /// Segmented tab.
    Tab,
    /// Compact tab of the media player switcher.
    Pill,
    /// Square album artwork; a theme icon or a note when there is none.
    Cover,
    /// Track title over the artist, left-aligned beside the cover.
    Track(String),
    /// Seek bar: elapsed time (label) and total length above the track.
    Seek(String),
}
#[derive(Debug, Clone, PartialEq)]
struct Cell {
    label: String,
    action: Action,
    active: bool,
    slider: Option<f64>,
    image: Option<String>,
    /// Second action of a split tile (its chevron).
    alt: Action,
    wide: bool,
    kind: Kind,
    /// Fixed logical width; `None` shares the free width.
    width: Option<f64>,
}
impl Cell {
    fn label(s: impl Into<String>) -> Self {
        Self::button(s, Action::None)
    }
    fn button(s: impl Into<String>, action: Action) -> Self {
        Self {
            label: s.into(),
            action,
            active: false,
            slider: None,
            image: None,
            alt: Action::None,
            wide: false,
            kind: Kind::Plain,
            width: None,
        }
    }
    fn active(mut self, v: bool) -> Self {
        self.active = v;
        self
    }
    fn kind(mut self, k: Kind) -> Self {
        self.kind = k;
        self
    }
    fn fixed(mut self, w: f64) -> Self {
        self.width = Some(w);
        self
    }
    fn slider(s: String, v: f64, action: Slider) -> Self {
        let mut c = Self::button(s, Action::Adjust(action));
        c.slider = Some(v.clamp(0., 1.));
        c.wide = true;
        c.kind = Kind::Volume {
            sub: String::new(),
            value: String::new(),
        };
        c
    }
    fn section(s: &str) -> Self {
        Self::label(s).kind(Kind::Section)
    }
    fn icon(glyph: &str, action: Action) -> Self {
        Self::button(glyph, action).kind(Kind::Icon).fixed(32.)
    }
    fn square(icon: &str, label: impl Into<String>, action: Action) -> Self {
        Self::button(label, action)
            .kind(Kind::Square(icon.into()))
            .fixed(64.)
    }
}
#[derive(Default)]
struct Rows(Vec<Vec<Cell>>);
impl Deref for Rows {
    type Target = Vec<Vec<Cell>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for Rows {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl Rows {
    fn info(&mut self, s: impl Into<String>) {
        self.push(vec![Cell::label(s).kind(Kind::Text)]);
    }
    fn section(&mut self, s: &str) {
        self.push(vec![Cell::section(s)]);
    }
}
enum Update {
    Connected(std::result::Result<(), String>),
    Snapshot(Value),
    Event(String, Value),
    Close,
    Apps(Vec<launcher::Entry>),
    Clips(std::result::Result<Vec<clipboard::Item>, String>),
    Image(String, Option<tiny_skia::Pixmap>),
    Profiles(Option<(String, Vec<String>)>),
    Devices(u64, std::result::Result<Vec<control::Device>, String>),
    Status(control::Status),
    Failed(String),
    Rescan(&'static str),
    Position(String, i64),
    MenuChanged(String),
}
struct Model {
    kind: PanelKind,
    seat: String,
    output: Option<String>,
    view: String,
    data: Value,
    tx: Sender,
    rpc: Client,
    month: NaiveDate,
    query: String,
    apps: Vec<launcher::Entry>,
    history: launcher::History,
    clips: Vec<clipboard::Item>,
    images: HashMap<String, Arc<tiny_skia::Pixmap>>,
    pending: HashSet<String>,
    thumbs: HashMap<u64, String>,
    /// Theme icons: the worker and the pixel size each key was asked at.
    icons: Option<icons::Loader>,
    icon_px: HashMap<String, u32>,
    avatar: Option<String>,
    art: Option<(String, String)>,
    expanded: Option<&'static str>,
    connecting: bool,
    discovery: Option<control::Discovery>,
    generation: u64,
    devices: Vec<control::Device>,
    scan_status: Option<String>,
    profiles: Option<(String, Vec<String>)>,
    status: control::Status,
    palette: victoria_ui::palette::Palette,
    menu: Vec<(i32, Value)>,
    menu_icons: HashMap<i32, String>,
    watch: Option<tokio::sync::oneshot::Sender<()>>,
    position: Option<i64>,
    position_for: String,
    leased: HashSet<&'static str>,
    confirm: Option<(&'static str, Instant)>,
    error: String,
    exit: bool,
}
impl Model {
    fn new(options: &Options, data: Value, rpc: Client, tx: Sender) -> Self {
        let palette = victoria_ui::palette::Palette::load(
            data["config"]["settings"]["color_mode"]
                .as_str()
                .unwrap_or("wallpaper"),
            data["config"]["settings"]["accent"].as_str().unwrap_or(""),
        );
        let apps = if options.kind == PanelKind::Launcher {
            launcher::cached()
        } else {
            vec![]
        };
        Self {
            kind: options.kind,
            seat: options.seat.clone(),
            output: options.output.clone(),
            view: options.view.clone(),
            data,
            tx,
            rpc,
            month: calendar::month(calendar::today(), 0),
            query: String::new(),
            apps,
            history: Default::default(),
            clips: vec![],
            images: Default::default(),
            pending: Default::default(),
            thumbs: Default::default(),
            icons: None,
            icon_px: Default::default(),
            avatar: None,
            art: None,
            expanded: None,
            connecting: false,
            discovery: None,
            generation: 0,
            devices: vec![],
            scan_status: None,
            profiles: None,
            status: Default::default(),
            palette,
            menu: vec![],
            menu_icons: Default::default(),
            watch: None,
            position: None,
            position_for: String::new(),
            leased: Default::default(),
            confirm: None,
            error: String::new(),
            exit: false,
        }
    }
    fn title(&self) -> &str {
        match self.kind {
            PanelKind::Control => "Control center",
            PanelKind::Calendar => "Calendar",
            PanelKind::Launcher => "Applications",
            PanelKind::Clipboard => "Clipboard",
            PanelKind::Tray => "Tray menu",
            PanelKind::Mixer if self.view == "source" => "Microphone",
            PanelKind::Mixer => "Audio",
            _ => "Now playing",
        }
    }
    fn rows(&self) -> Rows {
        let mut r = Rows::default();
        match self.kind {
            PanelKind::Control => control::rows(self, &mut r),
            PanelKind::Mixer => mixer::rows(self, &mut r),
            PanelKind::Calendar => calendar::rows(self, &mut r),
            PanelKind::Tray => tray::rows(self, &mut r),
            PanelKind::Media => media::rows(self, &mut r, false),
            PanelKind::Launcher => launcher::rows(self, &mut r),
            PanelKind::Clipboard => clipboard::rows(self, &mut r),
            _ => {}
        }
        r
    }
    fn settings(&self) -> &Value {
        &self.data["config"]["settings"]
    }
    fn string(&self, topic: &str, key: &str) -> &str {
        self.data[topic][key].as_str().unwrap_or("")
    }
    fn media_enabled(&self) -> bool {
        self.settings()["enable_mpris"] == true
    }
    fn weather_enabled(&self) -> bool {
        self.data["quick"]["weatherOn"] == true
            && !self.string("quick", "weatherCity").trim().is_empty()
    }
    fn search(&self) -> bool {
        matches!(self.kind, PanelKind::Launcher | PanelKind::Clipboard)
    }
    fn confirm_label<'a>(&self, label: &'a str) -> &'a str {
        if self
            .confirm
            .is_some_and(|(s, t)| s == label && t.elapsed() < Duration::from_secs(4))
        {
            "Confirm?"
        } else {
            label
        }
    }
    fn confirmed(&mut self, label: &'static str) -> bool {
        if self.confirm_label(label) != label {
            self.confirm = None;
            true
        } else {
            self.confirm = Some((label, Instant::now()));
            false
        }
    }
    fn resources(&mut self) -> Result<()> {
        for (topic, needed) in [
            (
                "audio",
                matches!(self.kind, PanelKind::Control | PanelKind::Mixer),
            ),
            ("tray", self.kind == PanelKind::Tray),
            (
                "weather",
                self.kind == PanelKind::Calendar && self.weather_enabled(),
            ),
            (
                "media",
                matches!(self.kind, PanelKind::Media | PanelKind::Control) && self.media_enabled(),
            ),
        ] {
            if self.leased.contains(topic) != needed {
                self.rpc
                    .call("service.lease", json!({"topic":topic,"on":needed}))?;
                if needed {
                    self.leased.insert(topic);
                } else {
                    self.leased.remove(topic);
                }
            }
        }
        if self.kind == PanelKind::Media && !self.media_enabled() {
            self.exit = true;
        }
        Ok(())
    }
    fn image(
        &mut self,
        key: String,
        load: impl FnOnce() -> std::io::Result<image::DynamicImage> + Send + 'static,
    ) {
        if !self.pending.insert(key.clone()) {
            return;
        }
        let tx = self.tx.clone();
        thread::spawn(move || {
            let img = load().ok().and_then(|i| {
                let bytes = i.to_rgba8();
                let mut p = tiny_skia::Pixmap::new(bytes.width(), bytes.height())?;
                for (pixel, rgba) in p.pixels_mut().iter_mut().zip(bytes.pixels()) {
                    *pixel = tiny_skia::ColorU8::from_rgba(rgba[0], rgba[1], rgba[2], rgba[3])
                        .premultiply();
                }
                Some(p)
            });
            let _ = tx.send(Update::Image(key, img));
        });
    }
    fn load_clipboard(&self) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Update::Clips(clipboard::list().map_err(|e| e.to_string())));
        });
    }
    fn visible_thumbs(&mut self, ids: &[u64]) {
        for id in ids {
            let Some(i) = self.clips.iter().find(|i| i.id == *id && i.binary).cloned() else {
                continue;
            };
            let key = format!("clip-{id}");
            self.thumbs.insert(*id, key.clone());
            self.image(key, move || {
                clipboard::load_image(&clipboard::thumbnail(&i)?, 64)
            });
        }
    }
    /// Load the theme icons of the visible rows at `px` physical pixels.
    fn visible_icons(&mut self, keys: &[String], px: u32) {
        for key in keys {
            if self.icon_px.get(key) == Some(&px) {
                continue;
            }
            let Some(name) = key.strip_prefix("icon:") else {
                continue;
            };
            self.icon_px.insert(key.clone(), px);
            self.icons
                .get_or_insert_with(|| icons::Loader::new(self.tx.clone()))
                .request(key.clone(), name.to_owned(), px);
        }
    }
    fn media_state(&mut self) {
        if self.kind != PanelKind::Media {
            return;
        }
        if let Some(p) = media::player(self) {
            let url = p["art_url"].as_str().unwrap_or("").to_owned();
            let bus = p["bus"].as_str().unwrap_or("").to_owned();
            let track = p["track"].as_str().unwrap_or("");
            let token = format!("{bus}/{track}");
            if token != self.position_for {
                self.position_for = token.clone();
                self.position = None;
                let tx = self.tx.clone();
                thread::spawn(move || {
                    if let Some(pos) = media::position(&bus) {
                        let _ = tx.send(Update::Position(token, pos));
                    }
                });
            }
            if !url.is_empty() {
                self.art = Some((url.clone(), url.clone()));
                self.image(url.clone(), move || media::artwork(&url));
            } else {
                self.art = None;
            }
        } else {
            self.art = None;
            self.position = None;
        }
    }
    fn start(&mut self) -> Result<()> {
        self.resources()?;
        match self.kind {
            PanelKind::Launcher => {
                self.history = launcher::history();
                let tx = self.tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(Update::Apps(launcher::index()));
                });
            }
            PanelKind::Clipboard => self.load_clipboard(),
            PanelKind::Control => {
                let tx = self.tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(Update::Profiles(control::profiles()));
                    let _ = tx.send(Update::Status(control::status()));
                });
                self.avatar = Some("avatar".into());
                self.image("avatar".into(), || {
                    let cached = paths::cache_dir().join("face-round.png");
                    clipboard::load_image(&cached, 64).or_else(|_| {
                        clipboard::load_image(
                            &PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                                .join(".face"),
                            64,
                        )
                    })
                });
            }
            PanelKind::Tray if tray::item(self).is_some() => self.open_menu()?,
            _ => {}
        }
        self.media_state();
        Ok(())
    }
    fn open_menu(&mut self) -> Result<()> {
        self.menu.clear();
        let Some(i) = tray::item(self) else {
            return Ok(());
        };
        self.watch = tray::watch(i, self.tx.clone());
        self.menu_node(0, false)
    }
    fn menu_node(&mut self, id: i32, replace: bool) -> Result<()> {
        let args = tray::args(self, id, if replace { "layout" } else { "about-to-show" })
            .ok_or("tray item disappeared")?;
        let layout = self.rpc.call("tray.menu", args)?["layout"].take();
        if replace {
            self.menu.pop();
        }
        self.menu_icons.clear();
        for child in layout["children"].as_array().into_iter().flatten() {
            let id = child["id"].as_i64().unwrap_or(0) as i32;
            let props = &child["props"];
            let key = format!("menu-{}-{}-{id}", self.view, self.generation);
            if let Some(load) = tray::icon(props) {
                self.menu_icons.insert(id, key.clone());
                self.image(key, load);
            }
        }
        self.menu.push((id, layout));
        Ok(())
    }
    fn update(&mut self, msg: Update) -> Result<()> {
        match msg {
            Update::Snapshot(v) => {
                self.data = v;
                self.resources()?;
                self.media_state();
            }
            Update::Event(t, v) => {
                self.data[&t] = v;
                if t == "config" || t == "quick" {
                    self.resources()?;
                }
                if t == "media" {
                    self.media_state();
                }
                if t == "tray" && self.kind == PanelKind::Tray {
                    if tray::item(self).is_some() && self.menu.is_empty() {
                        self.open_menu()?;
                    } else if tray::item(self).is_none() {
                        self.menu.clear();
                        self.watch = None;
                    }
                }
            }
            Update::Close => self.exit = true,
            Update::Apps(v) => self.apps = v,
            Update::Clips(v) => {
                self.clips = v.map_err(std::io::Error::other)?;
            }
            Update::Image(key, Some(img)) => {
                self.images.insert(key, Arc::new(img));
            }
            Update::Image(_, None) => {}
            Update::Profiles(v) => self.profiles = v,
            Update::Status(v) => self.status = v,
            Update::Connected(result) => {
                self.connecting = false;
                match result {
                    Ok(()) => self.exit = true,
                    Err(e) => self.error = e,
                }
            }
            Update::Failed(e) => self.error = e,
            Update::Rescan(kind) if self.expanded == Some(kind) => {
                self.discovery.take();
                self.generation += 1;
                self.devices.clear();
                self.scan_status = None;
                self.discovery = Some(control::discover(kind, self.generation, self.tx.clone()));
            }
            Update::Devices(g, r) if g == self.generation && self.expanded.is_some() => match r {
                Ok(v) => {
                    self.devices = v;
                    self.scan_status = Some("No devices found".into());
                }
                Err(e) => self.scan_status = Some(e),
            },
            Update::Position(key, pos) if key == self.position_for => self.position = Some(pos),
            Update::MenuChanged(service)
                if tray::item(self).is_some_and(|i| i["service"] == service) =>
            {
                if let Some((id, _)) = self.menu.last() {
                    self.generation += 1;
                    self.menu_node(*id, true)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn act(&mut self, a: Action) -> Result<()> {
        self.error.clear();
        if !matches!(a, Action::Wipe | Action::Power(..)) {
            self.confirm = None;
        }
        match a {
            Action::None | Action::Adjust(_) => {}
            Action::Rpc(op, args, close) => {
                let v = self.rpc.call(op, args)?;
                if v["moved_failed"].as_array().is_some_and(|v| !v.is_empty()) {
                    self.error = format!("Could not move streams {}", v["moved_failed"]);
                }
                self.exit = close;
            }
            Action::Script(s) => {
                Command::new(paths::scripts_dir().join("victoria-action.sh"))
                    .arg(s)
                    .spawn()?;
                self.exit = true;
            }
            Action::Run(s) => {
                // Optimistic flip; the real state follows when the script ends.
                match s {
                    "performance" => self.status.performance = !self.status.performance,
                    "focus" => self.status.focus = !self.status.focus,
                    _ => {}
                }
                let tx = self.tx.clone();
                let mut cmd = Command::new(paths::scripts_dir().join("victoria-action.sh"));
                cmd.arg(s).stdin(std::process::Stdio::null());
                thread::spawn(move || {
                    match cmd.output() {
                        Ok(out) if !out.status.success() => {
                            let msg = String::from_utf8_lossy(&out.stderr);
                            let msg = msg.trim().lines().last().unwrap_or("").to_owned();
                            let _ = tx.send(Update::Failed(if msg.is_empty() {
                                format!("{s} failed")
                            } else {
                                msg
                            }));
                        }
                        Err(e) => {
                            let _ = tx.send(Update::Failed(format!("{s}: {e}")));
                        }
                        _ => {}
                    }
                    let _ = tx.send(Update::Status(control::status()));
                });
            }
            Action::Radio(kind, on) => {
                if kind == "Wi-Fi" {
                    self.status.wifi = Some(on);
                } else {
                    self.status.bluetooth = Some(on);
                }
                if !on && self.expanded == Some(kind) {
                    // Stops Bluetooth discovery / Wi-Fi scanning before the radio goes away.
                    self.discovery.take();
                    self.generation += 1;
                    self.devices.clear();
                    self.scan_status = None;
                }
                let tx = self.tx.clone();
                let expanded = self.expanded == Some(kind);
                thread::spawn(move || {
                    let r = if kind == "Wi-Fi" {
                        control::set_wifi_enabled(on)
                    } else {
                        control::set_bluetooth_powered(on)
                    };
                    if let Err(e) = r {
                        let _ = tx.send(Update::Failed(e.to_string()));
                    } else if on && expanded {
                        // Give the radio a moment, then rescan the open list.
                        thread::sleep(Duration::from_millis(600));
                        let _ = tx.send(Update::Rescan(kind));
                    }
                    let _ = tx.send(Update::Status(control::status()));
                });
            }
            Action::Power(label, op) => {
                if self.confirmed(label) {
                    Command::new("python3")
                        .arg(paths::scripts_dir().join("session-controls.py"))
                        .arg(op)
                        .spawn()?;
                    self.exit = true;
                }
            }
            Action::Month(n) => self.month = calendar::month(self.month, n),
            Action::Today => self.month = calendar::month(calendar::today(), 0),
            Action::View(view) => {
                self.view = view;
                self.media_state();
            }
            Action::Copy(id) => {
                clipboard::copy(
                    self.clips
                        .iter()
                        .find(|i| i.id == id)
                        .ok_or("item disappeared")?,
                )?;
                self.exit = true;
            }
            Action::Wipe => {
                if self.confirmed("Clear all") {
                    if !Command::new("cliphist").arg("wipe").status()?.success() {
                        return Err("cliphist wipe failed".into());
                    }
                    self.load_clipboard();
                }
            }
            Action::Launch(id) => {
                launcher::launch(
                    self.apps
                        .iter()
                        .find(|e| e.id == id)
                        .ok_or("application disappeared")?,
                )?;
                self.exit = true;
            }
            Action::Result(n) => {
                launcher::copy_result(&n)?;
                self.exit = true;
            }
            Action::Expand(kind) => {
                self.discovery.take();
                self.generation += 1;
                self.devices.clear();
                self.scan_status = None;
                if self.expanded == Some(kind) {
                    self.expanded = None;
                } else {
                    self.expanded = Some(kind);
                    self.discovery =
                        Some(control::discover(kind, self.generation, self.tx.clone()));
                }
            }
            Action::Connect(kind, d) => {
                if !self.connecting {
                    self.connecting = true;
                    let tx = self.tx.clone();
                    thread::spawn(move || {
                        let result = control::connect(kind, &d).map_err(|e| e.to_string());
                        let _ = tx.send(Update::Connected(result));
                    });
                }
            }
            Action::NextProfile => {
                if let Some((active, list)) = &mut self.profiles {
                    if !list.is_empty() {
                        let i = list.iter().position(|p| p == active).map_or(0, |i| i + 1);
                        let next = list[i % list.len()].clone();
                        let previous = std::mem::replace(active, next.clone());
                        let tx = self.tx.clone();
                        thread::spawn(move || {
                            let result = control::profile(&next);
                            if let Err(e) = &result {
                                let _ = tx.send(Update::Failed(e.to_string()));
                            }
                            // Always the daemon's answer, also after a failure.
                            let now = control::profiles();
                            if result.is_ok() && now.as_ref().is_some_and(|(a, _)| *a == previous) {
                                let _ = tx.send(Update::Failed(format!(
                                    "Power profile is still {previous}"
                                )));
                            }
                            let _ = tx.send(Update::Profiles(now));
                        });
                    }
                }
            }
            Action::Close => self.exit = true,
            Action::Spawn(script) => {
                Command::new("bash")
                    .arg(paths::scripts_dir().join(script))
                    .spawn()?;
                self.exit = true;
            }
            Action::ClearNotifications => {
                for n in self.data["notifications"].as_array().into_iter().flatten() {
                    self.rpc.call("notification.close", json!({"id":n["id"]}))?;
                }
            }
            Action::Media(bus, k, v) => media::set(&bus, k, &v)?,
            Action::TrayOpen(id) => {
                self.view = id;
                self.open_menu()?;
            }
            Action::Menu(id, true) => self.menu_node(id, false)?,
            Action::Menu(id, false) => {
                self.rpc.call(
                    "tray.menu",
                    tray::args(self, id, "clicked").ok_or("item disappeared")?,
                )?;
                self.exit = true;
            }
            Action::Back => {
                self.menu.pop();
                if let Some((id, _)) = self.menu.last() {
                    self.menu_node(*id, true)?;
                }
            }
        }
        Ok(())
    }
    fn delete(&mut self, id: u64) -> Result<()> {
        clipboard::delete(
            self.clips
                .iter()
                .find(|i| i.id == id)
                .ok_or("item disappeared")?,
        )?;
        self.load_clipboard();
        Ok(())
    }
    fn slide(&mut self, kind: &Slider, f: f64, release: bool) -> Result<()> {
        match kind {
            Slider::Volume(target, id) => {
                self.rpc
                    .call("audio.set", json!({"target":target,"id":id,"value":f}))?;
            }
            Slider::Temperature => {
                self.rpc.call(
                    "quick.set",
                    json!({"key":"nightTemp","value":(2500.+3500.*f).round() as u32}),
                )?;
            }
            Slider::Seek(bus, track, len) => {
                let pos = (*len as f64 * f) as i64;
                self.position = Some(pos);
                if release {
                    media::set(bus, "Position", &json!({"position":pos,"track":track}))?;
                }
            }
        }
        Ok(())
    }
}
struct Options {
    kind: PanelKind,
    seat: String,
    output: Option<String>,
    anchor: Option<(i32, i32)>,
    view: String,
}
impl Options {
    fn parse() -> Result<Self> {
        let mut args = std::env::args().skip(1);
        let kind = args
            .next()
            .and_then(|s| PanelKind::parse(&s))
            .ok_or("expected control, mixer, calendar, media, tray, launcher or clipboard")?;
        if matches!(kind, PanelKind::Wallpaper | PanelKind::Settings) {
            return Err("handled by Settings".into());
        }
        let mut o = Self {
            kind,
            seat: std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into()),
            output: None,
            anchor: None,
            view: String::new(),
        };
        while let Some(key) = args.next() {
            let value = args.next().ok_or("missing argument")?;
            match key.as_str() {
                "--seat" => o.seat = value,
                "--view" => o.view = value,
                "--output" => o.output = Some(value),
                "--anchor" => {
                    o.anchor = Some((value.parse()?, args.next().ok_or("missing y")?.parse()?))
                }
                _ => return Err(format!("unknown option {key}").into()),
            }
        }
        Ok(o)
    }
}
fn run() -> Result<()> {
    let options = Options::parse()?;
    let sock = paths::socket_path();
    let role = format!("panels/{}/{}", options.kind.as_str(), options.seat);
    let mut events = match Client::connect(&sock, &role, DEFAULT_DEADLINE) {
        Err(victoria_common::ipc::ClientError::Remote(e))
            if e.code == victoria_common::ipc::ErrorCode::Busy =>
        {
            return Ok(())
        }
        other => other?,
    };
    if events.hello["closing"] == true {
        return Ok(());
    }
    let topics: &[&str] = match options.kind {
        PanelKind::Control => &[
            "config",
            "quick",
            "audio",
            "media",
            "capture",
            "notifications",
        ],
        PanelKind::Calendar => &["config", "quick", "weather"],
        PanelKind::Mixer => &["config", "audio"],
        PanelKind::Tray => &["config", "tray"],
        PanelKind::Media => &["config", "media"],
        _ => &["config"],
    };
    let args = json!({"topics":topics});
    let data = events.call("subscribe", args.clone())?["snapshot"].take();
    let rpc = Client::connect(&sock, "panel-actions", DEFAULT_DEADLINE)?;
    let (tx, rx) = channel::channel();
    let m = Model::new(&options, data, rpc, tx.clone());
    events.set_timeout(None)?;
    thread::spawn(move || {
        while let Ok(ev) = events.next_event() {
            let msg = if ev.event == "resync" {
                match events.call("subscribe", args.clone()) {
                    Ok(mut v) => Update::Snapshot(v["snapshot"].take()),
                    Err(_) => break,
                }
            } else {
                Update::Event(ev.event, ev.data)
            };
            if tx.send(msg).is_err() {
                return;
            }
        }
        let _ = tx.send(Update::Close);
    });
    surface::run(options, m, rx)
}
fn main() {
    surface::stamp(
        &std::env::var_os("VICTORIA_PANEL_TRACE").map(std::path::PathBuf::from),
        "started",
    );
    if let Err(e) = run() {
        eprintln!("victoria-panels: {e}");
        std::process::exit(1);
    }
}

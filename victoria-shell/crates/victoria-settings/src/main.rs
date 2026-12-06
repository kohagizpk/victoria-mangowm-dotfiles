//! victoria-settings: Victoria Settings and the wallpaper picker.
//!
//! An ephemeral process (0 MB while closed): one layer surface drawn on the
//! CPU (tiny-skia + cosmic-text), opened by the daemon (`panel.open settings`
//! or `wallpaper`) and gone with `exit(0)` when closed.
//!
//!   victoria-settings [--view PAGE] [--output NAME] [--seat SEAT]
//!   victoria-settings --wallpaper [--output NAME]
//!   victoria-settings --migrate        v1 → v2 of settings.json/quick.json

mod apply;
mod avatar;
mod builder;
mod editor;
mod ui;
mod wallpaper;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use victoria_common::config::{Module, Zone};
use victoria_common::ipc::{Client, ClientError, ErrorCode, DEFAULT_DEADLINE};
use victoria_common::paths;
use victoria_ui::sctk::reexports::calloop::channel;

use builder::{Builder, Op};
use editor::{Editor, Kind, Tab, Val, F};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub enum Update {
    Config(Value),
    Close,
    Applied(std::result::Result<apply::Done, apply::Failure>),
    Health(Vec<(bool, String, String)>),
    Thumb(String, Option<tiny_skia::Pixmap>),
    WallDone(std::result::Result<String, String>),
    /// Round preview of the profile picture (None: there is none).
    Avatar(Option<tiny_skia::Pixmap>),
    /// A picture was chosen/removed (Ok(true)), cancelled (Ok(false)) or failed.
    AvatarDone(std::result::Result<bool, String>),
    Image(String, Option<tiny_skia::Pixmap>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Confirm {
    Save,
    Discard,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Text {
    Field(F),
    Format,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Wall {
    Select(usize),
    Apply(bool),
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Act {
    None,
    Tab(Tab),
    Field(F),
    Edit(Text),
    Bar(Op),
    Apply,
    Discard,
    Close,
    Confirm(Confirm),
    Health(&'static str),
    Lock,
    LegacySetup,
    Wall(Wall),
    /// Profile picture: choose…, remove, or one of `~/Pictures/Avatars`.
    Avatar(AvatarOp),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AvatarOp {
    Choose,
    Remove,
    Gallery(usize),
}

pub struct Options {
    pub wallpaper: bool,
    pub migrate: bool,
    pub output: Option<String>,
    pub seat: String,
    pub view: String,
}

impl Options {
    fn parse() -> std::result::Result<Options, String> {
        let mut o = Options {
            wallpaper: false,
            migrate: false,
            output: None,
            seat: std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into()),
            view: String::new(),
        };
        let mut args = std::env::args().skip(1);
        while let Some(a) = args.next() {
            let mut value = || args.next().ok_or(format!("{a} needs a value"));
            match a.as_str() {
                "--wallpaper" | "wallpaper" => o.wallpaper = true,
                "settings" => {}
                "--migrate" => o.migrate = true,
                "--output" => o.output = Some(value()?),
                "--seat" => o.seat = value()?,
                "--view" => o.view = value()?,
                "--anchor" => {
                    value()?;
                    value()?;
                }
                "-V" | "--version" => {
                    println!("victoria-settings {}", env!("CARGO_PKG_VERSION"));
                    std::process::exit(0);
                }
                "-h" | "--help" => {
                    return Err("usage: victoria-settings [--view PAGE] [--output NAME] | --wallpaper [--output NAME] | --migrate".into())
                }
                _ => return Err(format!("unknown argument {a:?}")),
            }
        }
        if !o.view.is_empty() && Tab::parse(&o.view).is_none() {
            return Err(format!("unknown page {:?}", o.view));
        }
        Ok(o)
    }
}

/// Wallpaper picker state.
pub struct Picker {
    pub entries: Vec<wallpaper::Entry>,
    pub selected: usize,
    pub row: usize,
    pub thumbs: HashMap<String, Arc<tiny_skia::Pixmap>>,
    pub queue: wallpaper::Queue,
    pub last_click: Option<(usize, Instant)>,
}

pub struct App {
    pub wallpaper: bool,
    pub output: Option<String>,
    pub ed: Editor,
    pub tab: Tab,
    pub b: Builder,
    pub focus: Option<String>,
    pub editing: Option<Text>,
    pub confirm: bool,
    pub close_after_apply: bool,
    pub applying: bool,
    pub status: String,
    pub error: String,
    pub scroll: HashMap<Tab, f64>,
    pub health: Option<Vec<(bool, String, String)>>,
    pub collectors: Vec<String>,
    pub shortcuts: Vec<(String, String)>,
    pub picker: Option<Picker>,
    /// Profile picture preview, `~/Pictures/Avatars` and their thumbnails.
    pub avatar: Option<Arc<tiny_skia::Pixmap>>,
    pub avatars: Vec<PathBuf>,
    pub images: HashMap<String, Arc<tiny_skia::Pixmap>>,
    /// The file chooser is open: the window steps aside until it closes.
    pub picking: bool,
    pub daemon: bool,
    pub tx: channel::Sender<Update>,
    pub exit: bool,
}

impl App {
    fn new(o: &Options, config: &Value, daemon: bool, tx: channel::Sender<Update>) -> App {
        let root = paths::config_root();
        let mut app = App {
            wallpaper: o.wallpaper,
            output: o.output.clone(),
            ed: Editor::new(root.clone(), config),
            tab: Tab::parse(&o.view).unwrap_or(Tab::Appearance),
            b: Builder::default(),
            focus: None,
            editing: None,
            confirm: false,
            close_after_apply: false,
            applying: false,
            status: String::new(),
            error: String::new(),
            scroll: HashMap::new(),
            health: None,
            collectors: vec![],
            shortcuts: vec![],
            picker: None,
            avatar: None,
            avatars: vec![],
            images: HashMap::new(),
            picking: false,
            daemon,
            tx,
            exit: false,
        };
        if !daemon && !o.wallpaper {
            app.error = "The Victoria daemon is not running: changes cannot be applied.".into();
        }
        app
    }

    /// Work that may wait for disk or other processes: after the first frame.
    fn start(&mut self) {
        if self.wallpaper {
            let entries = wallpaper::list(&wallpaper::folder());
            let last = std::fs::read_to_string(paths::state_dir().join("last-wallpaper"))
                .ok()
                .map(|s| {
                    let s = s.trim();
                    match s.strip_prefix("~/") {
                        Some(r) => {
                            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(r)
                        }
                        None => PathBuf::from(s),
                    }
                });
            let selected = last
                .and_then(|p| entries.iter().position(|e| e.path == p))
                .unwrap_or(0);
            let queue = wallpaper::Queue::default();
            for e in &entries {
                queue.push_back(e.clone());
            }
            let tx = self.tx.clone();
            wallpaper::spawn_workers(queue.clone(), 2, move |k, p| {
                tx.send(Update::Thumb(k, p)).is_ok()
            });
            self.picker = Some(Picker {
                entries,
                selected,
                row: selected / ui::WALL_COLS,
                thumbs: HashMap::new(),
                queue,
                last_click: None,
            });
            return;
        }
        self.shortcuts = shortcuts(&self.ed.root);
        self.load_avatar();
        self.avatars = avatar::gallery();
        let (tx, list) = (self.tx.clone(), self.avatars.clone());
        thread::spawn(move || {
            for (i, p) in list.iter().enumerate() {
                if tx
                    .send(Update::Image(format!("avatar:{i}"), avatar::thumb(p, 128)))
                    .is_err()
                {
                    return;
                }
            }
        });
        if self.tab == Tab::Health {
            self.run_health();
        }
    }

    fn load_avatar(&self) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Update::Avatar(avatar::preview(192)));
        });
    }

    fn avatar(&mut self, op: AvatarOp) {
        if self.picking {
            return;
        }
        let tx = self.tx.clone();
        match op {
            AvatarOp::Remove => {
                let r = avatar::remove().map(|_| true);
                self.update(Update::AvatarDone(r));
            }
            AvatarOp::Gallery(i) => {
                let Some(p) = self.avatars.get(i).cloned() else {
                    return;
                };
                thread::spawn(move || {
                    let _ = tx.send(Update::AvatarDone(avatar::set(&p).map(|_| true)));
                });
            }
            AvatarOp::Choose => {
                self.picking = true;
                self.status = "Choose a picture in the file chooser…".into();
                thread::spawn(move || {
                    let r = match avatar::pick() {
                        Ok(Some(p)) => avatar::set(&p).map(|_| true),
                        Ok(None) => Ok(false),
                        Err(e) => Err(e),
                    };
                    let _ = tx.send(Update::AvatarDone(r));
                });
            }
        }
    }

    pub fn set_tab(&mut self, t: Tab) {
        if self.tab != t {
            self.tab = t;
            self.focus = None;
            self.editing = None;
            self.b.catalog = false;
            if self.b.reorder.is_some() {
                self.b.cancel_reorder(&mut self.ed.draft.settings);
            }
            if t == Tab::Health && self.health.is_none() {
                self.run_health();
            }
        }
    }

    fn run_health(&mut self) {
        let tx = self.tx.clone();
        let root = self.ed.root.clone();
        thread::spawn(move || {
            let _ = tx.send(Update::Health(health(&root)));
        });
        if self.daemon {
            if let Ok(mut c) =
                Client::connect(&paths::socket_path(), "settings-health", DEFAULT_DEADLINE)
            {
                if let Ok(s) = c.call("status", json!({})) {
                    self.collectors = s["collectors"]
                        .as_object()
                        .map(|m| {
                            m.iter()
                                .map(|(k, v)| {
                                    format!(
                                        "{k}: {} consumer(s), {}",
                                        v["consumers"],
                                        if v["active"] == true {
                                            "active"
                                        } else {
                                            "idle"
                                        }
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                }
            }
        }
    }

    pub fn update(&mut self, u: Update) {
        match u {
            Update::Config(v) => {
                if !self.applying {
                    let before = self.ed.revision;
                    let dirty = self.ed.dirty();
                    if dirty {
                        // Kept until Apply: the merge happens on conflict.
                        self.ed.remote = v["revision"].as_u64();
                        if self.ed.remote != Some(before) {
                            self.status =
                                "The configuration changed elsewhere; Apply will show any conflict"
                                    .into();
                        }
                    } else {
                        self.ed.rebase(&v);
                    }
                }
            }
            Update::Close => self.request_close(),
            Update::Applied(r) => {
                self.applying = false;
                match r {
                    Ok(done) => {
                        let rev = done.config["revision"]
                            .as_u64()
                            .unwrap_or(self.ed.revision + 1);
                        self.ed.committed(rev);
                        self.ed.rebase(&done.config);
                        self.error.clear();
                        let mut msg = String::from("Applied");
                        for n in &done.notes {
                            msg.push_str(" · ");
                            msg.push_str(n);
                        }
                        let shadow = self.shadow_note();
                        if !shadow.is_empty() {
                            msg.push_str(" · ");
                            msg.push_str(&shadow);
                        }
                        self.status = msg;
                        if self.close_after_apply {
                            self.exit = true;
                        }
                    }
                    Err(apply::Failure::Conflict(fresh)) => {
                        self.close_after_apply = false;
                        if fresh.is_object() {
                            self.ed.rebase(&fresh);
                        }
                        self.error = if self.ed.conflicts.is_empty() {
                            "Saved elsewhere meanwhile; your edits were kept. Apply again.".into()
                        } else {
                            "Changed elsewhere: your values are kept for the fields listed above. Apply again to keep them.".into()
                        };
                    }
                    Err(apply::Failure::Invalid(list)) => {
                        self.close_after_apply = false;
                        self.error = apply::Failure::Invalid(list.clone()).to_string();
                        self.ed.diagnostics = list;
                    }
                    Err(e) => {
                        self.close_after_apply = false;
                        self.error = e.to_string();
                    }
                }
            }
            Update::Health(rows) => self.health = Some(rows),
            Update::Avatar(p) => self.avatar = p.map(Arc::new),
            Update::AvatarDone(r) => {
                self.picking = false;
                match r {
                    Ok(true) => {
                        self.error.clear();
                        self.status = if avatar::exists() {
                            "Profile picture updated".into()
                        } else {
                            "Profile picture removed".into()
                        };
                        self.avatar = None;
                        self.load_avatar();
                    }
                    Ok(false) => self.status.clear(),
                    Err(e) => self.error = e,
                }
            }
            Update::Image(k, Some(p)) => {
                self.images.insert(k, Arc::new(p));
            }
            Update::Image(_, None) => {}
            Update::Thumb(k, p) => {
                if let (Some(pk), Some(p)) = (&mut self.picker, p) {
                    pk.thumbs.insert(k, Arc::new(p));
                }
            }
            Update::WallDone(r) => {
                self.applying = false;
                match r {
                    Ok(msg) => {
                        self.status = msg;
                        self.exit = true;
                    }
                    Err(e) => self.error = e,
                }
            }
        }
    }

    fn shadow_note(&self) -> String {
        let list: Vec<String> = editor::F::ALL
            .iter()
            .filter_map(|f| self.ed.shadowed(*f).map(|k| format!("{} ({k})", f.label())))
            .collect();
        if list.is_empty() {
            String::new()
        } else {
            format!("local/custom.conf still overrides {}", list.join(", "))
        }
    }

    /// Esc, ×, focus loss or `panel.close`.
    pub fn request_close(&mut self) {
        if self.wallpaper {
            if !self.applying {
                self.exit = true;
            }
            return;
        }
        if self.ed.dirty() && !self.ed.read_only {
            self.confirm = true;
            self.focus = Some("confirm:cancel".into());
        } else {
            self.exit = true;
        }
    }

    pub fn act(&mut self, a: Act, dir: i64) {
        self.error.clear();
        match a {
            Act::None => {}
            Act::Tab(t) => self.set_tab(t),
            Act::Field(f) => {
                let d = if dir == 0 { 1 } else { dir };
                match f.kind() {
                    Kind::Text { .. } => self.editing = Some(Text::Field(f)),
                    _ => f.step(&mut self.ed.draft, d),
                }
            }
            Act::Edit(t) => {
                self.editing = if self.editing == Some(t) {
                    None
                } else {
                    Some(t)
                };
            }
            Act::Bar(op) => {
                if let Some(m) = self.b.op(&mut self.ed.draft.settings, op) {
                    self.status = m;
                }
                if let Op::Add(_) = op {
                    self.focus = self.b.selected.as_ref().map(|id| format!("chip:{id}"));
                }
                if op == Op::OpenCatalog {
                    self.focus = Some(format!("cat:{}", Module::ALL[0].as_str()));
                }
            }
            Act::Apply => self.start_apply(false),
            Act::Avatar(op) => self.avatar(op),
            Act::Discard => {
                self.ed.discard();
                self.b = Builder::default();
                self.editing = None;
                self.status = "Changes discarded".into();
            }
            Act::Close => self.request_close(),
            Act::Confirm(c) => {
                self.confirm = false;
                self.focus = None;
                match c {
                    Confirm::Save => self.start_apply(true),
                    Confirm::Discard => {
                        self.ed.discard();
                        self.exit = true;
                    }
                    Confirm::Cancel => {}
                }
            }
            Act::Health(what) => {
                let script = match what {
                    "colors" => "wallust-reload.sh",
                    "wallpaper" => "wallpaper-start.sh",
                    _ => {
                        self.health = None;
                        self.run_health();
                        return;
                    }
                };
                let path = paths::scripts_dir().join(script);
                match Command::new("bash")
                    .arg(&path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(_) => self.status = format!("Started {script}"),
                    Err(e) => self.error = format!("{script}: {e}"),
                }
            }
            Act::Lock => match apply::connect("settings-lock")
                .map_err(|e| e.to_string())
                .and_then(|mut c| {
                    c.call("session.action", json!({"action": "lock"}))
                        .map_err(|e| e.to_string())
                }) {
                Ok(_) => self.status = "Locked".into(),
                Err(e) => self.error = e,
            },
            Act::LegacySetup => {
                let r = Command::new("python3")
                    .arg(paths::scripts_dir().join("victoria-controls.py"))
                    .args(["--setup", "--gtk"])
                    .stdin(Stdio::null())
                    .spawn();
                match r {
                    Ok(_) => self.status = "Opened the monitor setup wizard".into(),
                    Err(e) => self.error = e.to_string(),
                }
            }
            Act::Wall(w) => self.wall(w),
        }
    }

    fn start_apply(&mut self, close: bool) {
        if self.applying {
            return;
        }
        if !self.ed.dirty() {
            self.status = "Nothing to apply".into();
            if close {
                self.exit = true;
            }
            return;
        }
        if self.ed.read_only {
            self.error =
                "settings.json was written by a newer Victoria; it is read-only here".into();
            return;
        }
        if !self.daemon {
            self.error = "The Victoria daemon is not running: nothing was changed".into();
            return;
        }
        self.b.reorder = None;
        self.editing = None;
        self.applying = true;
        self.close_after_apply = close;
        self.status = "Applying…".into();
        let (base, draft, rev) = (
            self.ed.base.clone(),
            self.ed.draft.clone(),
            self.ed.revision,
        );
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Update::Applied(apply::apply(&base, &draft, rev)));
        });
    }

    fn wall(&mut self, w: Wall) {
        let Some(p) = &mut self.picker else {
            return;
        };
        match w {
            Wall::Select(i) => {
                let now = Instant::now();
                let double = p.last_click.is_some_and(|(j, t)| {
                    j == i && now.duration_since(t) < Duration::from_millis(450)
                });
                p.selected = i.min(p.entries.len().saturating_sub(1));
                p.last_click = Some((i, now));
                if double {
                    self.wall(Wall::Apply(false));
                }
            }
            Wall::Apply(all) => {
                if self.applying {
                    return;
                }
                let Some(e) = p.entries.get(p.selected).cloned() else {
                    self.error = "No wallpaper selected".into();
                    return;
                };
                self.applying = true;
                self.status = format!("Applying {}…", e.name);
                let output = if all { None } else { self.output.clone() };
                let tx = self.tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(Update::WallDone(wallpaper::apply(
                        &e.path,
                        output.as_deref(),
                    )));
                });
            }
            Wall::Cancel => self.request_close(),
        }
    }

    /// Typed text goes to the field being edited.
    pub fn type_text(&mut self, s: &str) {
        match self.editing {
            Some(Text::Field(f)) => {
                if let (Kind::Text { max }, Val::Text(mut cur)) = (f.kind(), f.get(&self.ed.draft))
                {
                    for c in s.chars().filter(|c| !c.is_control()) {
                        if cur.chars().count() < max {
                            cur.push(c);
                        }
                    }
                    f.set(&mut self.ed.draft, Val::Text(cur));
                }
            }
            Some(Text::Format) => {
                if let Some(c) = self.selected_chip_mut() {
                    let mut cur = c.options.format.clone().unwrap_or_default();
                    for ch in s.chars().filter(|c| !c.is_control()) {
                        if cur.chars().count() < 120 {
                            cur.push(ch);
                        }
                    }
                    c.options.format = Some(cur);
                }
            }
            None => {}
        }
    }

    pub fn backspace(&mut self) {
        match self.editing {
            Some(Text::Field(f)) => {
                if let Val::Text(mut cur) = f.get(&self.ed.draft) {
                    cur.pop();
                    f.set(&mut self.ed.draft, Val::Text(cur));
                }
            }
            Some(Text::Format) => {
                if let Some(c) = self.selected_chip_mut() {
                    let mut cur = c.options.format.clone().unwrap_or_default();
                    cur.pop();
                    c.options.format = (!cur.is_empty()).then_some(cur);
                }
            }
            None => {}
        }
    }

    fn selected_chip_mut(&mut self) -> Option<&mut victoria_common::config::Chip> {
        let id = self.b.selected.clone()?;
        builder::chip_mut(&mut self.ed.draft.settings.bar_layout, &id)
    }

    /// Esc: leave the innermost mode first.
    pub fn escape(&mut self) {
        if self.confirm {
            self.act(Act::Confirm(Confirm::Cancel), 0);
        } else if self.editing.take().is_some() {
        } else if self.b.catalog {
            self.b.catalog = false;
            self.focus = Some("bar:add".into());
        } else if self.b.cancel_reorder(&mut self.ed.draft.settings) {
            self.status = "Reorder cancelled".into();
        } else {
            self.request_close();
        }
    }

    /// Arrow keys on the builder in reorder mode.
    pub fn reorder_key(&mut self, dx: i32, dy: i32) -> bool {
        if self.b.reorder.is_none() || self.tab != Tab::Bar {
            return false;
        }
        let op = match (dx, dy) {
            (0, -1) => Op::Up,
            (0, 1) => Op::Down,
            (d, 0) => {
                let Some(id) = self.b.selected.clone() else {
                    return false;
                };
                let Some((z, _)) = builder::find(&self.ed.draft.settings.bar_layout, &id) else {
                    return false;
                };
                let zi = Zone::ALL.iter().position(|x| *x == z).unwrap_or(0) as i32 + d;
                if !(0..3).contains(&zi) {
                    return true;
                }
                Op::ToZone(Zone::ALL[zi as usize])
            }
            _ => return false,
        };
        self.act(Act::Bar(op), 0);
        true
    }
}

// ---------------------------------------------------------------------------
// Shortcuts and health (read-only pages)
// ---------------------------------------------------------------------------

fn shortcuts(root: &std::path::Path) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    fn visit(
        p: PathBuf,
        rows: &mut Vec<(String, String)>,
        seen: &mut std::collections::HashSet<PathBuf>,
    ) {
        let Ok(p) = std::fs::canonicalize(&p) else {
            return;
        };
        if !seen.insert(p.clone()) || seen.len() > 64 {
            return;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            return;
        };
        let dir = p.parent().map(PathBuf::from).unwrap_or_default();
        for raw in text.lines() {
            let line = raw.trim();
            if let Some(v) = line.strip_prefix("source=") {
                let v = v.trim();
                let path = match v.strip_prefix("~/") {
                    Some(r) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(r),
                    None if v.starts_with('/') => PathBuf::from(v),
                    None => dir.join(v),
                };
                visit(path, rows, seen);
                continue;
            }
            let Some((kind, rest)) = line.split_once('=') else {
                continue;
            };
            if !matches!(kind.trim(), "bind" | "mousebind" | "axisbind") {
                continue;
            }
            let parts: Vec<&str> = rest.splitn(4, ',').collect();
            if parts.len() < 3 {
                continue;
            }
            let (mods, key, action) = (parts[0].trim(), parts[1].trim(), parts[2].trim());
            let args = parts.get(3).map(|s| s.trim()).unwrap_or("");
            let combo = if mods.eq_ignore_ascii_case("none") {
                key.to_owned()
            } else {
                format!("{} + {key}", mods.to_uppercase())
            };
            rows.push((combo, describe_bind(action, args)));
        }
    }
    visit(root.join("config.conf"), &mut rows, &mut seen);
    rows
}

fn describe_bind(action: &str, args: &str) -> String {
    let friendly = match action {
        "killclient" => "Close window",
        "quit" => "Sign out of Mango",
        "focusdir" => "Focus window",
        "togglefloating" => "Toggle floating window",
        "togglefullscreen" => "Toggle fullscreen",
        "toggleoverview" => "Overview",
        "reload_config" => "Reload desktop configuration",
        "view" => "Switch to tag",
        "tag" => "Move window to tag",
        "exchange_client" => "Swap window",
        "focusmon" => "Focus monitor",
        "moveresize" => {
            return if args.contains("curmove") {
                "Move window".into()
            } else {
                "Resize window".into()
            }
        }
        _ => "",
    };
    if !friendly.is_empty() {
        let first = args.split(',').next().unwrap_or("").trim();
        return if first.is_empty() {
            friendly.into()
        } else {
            format!("{friendly} · {first}")
        };
    }
    if action.starts_with("spawn") {
        for (token, label) in [
            ("victoria-action.sh settings", "Victoria Settings"),
            ("victoria-action.sh control", "Control center"),
            ("victoria-action.sh lock", "Lock screen"),
            ("victoria-action.sh shortcuts", "Shortcut guide"),
            ("victoria-action.sh focus", "Toggle focus mode"),
            ("victoria-action.sh performance", "Performance mode"),
            ("victoria-action.sh logout-confirm", "Sign out (asks first)"),
            ("victoria-action.sh terminal", "Terminal"),
            ("victoria-action.sh browser", "Browser"),
            ("victoria-action.sh launcher", "App launcher"),
            ("victoria-action.sh clipboard", "Clipboard history"),
            ("victoria-action.sh wallpaper", "Wallpaper picker"),
            ("victoria-action.sh mixer", "Audio mixer"),
            ("wallpaper-picker", "Wallpaper picker"),
            ("spotify-launch", "Spotify"),
            ("print.sh", "Capture screen region"),
            ("screenshot.sh", "Screenshot"),
            ("record.sh", "Screen recording"),
            ("volume.sh", "Volume"),
            ("brightness.sh", "Brightness"),
            ("nemo", "File manager"),
        ] {
            if args.contains(token) {
                return label.into();
            }
        }
        // Any other program: its name, not its flags.
        let program = args
            .split_whitespace()
            .find(|w| {
                !w.contains('=')
                    && *w != "env"
                    && *w != "exec"
                    && *w != "sh"
                    && *w != "bash"
                    && *w != "-c"
            })
            .unwrap_or(args);
        let name = program
            .rsplit('/')
            .next()
            .unwrap_or(program)
            .trim_matches(|c| c == '"' || c == '\'');
        return format!("Run {}", name.chars().take(40).collect::<String>());
    }
    action.replace('_', " ")
}

fn health(root: &std::path::Path) -> Vec<(bool, String, String)> {
    let which = |b: &str| {
        std::env::var_os("PATH").is_some_and(|p| {
            std::env::split_paths(&p)
                .any(|d| std::fs::metadata(d.join(b)).is_ok_and(|m| m.is_file()))
        })
    };
    let mut rows = Vec::new();
    for name in [
        "mango",
        "mmsg",
        "awww",
        "wallust",
        "cava",
        "hyprlock",
        "swayidle",
        "wlsunset",
        "grim",
        "slurp",
        "wf-recorder",
        "cliphist",
        "wl-copy",
    ] {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let ok = which(name)
            || (name == "wallust"
                && [
                    home.join(".local/bin/wallust"),
                    home.join(".cargo/bin/wallust"),
                ]
                .iter()
                .any(|p| p.is_file()));
        rows.push((
            ok,
            name.to_owned(),
            format!("Install {name} with your package manager"),
        ));
    }
    for name in [
        "config.conf",
        "local/custom.conf",
        "local/current/colors.conf",
    ] {
        rows.push((
            root.join(name).is_file(),
            name.to_owned(),
            "Run the installer in config-only mode".to_owned(),
        ));
    }
    if which("mango") && root.join("config.conf").is_file() {
        match victoria_common::atomic::mango_errors(&root.join("config.conf")) {
            Ok(c) => {
                let ok = c.code == 0 && c.errors.is_empty();
                let hint = c
                    .errors
                    .first()
                    .map(|e| format!("{} {}", e.0, e.1))
                    .unwrap_or_else(|| "Review local/custom.conf and local/monitor.conf".into());
                rows.push((ok, "Mango configuration".into(), hint));
            }
            Err(e) => rows.push((false, "Mango configuration".into(), e.to_string())),
        }
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        });
    rows.push((
        cache.join("wallust/victoria-generation").exists(),
        "Wallpaper palette".into(),
        "Use Refresh colours below".into(),
    ));
    rows
}

// ---------------------------------------------------------------------------
// Entry
// ---------------------------------------------------------------------------

fn run() -> Result<()> {
    let o = Options::parse()?;
    if o.migrate {
        let mut out = std::io::stdout();
        apply::migrate_files(&mut out)?;
        return Ok(());
    }
    let kind = if o.wallpaper { "wallpaper" } else { "settings" };
    let role = format!("panels/{kind}/{}", o.seat);
    let sock = paths::socket_path();
    let (events, config) = match Client::connect(&sock, &role, DEFAULT_DEADLINE) {
        Err(ClientError::Remote(e)) if e.code == ErrorCode::Busy => return Ok(()),
        Err(ClientError::NoDaemon(_)) => (None, editor::snapshot_from_disk()),
        Err(e) => return Err(e.into()),
        Ok(mut c) => {
            if c.hello["closing"] == true {
                return Ok(());
            }
            let topics = if o.wallpaper {
                json!([])
            } else {
                json!(["config"])
            };
            let snap = c.call("subscribe", json!({"topics": topics}))?;
            let config = if o.wallpaper {
                editor::snapshot_from_disk()
            } else {
                snap["snapshot"]["config"].clone()
            };
            (Some(c), config)
        }
    };
    let (tx, rx) = channel::channel();
    let app = App::new(&o, &config, events.is_some(), tx.clone());
    if let Some(mut events) = events {
        events.set_timeout(None)?;
        thread::spawn(move || {
            while let Ok(ev) = events.next_event() {
                let msg = if ev.event == "resync" {
                    match events.call("subscribe", json!({"topics": ["config"]})) {
                        Ok(mut v) => Update::Config(v["snapshot"]["config"].take()),
                        Err(_) => break,
                    }
                } else if ev.event == "config" {
                    Update::Config(ev.data)
                } else {
                    continue;
                };
                if tx.send(msg).is_err() {
                    return;
                }
            }
            let _ = tx.send(Update::Close);
        });
    }
    ui::run(o, app, rx)
}

fn main() {
    ui::stamp(
        &std::env::var_os("VICTORIA_PANEL_TRACE").map(PathBuf::from),
        "started",
    );
    if let Err(e) = run() {
        eprintln!("victoria-settings: {e}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_are_described() {
        assert_eq!(describe_bind("killclient", ""), "Close window");
        assert_eq!(describe_bind("view", "3,0"), "Switch to tag · 3");
        assert_eq!(
            describe_bind(
                "spawn",
                "~/.config/mango/scripts/victoria-action.sh wallpaper"
            ),
            "Wallpaper picker"
        );
        assert_eq!(describe_bind("moveresize", "curmove"), "Move window");
        assert_eq!(
            describe_bind(
                "spawn",
                "discord --enable-features=UseOzonePlatform,WebRTCPipeWireCapturer"
            ),
            "Run discord"
        );
        assert_eq!(
            describe_bind("spawn_shell", "env GDK_BACKEND=wayland /usr/bin/obs"),
            "Run obs"
        );
    }

    #[test]
    fn shortcuts_follow_sources() {
        let d = std::env::temp_dir().join(format!("victoria-binds-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("config.conf"),
            "source=bind.conf\nsource=bind.conf\n",
        )
        .unwrap();
        std::fs::write(
            d.join("bind.conf"),
            "bind=SUPER,Return,spawn,victoria-action.sh terminal\nbind=NONE,F1,killclient,\n",
        )
        .unwrap();
        let rows = shortcuts(&d);
        assert_eq!(
            rows,
            vec![
                ("SUPER + Return".to_string(), "Terminal".to_string()),
                ("F1".to_string(), "Close window".to_string())
            ]
        );
        std::fs::remove_dir_all(d).unwrap();
    }
}

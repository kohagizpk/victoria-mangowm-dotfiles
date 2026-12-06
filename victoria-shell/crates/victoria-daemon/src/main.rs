//! victoria-daemon: the Rust bar backend of Victoria.
//!
//! One process per Wayland display: the bars, notification popups and OSD
//! (Wayland), the collectors (on demand), the PiP/OAuth watcher, the
//! notifications server, MPRIS, tray, audio and the NDJSON control socket.
//! Everything runs on one calloop loop except the D-Bus runtime and the
//! libpulse mainloop, which have their own threads and talk through channels.

mod audio;
mod bar;
mod collectors;
mod config;
mod dbus;
mod mango;
mod media;
mod nm;
mod notify;
mod osd;
mod popup;
mod server;
mod session;
mod tray;

use std::collections::HashMap;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use smithay_client_toolkit::reexports::calloop::{
    self,
    generic::Generic,
    timer::{TimeoutAction, Timer},
    EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::{globals::registry_queue_init, Connection};
use victoria_common::atomic::FileLock;
use victoria_common::config::{Quick, Settings};
use victoria_common::ipc::{ErrorBody, ErrorCode, Topic};
use victoria_common::paths;
use victoria_ui::text::TextRenderer;

pub use dbus::{DbusCmd, DbusEvent, EventSender};

use audio::{AudioEvent, AudioHandle};
use bar::{BarSurface, Palette, Popups, Wl};
use collectors::Collectors;
use config::ConfigState;
use mango::{MangoCache, Payload, Streams};
use media::Player;
use notify::{NotifyCmd, SharedStore, Store};
use osd::Osd;
use popup::PopupWatcher;
use server::{Responder, Server};
use session::Session;
use tray::TrayItem;

/// Children the daemon starts; reaped centrally on SIGCHLD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildKind {
    Mmsg,
    Weather,
    Cava,
    Lock,
    Panel,
    Recorder,
    NightLight,
    Screenshot,
    Spawned,
}

pub fn terminate(pid: u32) {
    if pid > 1 {
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
}

/// Run a fixed argv (never a shell), detached from our stdio.
pub fn spawn_argv(app: &mut App, argv: &[String]) -> std::io::Result<u32> {
    let (prog, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::other("empty command"))?;
    let child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let pid = child.id();
    app.children.insert(pid, ChildKind::Spawned);
    Ok(pid)
}

pub struct App {
    pub handle: LoopHandle<'static, App>,
    pub started: Instant,
    pub exit: bool,
    // Wayland
    pub wl: Option<Wl>,
    pub bars: Vec<BarSurface>,
    pub popups: Popups,
    pub osd: Osd,
    pub text: Option<TextRenderer>,
    pub palette: Palette,
    redraw_queued: bool,
    // Configuration
    pub settings: Settings,
    pub quick: Quick,
    pub config: ConfigState,
    config_timer: Option<RegistrationToken>,
    // State
    pub collectors: Collectors,
    pub streams: Streams,
    pub mango: MangoCache,
    pub popup: PopupWatcher,
    pub children: HashMap<u32, ChildKind>,
    pub server: Server,
    pub recording: Option<u32>,
    night_pid: Option<u32>,
    night_args: Vec<String>,
    pub audio: AudioHandle,
    pub dbus: dbus::DbusHandle,
    pub notify: SharedStore,
    notify_owned: Option<bool>,
    dbus_error: Option<String>,
    pub media: Vec<Player>,
    pub tray: Vec<TrayItem>,
    pub session: Session,
    socket_up: bool,
    ready: bool,
}

impl App {
    pub fn bar_changed(&mut self) {
        if self.redraw_queued || self.wl.is_none() {
            return;
        }
        self.redraw_queued = true;
        self.handle.insert_idle(|app| {
            app.redraw_queued = false;
            bar::draw_bars(app);
        });
    }

    /// Settings or quick settings changed (load, apply, external edit).
    fn night_light(&mut self) {
        let mut argv = vec![];
        if self.quick.night_light && self.wl.is_some() {
            let temp = self.quick.night_temp;
            let scheduled = self.quick.night_mode == "schedule";
            argv = vec![
                "wlsunset".into(),
                "-t".into(),
                temp.to_string(),
                "-T".into(),
                if scheduled {
                    6500.max(temp + 1)
                } else {
                    temp + 1
                }
                .to_string(),
            ];
            if scheduled {
                argv.extend([
                    "-S".into(),
                    self.quick.night_end.clone(),
                    "-s".into(),
                    self.quick.night_start.clone(),
                    "-d".into(),
                    "1".into(),
                ]);
            } else {
                argv.extend(["-S".into(), "00:00".into(), "-s".into(), "00:01".into()]);
            }
        }
        if self.night_args != argv {
            self.night_args = argv;
            if let Some(pid) = self.night_pid {
                terminate(pid);
            } else {
                self.start_night();
            }
        }
    }
    fn start_night(&mut self) {
        if self.night_args.is_empty() {
            return;
        }
        match spawn_argv(self, &self.night_args.clone()) {
            Ok(pid) => {
                self.night_pid = Some(pid);
                self.children.insert(pid, ChildKind::NightLight);
            }
            Err(e) => self.warn("Night light unavailable", &e.to_string()),
        }
    }
    pub fn settings_changed(&mut self) {
        bar::update_inhibitors(self);
        self.night_light();
        let old_palette = self.palette.clone();
        self.palette = Palette::load(&self.settings.color_mode, &self.settings.accent);
        if let Ok(mut store) = self.notify.lock() {
            store.dnd = self.quick.dnd;
            store.default_timeout_s = self.settings.notification_timeout;
            store.images_enabled = self.settings.notification_images;
        }
        let top = self.settings.bar_position != "bottom";
        let margin = self.settings.bar_margin;
        if self.bars.iter().any(|b| b.top != top || b.margin != margin) {
            bar::rebuild_bars(self);
        }
        collectors::refresh_demand(self);
        collectors::weather_settings_changed(self);
        if self.collectors.refs.active(collectors::Resource::Clock) {
            collectors::schedule_clock(self);
        }
        if old_palette != self.palette {
            for b in &mut self.bars {
                if let Some(c) = b.surface.canvas.as_mut() {
                    c.damage_all();
                }
            }
        }
        bar::update_popups(self);
        self.bar_changed();
    }

    pub fn publish_audio(&mut self) {
        let snap = self.audio.state.to_json();
        self.publish(Topic::Audio, snap);
        self.bar_changed();
    }

    pub fn publish_session(&mut self) {
        let snap = self.session.status();
        self.publish(Topic::Session, snap);
    }

    /// Internal audio change (bar click/scroll): nobody waits for the reply.
    pub fn audio_internal(
        &mut self,
        f: impl FnOnce(&mut AudioHandle, Responder) -> Result<(), (Responder, ErrorBody)>,
    ) {
        if self.audio.running() {
            let _ = f(&mut self.audio, Responder { client: 0, id: 0 });
        }
    }

    /// A warning the user must see (lock failure): a critical notification
    /// from the daemon itself, shown even with DND.
    pub fn warn(&mut self, summary: &str, body: &str) {
        eprintln!("victoria-daemon: {summary}: {body}");
        let req = notify::NotifyRequest {
            app_name: "Victoria".into(),
            summary: summary.into(),
            body: body.into(),
            urgency: 2,
            expire_timeout: -1,
            ..notify::NotifyRequest::default()
        };
        if let Ok(mut store) = self.notify.lock() {
            store.notify(req, Instant::now());
        }
        self.notifications_changed();
    }

    pub fn notifications_changed(&mut self) {
        let snap = self
            .notify
            .lock()
            .map(|s| s.snapshot())
            .unwrap_or(Value::Null);
        self.publish(Topic::Notifications, snap);
        bar::update_popups(self);
        self.bar_changed();
    }

    pub fn expire_notifications(&mut self) {
        let ids = self
            .notify
            .lock()
            .map(|mut s| s.expire(Instant::now()))
            .unwrap_or_default();
        for id in ids {
            self.dbus.send(DbusCmd::Notify(NotifyCmd::Closed {
                id,
                reason: notify::REASON_EXPIRED,
            }));
        }
        self.notifications_changed();
    }

    pub fn notification_action(&mut self, id: u32, key: &str) -> Result<Value, ErrorBody> {
        let (known, resident) = match self.notify.lock() {
            Ok(s) => match s.get(id) {
                Some(e) => (
                    (key == "default" && e.has_default_action())
                        || e.actions.iter().any(|(k, _)| k == key),
                    e.resident,
                ),
                None => return Err(ErrorBody::new(ErrorCode::Invalid, "no such notification")),
            },
            Err(_) => return Err(ErrorBody::new(ErrorCode::Unavailable, "store unavailable")),
        };
        if !known {
            return Err(ErrorBody::new(
                ErrorCode::Invalid,
                format!("notification {id} has no action {key:?}"),
            ));
        }
        self.dbus.send(DbusCmd::Notify(NotifyCmd::Action {
            id,
            key: key.into(),
        }));
        if !resident {
            if let Ok(mut s) = self.notify.lock() {
                s.close(id);
            }
            self.dbus.send(DbusCmd::Notify(NotifyCmd::Closed {
                id,
                reason: notify::REASON_DISMISSED,
            }));
        }
        self.notifications_changed();
        Ok(json!({"id": id, "action": key}))
    }

    pub fn notification_close(&mut self, id: u32) -> Result<Value, ErrorBody> {
        let removed = self.notify.lock().map(|mut s| s.close(id)).unwrap_or(false);
        if !removed {
            return Err(ErrorBody::new(ErrorCode::Invalid, "no such notification"));
        }
        self.dbus.send(DbusCmd::Notify(NotifyCmd::Closed {
            id,
            reason: notify::REASON_DISMISSED,
        }));
        self.notifications_changed();
        Ok(json!({"id": id}))
    }

    /// One snapshot line from a mango stream.
    pub fn on_mango(&mut self, payload: Payload) {
        // Monotonic: a wall-clock jump never ages or rejuvenates a popup.
        let now = self.started.elapsed().as_secs_f64();
        let dispatches = match payload {
            Payload::Monitors(mut list) => {
                // all-tags is the live source for tags; keep it authoritative.
                for m in &mut list {
                    if let Some(t) = self.mango.tags.get(&m.name) {
                        m.tags.clone_from(t);
                    }
                }
                let d = self.popup.update_monitors(&list);
                self.mango.monitors_seen = true;
                if self.mango.monitors != list {
                    self.mango.monitors = list;
                    let v = serde_json::to_value(&self.mango.monitors).unwrap_or(Value::Null);
                    self.publish(Topic::Monitors, v);
                    self.bar_changed();
                }
                d
            }
            Payload::Tags(list) => {
                if self.mango.apply_tags(list) {
                    let v = serde_json::to_value(&self.mango.monitors).unwrap_or(Value::Null);
                    self.publish(Topic::Monitors, v);
                    self.bar_changed();
                }
                Vec::new()
            }
            Payload::Clients(list) => {
                let d = self.popup.process_snapshot(&list, now);
                self.mango.clients_seen = true;
                if self.mango.clients != list {
                    self.mango.clients = list;
                    let v = serde_json::to_value(&self.mango.clients).unwrap_or(Value::Null);
                    self.publish(Topic::Clients, v);
                }
                d
            }
        };
        for d in dispatches {
            let argv = d.argv().to_vec();
            let _ = spawn_argv(self, &argv);
        }
    }

    pub fn mango_stream_ended(&mut self, pid: u32) {
        mango::ended(self, pid);
    }

    pub fn check_ready(&mut self) {
        let bars_ok = self.wl.is_none() || self.bars.iter().all(|b| b.ready());
        let ready = self.socket_up && self.notify_owned == Some(true) && bars_ok;
        if ready && !self.ready {
            self.ready = true;
            eprintln!(
                "victoria-daemon: ready ({} output(s){}) in {} ms",
                self.bars.len(),
                if self.bars.is_empty() {
                    ", headless"
                } else {
                    ""
                },
                self.started.elapsed().as_millis()
            );
            self.publish_session();
        }
    }

    pub fn status(&self) -> Value {
        let (count, dnd) = self
            .notify
            .lock()
            .map(|s| (s.len(), s.dnd))
            .unwrap_or((0, false));
        json!({
            "ready": self.ready,
            "backend": "rust",
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "display": paths::wayland_display(),
            "epoch": self.server.epoch,
            "revision": self.config.revision,
            "uptime_ms": self.started.elapsed().as_millis() as u64,
            "headless": self.wl.is_none() || self.bars.is_empty(),
            "outputs": self.bars.iter().map(|b| json!({
                "name": b.name,
                "ready": b.ready(),
                "scale120": b.surface.scale.scale120,
                "fractional": b.surface.scale.is_fractional(),
                "size": [b.surface.width, b.surface.height],
                "commits": b.surface.commits,
            })).collect::<Vec<_>>(),
            "notifications": {"owned": self.notify_owned, "count": count, "dnd": dnd},
            "dbus": {"running": self.dbus.running(), "error": self.dbus_error},
            "collectors": self.collectors.status(),
            "mango": {"streams": self.streams.running(), "pids": self.streams.pids(), "restarts": self.streams.restarts},
            "popup_watcher": {"tracked": self.popup.tracked()},
            "audio": {"running": self.audio.running(), "threads": self.audio.threads(), "connects": self.audio.connects, "ready": self.audio.state.ready},
            "mpris": {"enabled": self.settings.enable_mpris, "players": self.media.len()},
            "tray": {"items": self.tray.len()},
            "session": self.session.status(),
            "children": self.children.len(),
            "server": self.server.status(),
            "text": self.text.as_ref().map(|t| json!({
                "family": t.family(),
                "faces": t.face_count(),
                "glyph_cache_bytes": t.glyph_cache_bytes(),
            })),
            "osd": {"visible": self.osd.surface.is_some(), "shows": self.osd.shows},
            "popups": {"visible": self.popups.surface.is_some()},
            "config_error": self.config.last_error,
        })
    }

    pub fn topic_snapshot(&self, topic: Topic) -> Value {
        match topic {
            Topic::Bar => json!({
                "outputs": self.bars.iter().map(|b| b.name.clone()).collect::<Vec<_>>(),
                "layout": self.settings.bar_layout,
            }),
            Topic::Monitors => serde_json::to_value(&self.mango.monitors).unwrap_or(Value::Null),
            Topic::Clients => serde_json::to_value(&self.mango.clients).unwrap_or(Value::Null),
            Topic::Audio => self.audio.state.to_json(),
            Topic::Notifications => self
                .notify
                .lock()
                .map(|s| s.snapshot())
                .unwrap_or(Value::Null),
            Topic::Tray => Value::Array(self.tray.iter().map(TrayItem::to_json).collect()),
            Topic::Media => media::snapshot(&self.media),
            Topic::Quick => self.quick.to_value(),
            Topic::Config => config::snapshot(self),
            Topic::Capture => json!({"recording": self.recording.is_some()}),
            Topic::Weather => {
                let reading = self
                    .collectors
                    .data
                    .weather
                    .as_ref()
                    .filter(|w| w.city == self.quick.weather_city);
                json!({"city":self.quick.weather_city,"text":reading.map(|w| &w.text),"error":self.collectors.data.weather_error, "at":reading.and_then(|w|w.at.duration_since(std::time::UNIX_EPOCH).ok()).map(|d|d.as_secs())})
            }
            Topic::Session => self.session.status(),
        }
    }
}

fn on_dbus(app: &mut App, ev: DbusEvent) {
    match ev {
        DbusEvent::NotifyOwned(owned) => {
            app.notify_owned = Some(owned);
            if !owned {
                eprintln!(
                    "victoria-daemon: org.freedesktop.Notifications is owned by another server"
                );
            }
            app.check_ready();
        }
        DbusEvent::Failed(e) => {
            eprintln!("victoria-daemon: D-Bus unavailable: {e}");
            app.dbus_error = Some(e);
            app.notify_owned = Some(false);
        }
        DbusEvent::NotificationsChanged => app.notifications_changed(),
        DbusEvent::Media(players) => {
            if players != app.media {
                app.media = players;
                let snap = media::snapshot(&app.media);
                app.publish(Topic::Media, snap);
                app.bar_changed();
            }
        }
        DbusEvent::Tray(items) => {
            app.tray = items;
            let snap = Value::Array(app.tray.iter().map(TrayItem::to_json).collect());
            app.publish(Topic::Tray, snap);
            app.bar_changed();
        }
        DbusEvent::Session(session::SessionEvent::LockRequested) => {
            let _ = session::lock(app);
        }
        DbusEvent::NetName(iface, found) => {
            let d = &mut app.collectors.data;
            if d.net.primary().map(|(n, _)| n) == Some(iface) && d.net_name != found {
                d.net_name = found;
                app.bar_changed();
            }
        }
        DbusEvent::Reply(r, result) => app.reply_to(r, result),
    }
}

// ---------------------------------------------------------------------------
// Signals (self-pipe) and children
// ---------------------------------------------------------------------------

static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIGNAL_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = sig as u8;
        unsafe {
            libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
        }
    }
}

fn install_signals(handle: &LoopHandle<'static, App>) -> std::io::Result<()> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    SIGNAL_FD.store(fds[1], Ordering::Relaxed);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART
                | if sig == libc::SIGCHLD {
                    libc::SA_NOCLDSTOP
                } else {
                    0
                };
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    handle
        .insert_source(
            Generic::new(read, Interest::READ, Mode::Level),
            |_, fd, app: &mut App| {
                let mut buf = [0u8; 64];
                while let Ok(n) = rustix::io::read(fd.as_fd(), &mut buf) {
                    if n == 0 {
                        break;
                    }
                    for &sig in &buf[..n] {
                        match sig as i32 {
                            libc::SIGTERM | libc::SIGINT => app.exit = true,
                            libc::SIGHUP => {
                                let _ = config::reload(app);
                            }
                            libc::SIGCHLD => reap(app),
                            _ => {}
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(())
}

fn reap(app: &mut App) {
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            break;
        }
        let pid = pid as u32;
        let success = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
        match app.children.remove(&pid) {
            Some(ChildKind::Mmsg) => mango::ended(app, pid),
            Some(kind @ (ChildKind::Cava | ChildKind::Weather)) => {
                collectors::child_exited(app, pid, kind)
            }
            Some(ChildKind::Lock) => session::lock_exited(app, pid, success),
            Some(ChildKind::Panel) => app.server.panel_exited(pid),
            Some(ChildKind::NightLight) => {
                app.night_pid = None;
                if libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGTERM {
                    app.start_night();
                } else if !success {
                    app.warn("Night light unavailable", "wlsunset exited");
                }
            }
            Some(ChildKind::Recorder) => {
                app.recording = None;
                app.publish(Topic::Capture, app.topic_snapshot(Topic::Capture));
                app.bar_changed();
                if !success {
                    app.warn("Recording stopped", "wf-recorder exited with an error");
                }
            }
            Some(ChildKind::Screenshot) if !success => app.warn(
                "Screenshot failed",
                "The capture helper exited with an error",
            ),
            Some(ChildKind::Screenshot | ChildKind::Spawned) | None => {}
        }
    }
}

// ---------------------------------------------------------------------------
// inotify on settings, quick settings and the generation link
// ---------------------------------------------------------------------------

fn watch_config(handle: &LoopHandle<'static, App>) -> std::io::Result<()> {
    use rustix::fs::inotify;
    let fd = inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK)?;
    let flags = inotify::WatchFlags::CLOSE_WRITE
        | inotify::WatchFlags::MOVED_TO
        | inotify::WatchFlags::CREATE;
    let mut dirs = vec![paths::local_dir()];
    if let Some(q) = paths::quick_path().parent() {
        dirs.push(q.to_owned());
    }
    dirs.dedup();
    for d in &dirs {
        let _ = std::fs::create_dir_all(d);
        let _ = inotify::add_watch(&fd, d, flags);
    }
    let quick_name = paths::quick_path()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    handle
        .insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            move |_, fd, app: &mut App| {
                let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
                let mut reader = inotify::Reader::new(fd.as_fd(), &mut buf);
                let mut relevant = false;
                while let Ok(ev) = reader.next() {
                    let name = ev
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if name == "settings.json" || name == "current.revision" || name == quick_name {
                        relevant = true;
                    }
                }
                if relevant && app.config_timer.is_none() {
                    // Debounce: editors write in several steps.
                    app.config_timer = app
                        .handle
                        .insert_source(
                            Timer::from_duration(Duration::from_millis(150)),
                            |_, _, app: &mut App| {
                                app.config_timer = None;
                                config::on_disk_change(app);
                                app.settings_changed();
                                TimeoutAction::Drop
                            },
                        )
                        .ok();
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() {
    if let Some(arg) = std::env::args().nth(1) {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("victoria-daemon {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                println!("usage: victoria-daemon [--version]\n\nRuns the Victoria bar daemon for $WAYLAND_DISPLAY.\nControl it with victoria-ctl.");
                return;
            }
            other => {
                eprintln!("victoria-daemon: unknown argument {other:?}");
                std::process::exit(2);
            }
        }
    }
    std::process::exit(match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("victoria-daemon: {e}");
            1
        }
    });
}

fn run() -> Result<(), String> {
    let started = Instant::now();
    let socket = paths::socket_path();
    let rt_dir = socket
        .parent()
        .map(|p| p.to_owned())
        .unwrap_or_else(paths::runtime_dir);
    std::fs::create_dir_all(&rt_dir).map_err(|e| format!("{}: {e}", rt_dir.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&rt_dir, std::fs::Permissions::from_mode(0o700));
    }
    // One daemon per display; the stale socket is only removed under this lock.
    let _instance = FileLock::try_exclusive(&rt_dir.join("daemon.lock"))
        .map_err(|e| format!("lock: {e}"))?
        .ok_or_else(|| "another victoria-daemon runs for this display".to_string())?;

    let mut event_loop: EventLoop<'static, App> =
        EventLoop::try_new().map_err(|e| e.to_string())?;
    let handle = event_loop.handle();

    let (dbus_tx, dbus_rx) = calloop::channel::channel::<DbusEvent>();
    let (audio_tx, audio_rx) = calloop::channel::channel::<AudioEvent>();
    handle
        .insert_source(dbus_rx, |ev, _, app: &mut App| {
            if let calloop::channel::Event::Msg(ev) = ev {
                on_dbus(app, ev);
            }
        })
        .map_err(|e| e.to_string())?;
    handle
        .insert_source(audio_rx, |ev, _, app: &mut App| {
            if let calloop::channel::Event::Msg(ev) = ev {
                audio::on_event(app, ev);
            }
        })
        .map_err(|e| e.to_string())?;

    let store: SharedStore = Arc::new(Mutex::new(Store::default()));
    let mut app = App {
        handle: handle.clone(),
        started,
        exit: false,
        wl: None,
        bars: Vec::new(),
        popups: Popups::default(),
        osd: Osd::default(),
        text: None,
        palette: Palette::default(),
        redraw_queued: false,
        settings: Settings::from_value(&json!({}))
            .map(|l| l.value)
            .map_err(|_| "default settings".to_string())?,
        quick: Quick::from_value(&json!({}))
            .map(|l| l.value)
            .map_err(|_| "default quick settings".to_string())?,
        config: ConfigState::default(),
        config_timer: None,
        collectors: Collectors::default(),
        streams: Streams::default(),
        mango: MangoCache::default(),
        popup: PopupWatcher::new(),
        children: HashMap::new(),
        server: Server::default(),
        recording: None,
        night_pid: None,
        night_args: vec![],
        audio: AudioHandle::new(audio_tx),
        // Output enumeration can enable the tray and MPRIS immediately.
        dbus: dbus::DbusHandle::spawn(store.clone(), dbus_tx),
        notify: store,
        notify_owned: None,
        dbus_error: None,
        media: Vec::new(),
        tray: Vec::new(),
        session: Session::default(),
        socket_up: false,
        ready: false,
    };
    config::load(&mut app);
    install_signals(&handle).map_err(|e| format!("signals: {e}"))?;

    // Wayland (absent: headless, the socket and services still run).
    match Connection::connect_to_env() {
        Ok(conn) => {
            let (globals, mut queue) =
                registry_queue_init::<App>(&conn).map_err(|e| format!("wayland registry: {e}"))?;
            let qh = queue.handle();
            app.wl = Some(Wl::new(conn.clone(), &globals, qh)?);
            app.text = Some(TextRenderer::new());
            // Enumerate the outputs (bind, then their info) before readiness
            // can be evaluated: "no bar yet" must not read as headless.
            for _ in 0..2 {
                queue
                    .roundtrip(&mut app)
                    .map_err(|e| format!("wayland roundtrip: {e}"))?;
            }
            WaylandSource::new(conn, queue)
                .insert(handle.clone())
                .map_err(|e| format!("wayland source: {e}"))?;
        }
        Err(e) => eprintln!("victoria-daemon: no Wayland display ({e}); running headless"),
    }

    server::start(&mut app, socket.clone()).map_err(|e| format!("{}: {e}", socket.display()))?;
    app.socket_up = true;
    app.dbus.send(DbusCmd::Session(session::SessionCmd::Watch));
    if let Err(e) = watch_config(&handle) {
        eprintln!("victoria-daemon: config watch unavailable: {e}");
    }
    app.settings_changed();

    while !app.exit {
        event_loop
            .dispatch(None, &mut app)
            .map_err(|e| format!("event loop: {e}"))?;
    }

    // Orderly shutdown: socket first (clients see EOF), then services.
    server::stop(&mut app);
    if let Some(pid) = app.recording {
        unsafe {
            libc::kill(pid as i32, libc::SIGINT);
        }
    }
    mango::stop(&mut app, &handle);
    audio::cancel_reconnect(&mut app);
    app.audio.stop();
    app.dbus.shutdown();
    let pids: Vec<u32> = app
        .children
        .iter()
        .filter(|(_, k)| {
            matches!(
                k,
                ChildKind::Cava | ChildKind::Weather | ChildKind::Mmsg | ChildKind::NightLight
            )
        })
        .map(|(p, _)| *p)
        .collect();
    for pid in pids {
        terminate(pid);
    }
    Ok(())
}

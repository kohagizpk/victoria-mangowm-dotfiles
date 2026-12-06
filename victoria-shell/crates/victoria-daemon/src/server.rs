//! NDJSON control socket.
//!
//! `$XDG_RUNTIME_DIR/victoria/<display>/daemon.sock`, directory 0700, socket
//! 0600, peers checked with SO_PEERCRED (same uid only). The first request
//! must be `hello`, whose `display` must match ours (one daemon per Wayland
//! display). Lines are limited to 64 KiB, at most 32 requests may wait per
//! client, each with a 2 s deadline, and events go through a bounded,
//! coalescing queue. A write source is registered only while output is
//! pending.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use smithay_client_toolkit::reexports::calloop::{
    generic::Generic,
    timer::{TimeoutAction, Timer},
    Interest, Mode, PostAction, RegistrationToken,
};
use victoria_common::ipc::{
    self, ErrorBody, ErrorCode, Event, EventQueue, LineBuffer, Op, Response, Topic,
    DEFAULT_DEADLINE, MAX_PENDING,
};

use crate::App;

/// Output a slow client may have queued before it is dropped.
const MAX_OUTBOX: usize = 1024 * 1024;
/// Events are moved from the queue to the socket only below this.
const OUTBOX_LOW: usize = 64 * 1024;

/// Where a deferred reply goes.
#[derive(Debug)]
pub struct Responder {
    pub client: u64,
    pub id: u64,
}

struct Conn {
    stream: UnixStream,
    read: Option<RegistrationToken>,
    write: Option<RegistrationToken>,
    lines: LineBuffer,
    outbox: Vec<u8>,
    hello: bool,
    role: String,
    pid: i32,
    subs: HashSet<Topic>,
    leases: HashSet<Topic>,
    pending: HashMap<u64, Instant>,
    queue: EventQueue,
    resync_sent: bool,
    /// After a fatal protocol error: output half-closed, input discarded
    /// until EOF (so the error is not lost to a reset), at most `MAX_OUTBOX`.
    draining: Option<usize>,
}

#[derive(Default)]
pub struct Server {
    path: PathBuf,
    listener: Option<RegistrationToken>,
    conns: BTreeMap<u64, Conn>,
    next: u64,
    launching: HashMap<String, (u32, bool)>,
    pub epoch: String,
    seq: u64,
    sweep: Option<RegistrationToken>,
    pub requests: u64,
    pub rejected: u64,
}

fn new_epoch() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{:x}-{:x}", now.as_secs(), std::process::id())
}

/// Create the runtime dir (0700) and bind the socket (0600). A socket left
/// by a dead daemon is replaced; a live one is an error.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another daemon answers on the socket",
            ));
        }
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

impl Server {
    pub fn panel_exited(&mut self, pid: u32) {
        self.launching.retain(|_, v| v.0 != pid);
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn clients(&self) -> usize {
        self.conns.len()
    }

    /// Lease counts per topic over all clients (panels keep collectors up).
    pub fn leases(&self) -> HashMap<Topic, usize> {
        let mut out = HashMap::new();
        for c in self.conns.values() {
            for t in &c.leases {
                *out.entry(*t).or_insert(0) += 1;
            }
        }
        out
    }

    pub fn subscribers(&self, topic: Topic) -> usize {
        self.conns
            .values()
            .filter(|c| c.subs.contains(&topic))
            .count()
    }

    pub fn status(&self) -> Value {
        json!({
            "clients": self.conns.len(),
            "requests": self.requests,
            "rejected": self.rejected,
            "pending": self.conns.values().map(|c| c.pending.len()).sum::<usize>(),
            "socket": self.path,
            "peers": self.conns.values().map(|c| json!({
                "pid": c.pid,
                "role": c.role,
                "subscriptions": c.subs.iter().map(|t| t.as_str()).collect::<Vec<_>>(),
                "leases": c.leases.iter().map(|t| t.as_str()).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        })
    }

    /// Queue an event for every subscriber of `topic`.
    pub fn publish(&mut self, topic: Topic, data: Value) -> Vec<u64> {
        let mut touched = Vec::new();
        if !self.conns.values().any(|c| c.subs.contains(&topic)) {
            return touched;
        }
        self.seq += 1;
        let event = Event {
            v: ipc::PROTOCOL_VERSION,
            event: topic.as_str().into(),
            seq: self.seq,
            epoch: self.epoch.clone(),
            data,
        };
        for (id, c) in self.conns.iter_mut() {
            if c.subs.contains(&topic) {
                c.queue.push(event.clone());
                touched.push(*id);
            }
        }
        touched
    }

    fn send_line(&mut self, client: u64, line: Vec<u8>) -> bool {
        let Some(c) = self.conns.get_mut(&client) else {
            return false;
        };
        c.outbox.extend_from_slice(&line);
        c.outbox.len() <= MAX_OUTBOX
    }
}

impl App {
    /// Answer a deferred request (no-op when the client is gone or the
    /// deadline already answered it).
    pub fn reply_to(&mut self, r: Responder, result: Result<Value, ErrorBody>) {
        let Some(c) = self.server.conns.get_mut(&r.client) else {
            return;
        };
        if c.pending.remove(&r.id).is_none() {
            return;
        }
        let response = match result {
            Ok(v) => Response::ok(r.id, v),
            Err(e) => Response::err(r.id, e),
        };
        self.respond(r.client, &response);
    }

    fn respond(&mut self, client: u64, response: &Response) {
        if !self.server.send_line(client, ipc::to_line(response)) {
            disconnect(self, client);
            return;
        }
        flush(self, client);
    }

    /// Publish an event and push it out.
    pub fn publish(&mut self, topic: Topic, data: Value) {
        for client in self.server.publish(topic, data) {
            flush(self, client);
        }
    }
}

pub fn start(app: &mut App, path: PathBuf) -> io::Result<()> {
    let listener = bind(&path)?;
    app.server.path = path;
    app.server.epoch = new_epoch();
    let fd: OwnedFd = listener.into();
    let token = app
        .handle
        .insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            |_, fd, app: &mut App| loop {
                match rustix::net::accept_with(
                    fd.as_fd(),
                    rustix::net::SocketFlags::CLOEXEC | rustix::net::SocketFlags::NONBLOCK,
                ) {
                    Ok(sock) => accept(app, sock),
                    Err(rustix::io::Errno::AGAIN) => return Ok(PostAction::Continue),
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return Ok(PostAction::Continue),
                }
            },
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
    app.server.listener = Some(token);
    Ok(())
}

/// Remove the socket (shutdown).
pub fn stop(app: &mut App) {
    let ids: Vec<u64> = app.server.conns.keys().copied().collect();
    for id in ids {
        disconnect(app, id);
    }
    if let Some(t) = app.server.listener.take() {
        app.handle.remove(t);
    }
    if !app.server.path.as_os_str().is_empty() {
        let _ = std::fs::remove_file(&app.server.path);
    }
}

fn accept(app: &mut App, sock: OwnedFd) {
    let me = rustix::process::geteuid();
    let cred = rustix::net::sockopt::socket_peercred(&sock);
    let pid = match cred {
        Ok(c) if c.uid == me => c.pid.as_raw_nonzero().get(),
        _ => {
            app.server.rejected += 1;
            return;
        }
    };
    let Ok(read_fd) = rustix::io::dup(&sock) else {
        return;
    };
    let stream = UnixStream::from(sock);
    app.server.next += 1;
    let id = app.server.next;
    let token = app.handle.insert_source(
        Generic::new(read_fd, Interest::READ, Mode::Level),
        move |_, fd, app: &mut App| {
            let mut chunk = [0u8; 16384];
            loop {
                match rustix::io::read(fd.as_fd(), &mut chunk) {
                    Ok(0) => {
                        disconnect_soon(app, id);
                        return Ok(PostAction::Remove);
                    }
                    Ok(n) => {
                        let lines = match app.server.conns.get_mut(&id) {
                            Some(c) => match c.draining.as_mut() {
                                Some(discarded) => {
                                    *discarded += n;
                                    if *discarded > MAX_OUTBOX {
                                        disconnect_soon(app, id);
                                        return Ok(PostAction::Remove);
                                    }
                                    continue;
                                }
                                None => c.lines.push(&chunk[..n]),
                            },
                            None => return Ok(PostAction::Remove),
                        };
                        match lines {
                            Ok(lines) => {
                                for line in lines {
                                    handle_line(app, id, &line);
                                    if !app.server.conns.contains_key(&id) {
                                        return Ok(PostAction::Remove);
                                    }
                                }
                            }
                            Err(_) => {
                                let err = Response::err(
                                    0,
                                    ErrorBody::new(ErrorCode::TooLarge, "line exceeds 64 KiB"),
                                );
                                app.server.send_line(id, ipc::to_line(&err));
                                flush(app, id);
                                if let Some(c) = app.server.conns.get_mut(&id) {
                                    let _ = c.stream.shutdown(std::net::Shutdown::Write);
                                    c.draining = Some(0);
                                    c.subs.clear();
                                }
                                return Ok(PostAction::Continue);
                            }
                        }
                    }
                    Err(rustix::io::Errno::AGAIN) => return Ok(PostAction::Continue),
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => {
                        disconnect_soon(app, id);
                        return Ok(PostAction::Remove);
                    }
                }
            }
        },
    );
    let Ok(token) = token else { return };
    app.server.conns.insert(
        id,
        Conn {
            stream,
            read: Some(token),
            write: None,
            lines: LineBuffer::default(),
            outbox: Vec::new(),
            hello: false,
            role: String::new(),
            pid,
            subs: HashSet::new(),
            leases: HashSet::new(),
            pending: HashMap::new(),
            queue: EventQueue::default(),
            resync_sent: false,
            draining: None,
        },
    );
}

/// The read source removes itself; drop the rest.
fn disconnect_soon(app: &mut App, id: u64) {
    if let Some(c) = app.server.conns.get_mut(&id) {
        c.read = None;
    }
    disconnect(app, id);
}

fn disconnect(app: &mut App, id: u64) {
    let Some(c) = app.server.conns.remove(&id) else {
        return;
    };
    if let Some(t) = c.read {
        app.handle.remove(t);
    }
    if let Some(t) = c.write {
        app.handle.remove(t);
    }
    if !c.leases.is_empty() {
        crate::collectors::refresh_demand(app);
    }
    if !app.server.conns.values().any(|c| !c.pending.is_empty()) {
        if let Some(t) = app.server.sweep.take() {
            app.handle.remove(t);
        }
    }
}

/// Move queued events into the outbox and write as much as the socket takes.
fn flush(app: &mut App, id: u64) {
    let Some(c) = app.server.conns.get_mut(&id) else {
        return;
    };
    if c.queue.needs_resync && !c.resync_sent {
        c.resync_sent = true;
        let ev = Event {
            v: ipc::PROTOCOL_VERSION,
            event: "resync".into(),
            seq: app.server.seq,
            epoch: app.server.epoch.clone(),
            data: json!({}),
        };
        c.outbox.extend_from_slice(&ipc::to_line(&ev));
    }
    while c.outbox.len() < OUTBOX_LOW {
        let Some(ev) = c.queue.pop() else { break };
        c.outbox.extend_from_slice(&ipc::to_line(&ev));
    }
    if c.queue.needs_resync && c.queue.is_empty() && c.resync_sent {
        c.queue.needs_resync = false;
        c.resync_sent = false;
    }
    let mut failed = false;
    while !c.outbox.is_empty() {
        match c.stream.write(&c.outbox) {
            Ok(0) => {
                failed = true;
                break;
            }
            Ok(n) => {
                c.outbox.drain(..n);
                if c.outbox.len() < OUTBOX_LOW {
                    while c.outbox.len() < OUTBOX_LOW {
                        let Some(ev) = c.queue.pop() else { break };
                        c.outbox.extend_from_slice(&ipc::to_line(&ev));
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                failed = true;
                break;
            }
        }
    }
    if failed || c.outbox.len() > MAX_OUTBOX {
        disconnect(app, id);
        return;
    }
    let waiting = !c.outbox.is_empty() || !c.queue.is_empty();
    if waiting && c.write.is_none() {
        let Ok(fd) = rustix::io::dup(&c.stream) else {
            return;
        };
        let token = app.handle.insert_source(
            Generic::new(fd, Interest::WRITE, Mode::Level),
            move |_, _, app: &mut App| {
                if let Some(c) = app.server.conns.get_mut(&id) {
                    c.write = None;
                }
                flush(app, id);
                // flush registers a new source if still needed.
                Ok(PostAction::Remove)
            },
        );
        if let (Ok(t), Some(c)) = (token, app.server.conns.get_mut(&id)) {
            c.write = Some(t);
        }
    }
}

fn arm_sweep(app: &mut App) {
    if app.server.sweep.is_some() {
        return;
    }
    let period = Duration::from_millis(250);
    app.server.sweep = app
        .handle
        .insert_source(Timer::from_duration(period), move |_, _, app: &mut App| {
            let now = Instant::now();
            let mut expired = Vec::new();
            for (cid, c) in &mut app.server.conns {
                c.pending.retain(|rid, deadline| {
                    if *deadline <= now {
                        expired.push((*cid, *rid));
                        false
                    } else {
                        true
                    }
                });
            }
            for (cid, rid) in expired {
                let r = Response::err(
                    rid,
                    ErrorBody::new(ErrorCode::Timeout, "no answer within 2 s"),
                );
                app.respond(cid, &r);
            }
            if app.server.conns.values().any(|c| !c.pending.is_empty()) {
                TimeoutAction::ToDuration(period)
            } else {
                app.server.sweep = None;
                TimeoutAction::Drop
            }
        })
        .ok();
}

fn handle_line(app: &mut App, client: u64, line: &[u8]) {
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    if trimmed.iter().all(u8::is_ascii_whitespace) {
        return;
    }
    app.server.requests += 1;
    let (request, op) = match ipc::parse_request(trimmed) {
        Ok(x) => x,
        Err((id, e)) => {
            app.respond(client, &Response::err(id.unwrap_or(0), e));
            return;
        }
    };
    let Some(c) = app.server.conns.get_mut(&client) else {
        return;
    };
    if !c.hello && !matches!(op, Op::Hello { .. }) {
        let e = ErrorBody::new(ErrorCode::Denied, "send hello first");
        app.respond(client, &Response::err(request.id, e));
        return;
    }
    if c.pending.contains_key(&request.id) {
        let e = ErrorBody::new(
            ErrorCode::Conflict,
            "a request with this id is still pending",
        );
        app.respond(client, &Response::err(request.id, e));
        return;
    }
    if c.pending.len() >= MAX_PENDING {
        let e = ErrorBody::new(ErrorCode::Busy, "too many pending requests");
        app.respond(client, &Response::err(request.id, e));
        return;
    }
    c.pending
        .insert(request.id, Instant::now() + DEFAULT_DEADLINE);
    let responder = Responder {
        client,
        id: request.id,
    };
    if let Some((r, result)) = dispatch(app, responder, op) {
        app.reply_to(r, result);
    } else {
        arm_sweep(app);
    }
}

type Answer = Option<(Responder, Result<Value, ErrorBody>)>;

/// Run one operation. `None`: the answer arrives later through
/// [`App::reply_to`] (or the 2 s deadline).
fn dispatch(app: &mut App, r: Responder, op: Op) -> Answer {
    let client = r.client;
    match op {
        Op::Hello { display, role } => {
            let ours = victoria_common::paths::wayland_display();
            if !display.is_empty() && display != ours {
                let e = ErrorBody::new(
                    ErrorCode::Denied,
                    format!("this daemon serves {ours:?}, not {display:?}"),
                )
                .with("display", json!(ours));
                return Some((r, Err(e)));
            }
            let mut closing = false;
            if role.starts_with("panels/") {
                let pid = app.server.conns[&client].pid as u32;
                if app.server.conns.values().any(|c| c.role == role)
                    || app.server.launching.get(&role).is_some_and(|v| v.0 != pid)
                {
                    return Some((
                        r,
                        Err(ErrorBody::new(ErrorCode::Busy, "panel already open")),
                    ));
                }
                closing = app.server.launching.get(&role).is_some_and(|v| v.1);
            }
            if let Some(c) = app.server.conns.get_mut(&client) {
                c.hello = true;
                c.role = role;
            }
            Some((
                r,
                Ok(json!({
                    "v": ipc::PROTOCOL_VERSION,
                    "daemon": "victoria-daemon",
                    "closing": closing,
                    "version": env!("CARGO_PKG_VERSION"),
                    "display": ours,
                    "epoch": app.server.epoch,
                    "pid": std::process::id(),
                })),
            ))
        }
        Op::Status => Some((r, Ok(app.status()))),
        Op::Get { topics } => {
            let mut out = serde_json::Map::new();
            for t in topics {
                out.insert(t.as_str().into(), app.topic_snapshot(t));
            }
            Some((r, Ok(Value::Object(out))))
        }
        Op::Subscribe { topics } => {
            let mut out = serde_json::Map::new();
            for t in &topics {
                out.insert(t.as_str().into(), app.topic_snapshot(*t));
            }
            if let Some(c) = app.server.conns.get_mut(&client) {
                c.subs.extend(topics.iter().copied());
            }
            Some((
                r,
                Ok(json!({"seq": app.server.seq, "epoch": app.server.epoch, "snapshot": out})),
            ))
        }
        Op::Unsubscribe { topics } => {
            if let Some(c) = app.server.conns.get_mut(&client) {
                for t in &topics {
                    c.subs.remove(t);
                }
            }
            Some((r, Ok(json!({}))))
        }
        Op::ServiceLease { topic, on } => {
            let changed = match app.server.conns.get_mut(&client) {
                Some(c) if on => c.leases.insert(topic),
                Some(c) => c.leases.remove(&topic),
                None => false,
            };
            if changed {
                crate::collectors::refresh_demand(app);
            }
            Some((r, Ok(json!({"topic": topic.as_str(), "on": on}))))
        }
        Op::ConfigValidate { settings, quick } => {
            Some((r, crate::config::validate(app, settings, quick)))
        }
        Op::ConfigApply {
            base_revision,
            settings,
            quick,
            generation,
        } => Some((
            r,
            crate::config::apply(app, base_revision, settings, quick, generation.as_deref()),
        )),
        Op::ConfigReload => Some((r, crate::config::reload(app))),
        Op::QuickSet { key, value } => Some((r, crate::config::quick_set(app, &key, value))),
        Op::PanelOpen {
            kind,
            output,
            anchor,
            seat,
            view,
        } => Some((
            r,
            open_panel(
                app,
                kind,
                output.as_deref(),
                anchor,
                seat.as_deref(),
                view.as_deref(),
            ),
        )),
        Op::PanelClose { kind, seat } => {
            let key = panel_key(kind, seat.as_deref());
            if let Some(v) = app.server.launching.get_mut(&key) {
                v.1 = true;
            }
            if let Some(c) = app.server.conns.values().find(|c| c.role == key) {
                let _ = c.stream.shutdown(std::net::Shutdown::Write);
            }
            Some((r, Ok(json!({}))))
        }
        Op::CaptureAction { kind } => Some((r, capture(app, kind))),
        Op::SessionAction { action } => crate::session::action(app, action, r),
        Op::SessionSwitch { backend } => Some((r, crate::session::switch(backend))),
        Op::AudioSet { target, id, value } => {
            if !app.audio.running() {
                return Some((r, Err(audio_off())));
            }
            app.audio
                .set_volume(target, id, value, r)
                .err()
                .map(|(r, e)| (r, Err(e)))
        }
        Op::AudioMute { target, id, on } => {
            if !app.audio.running() {
                return Some((r, Err(audio_off())));
            }
            app.audio
                .set_mute(target, id, on, r)
                .err()
                .map(|(r, e)| (r, Err(e)))
        }
        Op::AudioDefault { target, id } => {
            if !app.audio.running() {
                return Some((r, Err(audio_off())));
            }
            app.audio
                .set_default(target, id, r)
                .err()
                .map(|(r, e)| (r, Err(e)))
        }
        Op::MediaAction { player, action } => {
            if !app.settings.enable_mpris {
                return Some((
                    r,
                    Err(ErrorBody::new(
                        ErrorCode::Unavailable,
                        "MPRIS is disabled (enable_mpris)",
                    )),
                ));
            }
            app.dbus
                .send(crate::DbusCmd::Media(crate::media::MediaCmd::Action {
                    player,
                    action,
                    reply: Some(r),
                }));
            None
        }
        Op::TagAction {
            output,
            index,
            action,
        } => {
            let toggle = action == ipc::TagAction::Toggle;
            for argv in crate::mango::tag_commands(&output, index, toggle) {
                if let Err(e) = crate::spawn_argv(app, &argv) {
                    return Some((
                        r,
                        Err(ErrorBody::new(ErrorCode::Unavailable, e.to_string())),
                    ));
                }
            }
            Some((r, Ok(json!({}))))
        }
        Op::NotificationAction { id, key } => Some((r, app.notification_action(id, &key))),
        Op::NotificationClose { id } => Some((r, app.notification_close(id))),
        Op::TrayMenu {
            service,
            path,
            item,
            event,
        } => {
            app.dbus
                .send(crate::DbusCmd::Tray(crate::tray::TrayCmd::Menu {
                    service,
                    path,
                    item,
                    event,
                    reply: Some(r),
                }));
            None
        }
        Op::OsdShow {
            kind,
            value,
            output,
        } => Some((r, crate::osd::show(app, kind, value, output))),
    }
}

fn panel_key(kind: ipc::PanelKind, seat: Option<&str>) -> String {
    format!(
        "panels/{}/{}",
        kind.as_str(),
        seat.map(str::to_owned)
            .unwrap_or_else(|| std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into()))
    )
}

pub fn open_panel(
    app: &mut App,
    kind: ipc::PanelKind,
    output: Option<&str>,
    anchor: Option<(i32, i32)>,
    seat: Option<&str>,
    view: Option<&str>,
) -> Result<Value, ErrorBody> {
    if app.wl.is_none() {
        return Err(ErrorBody::new(
            ErrorCode::Unsupported,
            "Wayland display unavailable",
        ));
    }
    if kind == ipc::PanelKind::Media && !app.settings.enable_mpris {
        return Err(ErrorBody::new(ErrorCode::Unavailable, "MPRIS disabled"));
    }
    let role = panel_key(kind, seat);
    if let Some(pid) = app.server.launching.get(&role).map(|v| v.0).or_else(|| {
        app.server
            .conns
            .values()
            .find(|c| c.role == role)
            .map(|c| c.pid as u32)
    }) {
        return Ok(json!({"pid":pid,"existing":true}));
    }
    // Settings and the wallpaper picker are victoria-settings (package 3D);
    // without it installed they stay with the legacy tools (exit 3).
    let settings = matches!(kind, ipc::PanelKind::Settings | ipc::PanelKind::Wallpaper);
    let exe = std::env::current_exe()
        .map_err(|e| ErrorBody::new(ErrorCode::Unavailable, e.to_string()))?
        .with_file_name(if settings {
            "victoria-settings"
        } else {
            "victoria-panels"
        });
    if settings && !exe.is_file() {
        return Err(ErrorBody::new(
            ErrorCode::Unsupported,
            "victoria-settings is not installed",
        ));
    }
    let mut argv = vec![exe.to_string_lossy().into_owned()];
    match kind {
        ipc::PanelKind::Settings => {}
        ipc::PanelKind::Wallpaper => argv.push("--wallpaper".into()),
        _ => argv.push(kind.as_str().into()),
    }
    if let Some(out) = output.or_else(|| {
        app.mango
            .monitors
            .iter()
            .find(|m| m.active)
            .map(|m| m.name.as_str())
    }) {
        argv.extend(["--output".into(), out.into()]);
    }
    if let Some((x, y)) = anchor {
        argv.extend(["--anchor".into(), x.to_string(), y.to_string()]);
    }
    if let Some(seat) = seat {
        argv.extend(["--seat".into(), seat.into()]);
    }
    if let Some(view) = view {
        argv.extend(["--view".into(), view.into()]);
    }
    let pid = crate::spawn_argv(app, &argv).map_err(|e| {
        ErrorBody::new(
            if e.kind() == io::ErrorKind::NotFound {
                ErrorCode::Unsupported
            } else {
                ErrorCode::Unavailable
            },
            e.to_string(),
        )
    })?;
    app.children.insert(pid, crate::ChildKind::Panel);
    app.server.launching.insert(role, (pid, false));
    Ok(json!({"pid":pid}))
}

fn capture(app: &mut App, kind: ipc::CaptureKind) -> Result<Value, ErrorBody> {
    use ipc::CaptureKind::*;
    let err = |e: io::Error| ErrorBody::new(ErrorCode::Unavailable, e.to_string());
    let mut argv = Vec::new();
    match kind {
        RecordStop => {
            if let Some(pid) = app.recording {
                if unsafe { libc::kill(pid as i32, libc::SIGINT) } < 0 {
                    return Err(err(io::Error::last_os_error()));
                }
            }
            return Ok(json!({"stopping":app.recording.is_some()}));
        }
        RecordStart => {
            if let Some(pid) = app.recording {
                return Ok(json!({"pid":pid}));
            }
            let dir = PathBuf::from(
                std::env::var_os("HOME").ok_or_else(|| ErrorBody::invalid("HOME missing"))?,
            )
            .join("Videos/Recordings");
            std::fs::create_dir_all(&dir).map_err(err)?;
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            argv.extend([
                "wf-recorder".into(),
                "-f".into(),
                dir.join(format!("Recording_{stamp}.mp4"))
                    .to_string_lossy()
                    .into_owned(),
            ]);
            // wf-recorder prompts on stdin if a multi-output session lacks -o.
            // Wayland output names are already available during Mango IPC startup.
            let output = app
                .mango
                .monitors
                .iter()
                .find(|m| m.active)
                .map(|m| &m.name)
                .or_else(|| app.bars.first().map(|bar| &bar.name));
            if let Some(name) = output.filter(|name| !name.is_empty()) {
                argv.extend(["-o".into(), name.clone()]);
            }
        }
        _ => {
            argv.push(
                victoria_common::paths::scripts_dir()
                    .join("screenshot.sh")
                    .to_string_lossy()
                    .into_owned(),
            );
            argv.push(
                match kind {
                    Window => "window",
                    Screen => "screen",
                    _ => "region",
                }
                .into(),
            );
            if kind == Annotate {
                argv.push("--edit".into());
            }
        }
    }
    let pid = crate::spawn_argv(app, &argv).map_err(err)?;
    if kind == RecordStart {
        app.recording = Some(pid);
        app.children.insert(pid, crate::ChildKind::Recorder);
        app.publish(Topic::Capture, app.topic_snapshot(Topic::Capture));
        app.bar_changed();
    } else {
        app.children.insert(pid, crate::ChildKind::Screenshot);
    }
    Ok(json!({"pid":pid}))
}

fn audio_off() -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Unavailable,
        "audio is not in use (no chip or lease)",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn bind_sets_modes_and_replaces_stale_sockets() {
        let dir = std::env::temp_dir().join(format!("victoria-srv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("rt").join("daemon.sock");
        let l = bind(&path).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        // A live listener refuses a second bind.
        assert_eq!(bind(&path).unwrap_err().kind(), io::ErrorKind::AddrInUse);
        drop(l);
        // A stale socket file is replaced.
        let l2 = bind(&path).unwrap();
        let mut c = UnixStream::connect(&path).unwrap();
        c.write_all(b"x\n").unwrap();
        let (s, _) = l2.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        assert_eq!(line, "x\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peercred_matches_own_uid() {
        let (a, _b) = UnixStream::pair().unwrap();
        let cred = rustix::net::sockopt::socket_peercred(&a).unwrap();
        assert_eq!(cred.uid, rustix::process::geteuid());
    }
}

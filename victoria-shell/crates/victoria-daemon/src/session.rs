//! Session actions: lock (one hyprlock), suspend through logind (only after
//! the lock is effective) and the backend switch.
//!
//! logind's `Lock` signal for our session (loginctl lock-session, idle
//! daemons) also locks. Actions this backend does not own (logout
//! confirmation, DPMS, idle restart) answer `unsupported`, so the 3A
//! dispatcher falls back to the legacy implementation.

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use futures_lite::StreamExt;
use serde_json::{json, Value};
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use victoria_common::ipc::{Backend, ErrorBody, ErrorCode, SessionAction};
use zbus::{MatchRule, MessageStream};

use crate::server::Responder;
use crate::{App, DbusEvent, EventSender};

const LOGIN1: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";

/// hyprlock must still be alive after this long for the lock to count as
/// effective (it exits at once when it cannot lock).
pub const LOCK_SETTLE: Duration = Duration::from_millis(600);

#[derive(Debug)]
pub enum SessionCmd {
    /// Watch logind's Lock signal for this session.
    Watch,
    Suspend {
        reply: Responder,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    LockRequested,
}

#[derive(Default)]
pub struct Session {
    pub lock_pid: Option<u32>,
    pub lock_failures: u64,
    pub locks: u64,
    /// A suspend waiting for the lock to settle.
    suspend_waiting: Option<Responder>,
}

impl Session {
    pub fn locked(&self) -> bool {
        self.lock_pid.is_some()
    }

    pub fn status(&self) -> Value {
        json!({
            "locked": self.locked(),
            "locks": self.locks,
            "lock_failures": self.lock_failures,
        })
    }
}

/// Start hyprlock unless one is already running. `Ok(true)` = started now.
pub fn lock(app: &mut App) -> Result<bool, ErrorBody> {
    if app.session.lock_pid.is_some() {
        return Ok(false);
    }
    let child = Command::new("hyprlock")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(child) => {
            let pid = child.id();
            app.children.insert(pid, crate::ChildKind::Lock);
            app.session.lock_pid = Some(pid);
            app.session.locks += 1;
            app.publish_session();
            Ok(true)
        }
        Err(e) => {
            lock_failed(app, &format!("hyprlock could not start: {e}"));
            Err(ErrorBody::new(
                ErrorCode::Unavailable,
                format!("hyprlock could not start: {e}"),
            ))
        }
    }
}

fn lock_failed(app: &mut App, why: &str) {
    app.session.lock_failures += 1;
    app.warn("Session not locked", why);
    if let Some(reply) = app.session.suspend_waiting.take() {
        app.reply_to(
            reply,
            Err(ErrorBody::new(
                ErrorCode::Unavailable,
                "suspend cancelled: the session is not locked",
            )),
        );
    }
    app.publish_session();
}

/// hyprlock exited.
pub fn lock_exited(app: &mut App, pid: u32, success: bool) {
    if app.session.lock_pid != Some(pid) {
        return;
    }
    app.session.lock_pid = None;
    if !success {
        lock_failed(app, "hyprlock exited with an error");
    } else {
        app.publish_session();
    }
}

/// `session.action`; `Ok(None)` means the reply comes later.
pub fn action(
    app: &mut App,
    action: SessionAction,
    reply: Responder,
) -> Option<(Responder, Result<Value, ErrorBody>)> {
    match action {
        SessionAction::Lock => Some((reply, lock(app).map(|started| json!({"started": started})))),
        SessionAction::Suspend => {
            if app.session.suspend_waiting.is_some() {
                return Some((
                    reply,
                    Err(ErrorBody::new(
                        ErrorCode::Busy,
                        "a suspend is already pending",
                    )),
                ));
            }
            let already = app.session.locked();
            if let Err(e) = lock(app) {
                return Some((reply, Err(e)));
            }
            app.session.suspend_waiting = Some(reply);
            let delay = if already { Duration::ZERO } else { LOCK_SETTLE };
            let _ = app
                .handle
                .insert_source(Timer::from_duration(delay), |_, _, app: &mut App| {
                    if let Some(reply) = app.session.suspend_waiting.take() {
                        if app.session.locked() {
                            app.dbus
                                .send(crate::DbusCmd::Session(SessionCmd::Suspend { reply }));
                        } else {
                            app.reply_to(
                                reply,
                                Err(ErrorBody::new(
                                    ErrorCode::Unavailable,
                                    "suspend cancelled: the session is not locked",
                                )),
                            );
                        }
                    }
                    TimeoutAction::Drop
                });
            None
        }
        other => Some((
            reply,
            Err(ErrorBody::new(
                ErrorCode::Unsupported,
                format!(
                    "session action {:?} is handled by the legacy backend",
                    other.as_str()
                ),
            )),
        )),
    }
}

/// `session.switch`: run bar-switch.sh detached (it stops this daemon).
pub fn switch(backend: Backend) -> Result<Value, ErrorBody> {
    let script = victoria_common::paths::scripts_dir().join("bar-switch.sh");
    let mut cmd = Command::new(&script);
    cmd.arg(backend.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // New session: the switch survives this daemon being stopped.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
        .map(|c| json!({"pid": c.id(), "backend": backend.as_str()}))
        .map_err(|e| ErrorBody::new(ErrorCode::Unavailable, format!("{}: {e}", script.display())))
}

// ---------------------------------------------------------------------------
// D-Bus side (system bus, D-Bus thread)
// ---------------------------------------------------------------------------

async fn session_path(conn: &zbus::Connection) -> zbus::Result<zbus::zvariant::OwnedObjectPath> {
    let method = match std::env::var("XDG_SESSION_ID") {
        Ok(id) if !id.is_empty() => {
            let reply = conn
                .call_method(
                    Some(LOGIN1),
                    LOGIN1_PATH,
                    Some(MANAGER),
                    "GetSession",
                    &(id,),
                )
                .await?;
            return reply.body().deserialize();
        }
        _ => "GetSessionByPID",
    };
    let reply = conn
        .call_method(
            Some(LOGIN1),
            LOGIN1_PATH,
            Some(MANAGER),
            method,
            &(std::process::id(),),
        )
        .await?;
    reply.body().deserialize()
}

#[derive(Default)]
pub struct Logind {
    system: Option<zbus::Connection>,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

impl Logind {
    async fn system(&mut self) -> zbus::Result<zbus::Connection> {
        if let Some(c) = &self.system {
            return Ok(c.clone());
        }
        let c = zbus::Connection::system().await?;
        self.system = Some(c.clone());
        Ok(c)
    }

    pub async fn handle(&mut self, cmd: SessionCmd, events: &EventSender) {
        match cmd {
            SessionCmd::Watch => {
                if self.watcher.is_some() {
                    return;
                }
                let Ok(conn) = self.system().await else {
                    return;
                };
                let events = events.clone();
                self.watcher = Some(tokio::spawn(async move {
                    let Ok(path) = session_path(&conn).await else {
                        return;
                    };
                    let rule = MatchRule::builder()
                        .msg_type(zbus::message::Type::Signal)
                        .sender(LOGIN1)
                        .and_then(|b| b.path(path.as_str().to_owned()))
                        .and_then(|b| b.interface("org.freedesktop.login1.Session"))
                        .and_then(|b| b.member("Lock"))
                        .map(|b| b.build());
                    let Ok(rule) = rule else { return };
                    let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, Some(4)).await
                    else {
                        return;
                    };
                    while let Some(Ok(_)) = stream.next().await {
                        let _ = events.send(DbusEvent::Session(SessionEvent::LockRequested));
                    }
                }));
            }
            SessionCmd::Suspend { reply } => {
                let result = self.suspend().await;
                let _ = events.send(DbusEvent::Reply(reply, result));
            }
        }
    }

    async fn suspend(&mut self) -> Result<Value, ErrorBody> {
        let unavailable = |e: zbus::Error| ErrorBody::new(ErrorCode::Unavailable, e.to_string());
        let conn = self.system().await.map_err(unavailable)?;
        let can: String = conn
            .call_method(Some(LOGIN1), LOGIN1_PATH, Some(MANAGER), "CanSuspend", &())
            .await
            .map_err(unavailable)?
            .body()
            .deserialize()
            .map_err(unavailable)?;
        if can != "yes" {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                format!("logind CanSuspend answered {can:?}"),
            ));
        }
        conn.call_method(
            Some(LOGIN1),
            LOGIN1_PATH,
            Some(MANAGER),
            "Suspend",
            &(false,),
        )
        .await
        .map_err(unavailable)?;
        Ok(json!({"suspended": true}))
    }
}

//! The D-Bus thread: one current-thread tokio runtime that owns the session
//! bus connection (notifications server, MPRIS, tray) and, lazily, the
//! system bus (logind). It talks to the main loop only through channels.

use std::thread::JoinHandle;

use serde_json::Value;
use smithay_client_toolkit::reexports::calloop::channel::Sender;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use victoria_common::ipc::ErrorBody;

use crate::media::{MediaCmd, Mpris, Player};
use crate::nm::{NetCmd, NetName, Nm};
use crate::notify::{NotifyCmd, SharedStore};
use crate::server::Responder;
use crate::session::{Logind, SessionCmd, SessionEvent};
use crate::tray::{Tray, TrayCmd, TrayItem};

#[derive(Debug)]
pub enum DbusCmd {
    Notify(NotifyCmd),
    Tray(TrayCmd),
    Media(MediaCmd),
    Session(SessionCmd),
    Net(NetCmd),
    Shutdown,
}

#[derive(Debug)]
pub enum DbusEvent {
    /// The session bus is up; whether org.freedesktop.Notifications is ours.
    NotifyOwned(bool),
    /// No session bus at all.
    Failed(String),
    NotificationsChanged,
    Media(Vec<Player>),
    Tray(Vec<TrayItem>),
    Session(SessionEvent),
    /// NetworkManager's connection for an interface (None: unknown/no NM).
    NetName(String, Option<NetName>),
    Reply(Responder, Result<Value, ErrorBody>),
}

pub type EventSender = Sender<DbusEvent>;

#[derive(Default)]
pub struct DbusHandle {
    tx: Option<UnboundedSender<DbusCmd>>,
    thread: Option<JoinHandle<()>>,
}

impl DbusHandle {
    pub fn spawn(store: SharedStore, events: EventSender) -> DbusHandle {
        let (tx, mut rx) = unbounded_channel::<DbusCmd>();
        let thread = std::thread::Builder::new()
            .name("victoria-dbus".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = events.send(DbusEvent::Failed(e.to_string()));
                        return;
                    }
                };
                rt.block_on(async move {
                    let conn = match zbus::Connection::session().await {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = events.send(DbusEvent::Failed(e.to_string()));
                            // Keep draining so senders never block or error.
                            while let Some(cmd) = rx.recv().await {
                                if matches!(cmd, DbusCmd::Shutdown) {
                                    break;
                                }
                            }
                            return;
                        }
                    };
                    let owned = crate::notify::serve(&conn, store, events.clone())
                        .await
                        .unwrap_or(false);
                    let _ = events.send(DbusEvent::NotifyOwned(owned));
                    let mut mpris = Mpris::default();
                    let mut tray = Tray::default();
                    let mut logind = Logind::default();
                    let mut nm = Nm::default();
                    while let Some(cmd) = rx.recv().await {
                        match cmd {
                            DbusCmd::Notify(c) => crate::notify::handle(&conn, c).await,
                            DbusCmd::Media(c) => mpris.handle(&conn, c, &events).await,
                            DbusCmd::Tray(c) => tray.handle(&conn, c, &events).await,
                            DbusCmd::Session(c) => logind.handle(c, &events).await,
                            DbusCmd::Net(c) => nm.handle(c, &events).await,
                            DbusCmd::Shutdown => break,
                        }
                    }
                    tray.handle(&conn, TrayCmd::Enable(false), &events).await;
                    mpris.handle(&conn, MediaCmd::Enable(false), &events).await;
                    let _ = conn.release_name(crate::notify::NAME).await;
                });
            })
            .ok();
        DbusHandle {
            tx: Some(tx),
            thread,
        }
    }

    pub fn running(&self) -> bool {
        self.thread.is_some()
    }

    pub fn send(&self, cmd: DbusCmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }

    /// Release the bus names and join the thread.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(DbusCmd::Shutdown);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

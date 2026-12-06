//! MPRIS players (`org.mpris.MediaPlayer2.*`).
//!
//! MPRIS has a global switch (`enable_mpris`). Off: no proxies, no match
//! rules, no timers and no card. On: the D-Bus thread subscribes only while a
//! visible chip or an interested panel exists (refcount in `collectors`).
//! No position timer is created: the bar never shows the position.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use futures_lite::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use victoria_common::ipc::{ErrorBody, ErrorCode, MediaAction};
use zbus::zvariant::OwnedValue;
use zbus::{MatchRule, MessageStream};

use crate::server::Responder;
use crate::{DbusEvent, EventSender};

pub const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Player {
    pub bus: String,
    pub identity: String,
    /// `DesktopEntry` of the player: its `.desktop` id and usually its icon.
    pub desktop_entry: String,
    pub status: String,
    pub title: String,
    pub artist: String,
    pub art_url: String,
    pub track: String,
    pub length: i64,
    pub position: i64,
    pub shuffle: bool,
    pub loop_status: String,
}

impl Player {
    pub fn playing(&self) -> bool {
        self.status == "Playing"
    }

    pub fn short_name(&self) -> &str {
        self.bus.strip_prefix(PREFIX).unwrap_or(&self.bus)
    }
}

/// The player the bar shows: playing with a title, else any with a title,
/// else the first.
pub fn active_player(players: &[Player]) -> Option<&Player> {
    players
        .iter()
        .find(|p| p.playing() && !p.title.is_empty())
        .or_else(|| players.iter().find(|p| !p.title.is_empty()))
        .or_else(|| players.first())
}

pub fn snapshot(players: &[Player]) -> Value {
    json!({
        "players": players,
        "active": active_player(players).map(|p| p.bus.clone()),
    })
}

#[derive(Debug)]
pub enum MediaCmd {
    Enable(bool),
    Action {
        player: Option<String>,
        action: MediaAction,
        reply: Option<Responder>,
    },
}

type Players = Arc<Mutex<BTreeMap<String, Player>>>;

fn send_snapshot(players: &Players, events: &EventSender) {
    let list: Vec<Player> = players
        .lock()
        .map(|p| p.values().cloned().collect())
        .unwrap_or_default();
    let _ = events.send(DbusEvent::Media(list));
}

fn metadata(map: &HashMap<String, OwnedValue>, player: &mut Player) {
    player.art_url = map
        .get("mpris:artUrl")
        .and_then(|v| <&str>::try_from(v).ok())
        .unwrap_or("")
        .into();
    player.track = map
        .get("mpris:trackid")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| zbus::zvariant::OwnedObjectPath::try_from(v).ok())
        .map(|p| p.to_string())
        .unwrap_or_default();
    player.length = map
        .get("mpris:length")
        .and_then(|v| i64::try_from(v).ok())
        .unwrap_or(0);
    player.title = map
        .get("xesam:title")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
        .unwrap_or_default();
    player.artist = map
        .get("xesam:artist")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .map(|a| a.join(", "))
        .unwrap_or_default();
}

fn apply_props(props: &HashMap<String, OwnedValue>, player: &mut Player) {
    if let Some(v) = props.get("Position").and_then(|v| i64::try_from(v).ok()) {
        player.position = v;
    }
    if let Some(v) = props.get("Shuffle").and_then(|v| bool::try_from(v).ok()) {
        player.shuffle = v;
    }
    if let Some(v) = props
        .get("LoopStatus")
        .and_then(|v| <&str>::try_from(v).ok())
    {
        player.loop_status = v.into();
    }
    if let Some(s) = props
        .get("PlaybackStatus")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
    {
        player.status = s;
    }
    if let Some(m) = props
        .get("Metadata")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| HashMap::<String, OwnedValue>::try_from(v).ok())
    {
        metadata(&m, player);
    }
}

async fn get_all(
    conn: &zbus::Connection,
    bus: &str,
    iface: &str,
) -> zbus::Result<HashMap<String, OwnedValue>> {
    let reply = conn
        .call_method(
            Some(bus),
            PATH,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &(iface,),
        )
        .await?;
    reply.body().deserialize()
}

async fn watch_player(conn: zbus::Connection, bus: String, players: Players, events: EventSender) {
    let mut player = Player {
        bus: bus.clone(),
        ..Player::default()
    };
    if let Ok(props) = get_all(&conn, &bus, "org.mpris.MediaPlayer2").await {
        let text = |key: &str| {
            props
                .get(key)
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| String::try_from(v).ok())
                .unwrap_or_default()
        };
        player.identity = text("Identity");
        player.desktop_entry = text("DesktopEntry");
    }
    // Subscribe before reading so no change is lost in between.
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(bus.as_str())
        .and_then(|b| b.path(PATH))
        .and_then(|b| b.interface("org.freedesktop.DBus.Properties"))
        .and_then(|b| b.member("PropertiesChanged"))
        .map(|b| b.build());
    let stream = match rule {
        Ok(rule) => MessageStream::for_match_rule(rule, &conn, Some(16))
            .await
            .ok(),
        Err(_) => None,
    };
    if let Ok(props) = get_all(&conn, &bus, PLAYER_IFACE).await {
        apply_props(&props, &mut player);
    }
    if let Ok(mut map) = players.lock() {
        map.insert(bus.clone(), player.clone());
    }
    send_snapshot(&players, &events);
    let Some(mut stream) = stream else { return };
    while let Some(Ok(msg)) = stream.next().await {
        type Changed = (String, HashMap<String, OwnedValue>, Vec<String>);
        let Ok((iface, changed, _invalidated)) = msg.body().deserialize::<Changed>() else {
            continue;
        };
        if iface != PLAYER_IFACE {
            continue;
        }
        apply_props(&changed, &mut player);
        if let Ok(mut map) = players.lock() {
            map.insert(bus.clone(), player.clone());
        }
        send_snapshot(&players, &events);
    }
}

#[derive(Default)]
pub struct Mpris {
    active: Option<Active>,
}

struct Active {
    watcher: JoinHandle<()>,
    tasks: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    players: Players,
}

impl Mpris {
    pub async fn handle(&mut self, conn: &zbus::Connection, cmd: MediaCmd, events: &EventSender) {
        match cmd {
            MediaCmd::Enable(true) if self.active.is_none() => self.start(conn, events),
            MediaCmd::Enable(true) => {}
            MediaCmd::Enable(false) => self.stop(events),
            MediaCmd::Action {
                player,
                action,
                reply,
            } => {
                let result = self.action(conn, player, action).await;
                if let Some(reply) = reply {
                    let _ = events.send(DbusEvent::Reply(reply, result));
                }
            }
        }
    }

    fn start(&mut self, conn: &zbus::Connection, events: &EventSender) {
        let players: Players = Arc::default();
        let tasks: Arc<Mutex<HashMap<String, JoinHandle<()>>>> = Arc::default();
        let (c, p, t, e) = (conn.clone(), players.clone(), tasks.clone(), events.clone());
        let watcher = tokio::spawn(async move {
            let add = |bus: String| {
                let handle =
                    tokio::spawn(watch_player(c.clone(), bus.clone(), p.clone(), e.clone()));
                if let Ok(mut tasks) = t.lock() {
                    if let Some(old) = tasks.insert(bus, handle) {
                        old.abort();
                    }
                }
            };
            let rule = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.freedesktop.DBus")
                .and_then(|b| b.interface("org.freedesktop.DBus"))
                .and_then(|b| b.member("NameOwnerChanged"))
                .and_then(|b| b.arg0ns("org.mpris.MediaPlayer2"))
                .map(|b| b.build());
            let Ok(rule) = rule else { return };
            let Ok(mut stream) = MessageStream::for_match_rule(rule, &c, Some(32)).await else {
                return;
            };
            if let Ok(dbus) = zbus::fdo::DBusProxy::new(&c).await {
                if let Ok(names) = dbus.list_names().await {
                    for name in names {
                        if name.as_str().starts_with(PREFIX) {
                            add(name.to_string());
                        }
                    }
                }
            }
            send_snapshot(&p, &e);
            while let Some(Ok(msg)) = stream.next().await {
                let Ok((name, _old, new)) = msg.body().deserialize::<(String, String, String)>()
                else {
                    continue;
                };
                if !name.starts_with(PREFIX) {
                    continue;
                }
                if new.is_empty() {
                    if let Ok(mut tasks) = t.lock() {
                        if let Some(h) = tasks.remove(&name) {
                            h.abort();
                        }
                    }
                    if let Ok(mut map) = p.lock() {
                        map.remove(&name);
                    }
                    send_snapshot(&p, &e);
                } else {
                    add(name);
                }
            }
        });
        self.active = Some(Active {
            watcher,
            tasks,
            players,
        });
    }

    /// Drop every stream (their match rules go with them) and the card.
    fn stop(&mut self, events: &EventSender) {
        if let Some(active) = self.active.take() {
            active.watcher.abort();
            if let Ok(mut tasks) = active.tasks.lock() {
                for (_, h) in tasks.drain() {
                    h.abort();
                }
            }
            if let Ok(mut p) = active.players.lock() {
                p.clear();
            }
        }
        let _ = events.send(DbusEvent::Media(Vec::new()));
    }

    async fn action(
        &self,
        conn: &zbus::Connection,
        player: Option<String>,
        action: MediaAction,
    ) -> Result<Value, ErrorBody> {
        let Some(active) = &self.active else {
            return Err(ErrorBody::new(
                ErrorCode::Unavailable,
                "MPRIS is off or not in use",
            ));
        };
        let list: Vec<Player> = active
            .players
            .lock()
            .map(|p| p.values().cloned().collect())
            .unwrap_or_default();
        let target = match player {
            Some(name) => list
                .iter()
                .find(|p| p.bus == name || p.short_name() == name)
                .cloned(),
            None => active_player(&list).cloned(),
        };
        let Some(target) = target else {
            return Err(ErrorBody::new(ErrorCode::Unavailable, "no media player"));
        };
        conn.call_method(
            Some(target.bus.as_str()),
            PATH,
            Some(PLAYER_IFACE),
            action.dbus_method(),
            &(),
        )
        .await
        .map_err(|e| ErrorBody::new(ErrorCode::Unavailable, e.to_string()))?;
        Ok(json!({"player": target.bus}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(bus: &str, status: &str, title: &str) -> Player {
        Player {
            bus: bus.into(),
            status: status.into(),
            title: title.into(),
            ..Player::default()
        }
    }

    #[test]
    fn active_player_choice() {
        let list = vec![
            p("org.mpris.MediaPlayer2.firefox", "Paused", "Video"),
            p("org.mpris.MediaPlayer2.spotify", "Playing", "Song"),
        ];
        assert_eq!(active_player(&list).unwrap().short_name(), "spotify");
        let list = vec![p("a", "Stopped", ""), p("b", "Paused", "T")];
        assert_eq!(active_player(&list).unwrap().bus, "b");
        assert!(active_player(&[]).is_none());
    }
}

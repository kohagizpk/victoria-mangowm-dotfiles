use crate::{Action, Cell, Kind, Model, Rows, Sender, Slider, Update};
use chrono::Local;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{OwnedObjectPath, OwnedValue},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const NM: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const WIFI: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const BLUE: &str = "org.bluez";
const PPD: &str = "net.hadess.PowerProfiles";
const PP_PATH: &str = "/net/hadess/PowerProfiles";

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub label: String,
    pub path: String,
    pub extra: String,
}
pub struct Discovery {
    stop: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}
fn system() -> zbus::Result<Connection> {
    zbus::blocking::connection::Builder::system()?
        .method_timeout(Duration::from_millis(900))
        .build()
}
fn objects(conn: &Connection) -> zbus::Result<zbus::fdo::ManagedObjects> {
    Proxy::new(conn, BLUE, "/", "org.freedesktop.DBus.ObjectManager")?
        .call("GetManagedObjects", &())
}
fn blue_list(conn: &Connection) -> Result<Vec<Device>> {
    let mut list = Vec::new();
    for (path, ifaces) in objects(conn)? {
        let Some((_, p)) = ifaces
            .iter()
            .find(|(k, _)| k.as_str() == "org.bluez.Device1")
        else {
            continue;
        };
        let label = p
            .get("Alias")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or(path.as_str());
        let connected = p.get("Connected").and_then(|v| bool::try_from(v).ok()) == Some(true);
        list.push(Device {
            label: label.into(),
            path: path.to_string(),
            extra: if connected { "Disconnect" } else { "Connect" }.into(),
        });
    }
    Ok(list)
}
fn wireless(conn: &Connection) -> Result<Vec<OwnedObjectPath>> {
    let paths: Vec<OwnedObjectPath> = Proxy::new(conn, NM, ROOT, NM)?.call("GetDevices", &())?;
    Ok(paths
        .into_iter()
        .filter(|p| {
            Proxy::new(
                conn,
                NM,
                p.as_str(),
                "org.freedesktop.NetworkManager.Device",
            )
            .ok()
            .and_then(|proxy| proxy.get_property::<u32>("DeviceType").ok())
                == Some(2)
        })
        .collect())
}
fn wifi_list(conn: &Connection, paths: &[OwnedObjectPath]) -> Result<Vec<Device>> {
    let mut list = Vec::new();
    for device in paths {
        let aps: Vec<OwnedObjectPath> =
            Proxy::new(conn, NM, device.as_str(), WIFI)?.call("GetAllAccessPoints", &())?;
        for ap in aps.into_iter().take(64) {
            let p = Proxy::new(
                conn,
                NM,
                ap.as_str(),
                "org.freedesktop.NetworkManager.AccessPoint",
            )?;
            let ssid: Vec<u8> = p.get_property("Ssid")?;
            if ssid.is_empty() {
                continue;
            }
            let bssid: String = p.get_property("HwAddress")?;
            list.push(Device {
                label: String::from_utf8_lossy(&ssid).into(),
                path: bssid,
                extra: device.to_string(),
            });
        }
    }
    Ok(list)
}
fn scan(kind: &str, stop: mpsc::Receiver<()>, generation: u64, tx: &Sender) -> Result<()> {
    let conn = system()?;
    let mut paths = vec![];
    let mut blue = None;
    if kind == "Bluetooth" {
        let path = objects(&conn)?
            .into_iter()
            .find(|(_, i)| i.keys().any(|k| k.as_str() == "org.bluez.Adapter1"))
            .ok_or("No Bluetooth adapter")?
            .0;
        let p = Proxy::new(&conn, BLUE, path, "org.bluez.Adapter1")?;
        p.call::<_, _, ()>("StartDiscovery", &())?;
        blue = Some(p);
    } else {
        paths = wireless(&conn)?;
        if paths.is_empty() {
            return Err("No Wi-Fi adapter".into());
        }
        for d in &paths {
            Proxy::new(&conn, NM, d.as_str(), WIFI)?
                .call::<_, _, ()>("RequestScan", &(HashMap::<String, OwnedValue>::new(),))?;
        }
    }
    let result = loop {
        if stop.try_recv().is_ok() {
            break Ok(());
        }
        let devices = if blue.is_some() {
            blue_list(&conn)
        } else {
            wifi_list(&conn, &paths)
        };
        match devices {
            Ok(mut d) => {
                d.sort_by(|a, b| a.label.cmp(&b.label));
                if tx.send(Update::Devices(generation, Ok(d))).is_err() {
                    break Ok(());
                }
            }
            Err(e) => break Err(e),
        }
        if !matches!(
            stop.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Timeout)
        ) {
            break Ok(());
        }
    };
    if let Some(p) = blue {
        p.call::<_, _, ()>("StopDiscovery", &())?;
    }
    result
}
pub fn discover(kind: &'static str, generation: u64, tx: Sender) -> Discovery {
    let (stop, rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        if let Err(e) = scan(kind, rx, generation, &tx) {
            let _ = tx.send(Update::Devices(generation, Err(e.to_string())));
        }
    });
    Discovery {
        stop,
        thread: Some(thread),
    }
}
pub fn connect(kind: &str, d: &Device) -> Result<()> {
    let conn = system()?;
    if kind == "Bluetooth" {
        Proxy::new(&conn, BLUE, d.path.as_str(), "org.bluez.Device1")?
            .call::<_, _, ()>(d.extra.as_str(), &())?;
    } else {
        let status = std::process::Command::new("nmcli")
            .args(["--wait", "10", "device", "wifi", "connect", &d.path])
            .status()?;
        if !status.success() {
            return Err("NetworkManager could not connect".into());
        }
    }
    Ok(())
}
pub fn profiles() -> Option<(String, Vec<String>)> {
    let conn = system().ok()?;
    let p = Proxy::new(&conn, PPD, PP_PATH, PPD).ok()?;
    let active = p.get_property("ActiveProfile").ok()?;
    let all: Vec<HashMap<String, OwnedValue>> = p.get_property("Profiles").ok()?;
    Some((
        active,
        all.iter()
            .filter_map(|p| {
                p.get("Profile")
                    .and_then(|v| <&str>::try_from(v).ok())
                    .map(str::to_owned)
            })
            .collect(),
    ))
}
pub fn profile(value: &str) -> Result<()> {
    let conn = system()?;
    Proxy::new(&conn, PPD, PP_PATH, PPD)?.set_property("ActiveProfile", value)?;
    Ok(())
}
/// What the Control Center tiles show besides the daemon's quick state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// NetworkManager's primary connection: (name, wireless).
    pub network: Option<(String, bool)>,
    /// Some(powered) when a Bluetooth adapter exists.
    pub bluetooth: Option<bool>,
    pub performance: bool,
    pub focus: bool,
}
fn primary_connection(conn: &Connection) -> Option<(String, bool)> {
    let root = Proxy::new(conn, NM, ROOT, NM).ok()?;
    let active: OwnedObjectPath = root.get_property("PrimaryConnection").ok()?;
    if active.as_str() == "/" {
        return None;
    }
    let p = Proxy::new(
        conn,
        NM,
        active.as_str(),
        "org.freedesktop.NetworkManager.Connection.Active",
    )
    .ok()?;
    let id: String = p.get_property("Id").ok()?;
    let kind: String = p.get_property("Type").unwrap_or_default();
    Some((id, kind.contains("wireless")))
}
fn bluetooth_powered(conn: &Connection) -> Option<bool> {
    let mut found = None;
    for (_, ifaces) in objects(conn).ok()? {
        if let Some((_, p)) = ifaces
            .iter()
            .find(|(k, _)| k.as_str() == "org.bluez.Adapter1")
        {
            let on = p.get("Powered").and_then(|v| bool::try_from(v).ok()) == Some(true);
            found = Some(found.unwrap_or(false) || on);
        }
    }
    found
}
fn state_file(name: &str) -> std::path::PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".local/state")
        })
        .join("victoria")
        .join(name)
}
/// One-shot status read (system bus + two small files), off the UI thread.
pub fn status() -> Status {
    let conn = system().ok();
    let performance =
        std::fs::read_to_string(victoria_common::paths::local_dir().join("performance.conf"))
            .is_ok_and(|t| t.lines().any(|l| l.trim() == "animations=0"));
    Status {
        network: conn.as_ref().and_then(primary_connection),
        bluetooth: conn.as_ref().and_then(bluetooth_powered),
        performance,
        focus: state_file("focus.json").exists(),
    }
}
fn capitalize(s: &str) -> String {
    let s = s.replace('-', " ");
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}
fn on_off(v: bool) -> String {
    if v { "On" } else { "Off" }.into()
}
fn tile(title: &str, icon: &str, sub: String, action: Action, on: bool) -> Cell {
    Cell::button(title, action)
        .kind(Kind::Tile {
            icon: icon.into(),
            sub,
            chevron: false,
        })
        .active(on)
}
pub fn rows(m: &Model, r: &mut Rows) {
    let quick = &m.data["quick"];
    let user = std::env::var("USER").unwrap_or_else(|_| "Victoria".into());
    let date = Local::now()
        .format(if m.settings()["date_format"] == "mdy" {
            "%A, %B %-d"
        } else {
            "%A, %-d %B"
        })
        .to_string();
    let mut header = Cell::label(user).kind(Kind::Header(date));
    header.image = m.avatar.clone();
    r.push(vec![
        header,
        Cell::icon("\u{f013}", Action::Script("settings")),
        Cell::icon(
            "\u{f033e}",
            Action::Rpc("session.action", json!({"action":"lock"}), true),
        ),
    ]);
    // Wi-Fi and Bluetooth expand into a device list below their row.
    let st = &m.status;
    let mut pair = vec![];
    for kind in ["Wi-Fi", "Bluetooth"] {
        let open = m.expanded == Some(kind);
        let (icon, sub, on) = if kind == "Wi-Fi" {
            match &st.network {
                Some((name, true)) => ("\u{f05a9}", name.clone(), true),
                Some((name, false)) => ("\u{f0200}", format!("Wired · {name}"), true),
                None => ("\u{f05aa}", "Disconnected".into(), false),
            }
        } else {
            match st.bluetooth {
                Some(true) => ("\u{f00af}", "On".into(), true),
                Some(false) => ("\u{f00b2}", "Off".into(), false),
                None => ("\u{f00b2}", "Unavailable".into(), false),
            }
        };
        pair.push(
            Cell::button(kind, Action::Expand(kind))
                .kind(Kind::Tile {
                    icon: icon.into(),
                    sub,
                    chevron: true,
                })
                .active(on || open),
        );
    }
    r.push(pair);
    if let Some(kind) = m.expanded {
        if m.devices.is_empty() {
            r.info(m.scan_status.as_deref().unwrap_or("Searching…"));
        }
        let icon = if kind == "Wi-Fi" {
            "\u{f05a9}"
        } else {
            "\u{f00af}"
        };
        for d in &m.devices {
            let sub = if kind == "Bluetooth" {
                d.extra.clone()
            } else {
                String::new()
            };
            r.push(vec![Cell::button(
                &d.label,
                Action::Connect(kind, d.clone()),
            )
            .kind(Kind::Item {
                icon: icon.into(),
                sub,
            })]);
        }
    }
    let toggle = |title, icon, key: &'static str| {
        let on = quick[key] == true;
        tile(
            title,
            icon,
            on_off(on),
            Action::Rpc("quick.set", json!({"key":key,"value":!on}), false),
            on,
        )
    };
    let night = quick["nightLight"] == true;
    let k = quick["nightTemp"].as_u64().unwrap_or(3800);
    r.push(vec![
        toggle("Do not disturb", "\u{f009b}", "dnd"),
        tile(
            "Night light",
            "\u{f0594}",
            if night {
                format!("{k} K")
            } else {
                "Off".into()
            },
            Action::Rpc(
                "quick.set",
                json!({"key":"nightLight","value":!night}),
                false,
            ),
            night,
        ),
    ]);
    if night {
        r.push(vec![Cell::slider(
            "Temperature".into(),
            (k as f64 - 2500.) / 3500.,
            Slider::Temperature,
        )
        .kind(Kind::Volume {
            sub: "Night light".into(),
            value: format!("{k} K"),
        })]);
    }
    r.push(vec![
        toggle("Keep awake", "\u{f0176}", "caffeine"),
        tile(
            "Performance",
            "\u{f0e7}",
            if st.performance {
                "Effects disabled".into()
            } else {
                "Off".into()
            },
            Action::Script("performance"),
            st.performance,
        ),
    ]);
    let (profile, has_profiles) = match &m.profiles {
        Some((active, list)) if !list.is_empty() => (capitalize(active), true),
        _ => ("Unavailable".into(), false),
    };
    r.push(vec![
        tile(
            "Power profile",
            "\u{f0e4}",
            profile,
            if has_profiles {
                Action::NextProfile
            } else {
                Action::None
            },
            m.profiles.as_ref().is_some_and(|(a, _)| a == "performance"),
        ),
        tile(
            "Focus mode",
            "\u{f186}",
            on_off(st.focus),
            Action::Script("focus"),
            st.focus,
        ),
    ]);
    // Notifications.
    let entries = m.data["notifications"].as_array();
    let empty = entries.map_or(true, Vec::is_empty);
    if empty {
        r.section("Notifications");
        r.info("You're all caught up.");
    } else {
        r.push(vec![
            Cell::section("Notifications"),
            Cell::button("Clear all", Action::ClearNotifications)
                .kind(Kind::Chip("\u{f0b89}".into()))
                .fixed(112.),
        ]);
    }
    for n in entries.into_iter().flatten().rev().take(6) {
        let id = &n["id"];
        let title = n["summary"].as_str().unwrap_or("Notification");
        let body = n["body"].as_str().unwrap_or("").to_owned();
        let default = n["actions"]
            .as_array()
            .is_some_and(|v| v.iter().any(|a| a["key"] == "default"));
        let action = if default {
            Action::Rpc(
                "notification.action",
                json!({"id":id,"key":"default"}),
                true,
            )
        } else {
            Action::None
        };
        r.push(vec![
            Cell::button(title, action).kind(Kind::Note(body)),
            Cell::icon(
                "\u{f0156}",
                Action::Rpc("notification.close", json!({"id":id}), false),
            ),
        ]);
    }
    // Sound.
    r.section("Sound");
    for (target, key, label, on, off) in [
        ("sink", "sinks", "Output", "\u{f057e}", "\u{f075f}"),
        ("source", "sources", "Microphone", "\u{f036c}", "\u{f036d}"),
    ] {
        let dev = m.data["audio"][key]
            .as_array()
            .and_then(|v| v.iter().find(|d| d["default"] == true));
        let v = dev.and_then(|d| d["volume"].as_f64()).unwrap_or(0.);
        let muted = dev.is_some_and(|d| d["mute"] == true);
        let name = dev
            .and_then(|d| d["description"].as_str().filter(|s| !s.is_empty()))
            .unwrap_or(label);
        r.push(vec![
            Cell::button(
                if muted { off } else { on },
                Action::Rpc(
                    "audio.mute",
                    json!({"target":target,"id":"default","on":!muted}),
                    false,
                ),
            )
            .kind(Kind::Badge(String::new()))
            .fixed(40.)
            .active(muted),
            crate::mixer::volume(name, target, Value::from("default"), v).kind(Kind::Volume {
                sub: label.into(),
                value: format!("{:.0}%", v * 100.),
            }),
        ]);
    }
    let open = |view: &str| {
        Action::Rpc(
            "panel.open",
            json!({"kind":"mixer","view":view,"seat":m.seat,"output":m.output}),
            true,
        )
    };
    r.push(vec![
        Cell::button("Mixer", open("sink"))
            .kind(Kind::Chip("\u{f057e}".into()))
            .fixed(96.),
        Cell::button("Inputs", open("source"))
            .kind(Kind::Chip("\u{f036c}".into()))
            .fixed(96.),
    ]);
    crate::media::rows(m, r, true);
    crate::capture::rows(m, r);
}

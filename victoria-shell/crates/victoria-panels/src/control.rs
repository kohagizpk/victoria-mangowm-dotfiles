use crate::{Action, Cell, Model, Rows, Sender, Slider, Update};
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
pub fn rows(m: &Model, r: &mut Rows) {
    let quick = &m.data["quick"];
    let mut user = Cell::label(std::env::var("USER").unwrap_or_else(|_| "Victoria".into()));
    user.image = m.avatar.clone();
    let date = Local::now()
        .format(if m.settings()["date_format"] == "mdy" {
            "%b %d, %Y"
        } else {
            "%d %b %Y"
        })
        .to_string();
    r.push(vec![user, Cell::label(date)]);
    r.push(vec![
        Cell::button("  Settings", Action::Script("settings")),
        Cell::button(
            "Lock",
            Action::Rpc("session.action", json!({"action":"lock"}), true),
        ),
    ]);
    for kind in ["Wi-Fi", "Bluetooth"] {
        let on = m.expanded == Some(kind);
        r.push(vec![Cell::button(
            format!("{}   {}", kind, if on { "⌄" } else { "›" }),
            Action::Expand(kind),
        )
        .active(on)]);
        if on {
            if m.devices.is_empty() {
                r.info(m.scan_status.as_deref().unwrap_or("Searching…"));
            }
            for d in &m.devices {
                r.button(&d.label, Action::Connect(kind, d.clone()));
            }
        }
    }
    let toggle = |label, key: &'static str| {
        Cell::button(
            label,
            Action::Rpc(
                "quick.set",
                json!({"key":key,"value":quick[key]!=true}),
                false,
            ),
        )
        .active(quick[key] == true)
    };
    r.push(vec![
        toggle("Do not disturb", "dnd"),
        toggle("Night light", "nightLight"),
        toggle("Keep awake", "caffeine"),
    ]);
    if quick["nightLight"] == true {
        let k = quick["nightTemp"].as_u64().unwrap_or(3800);
        r.push(vec![Cell::slider(
            format!("Temperature   {k} K"),
            (k as f64 - 2500.) / 3500.,
            Slider::Temperature,
        )]);
    }
    r.push(vec![
        Cell::button("Performance", Action::Script("performance")),
        Cell::button("Focus", Action::Script("focus")),
    ]);
    if let Some((active, profiles)) = &m.profiles {
        r.push(
            profiles
                .iter()
                .map(|p| Cell::button(p, Action::Profile(p.clone())).active(p == active))
                .collect(),
        );
    }
    for (target, key, label) in [
        ("sink", "sinks", "Output"),
        ("source", "sources", "Microphone"),
    ] {
        let dev = m.data["audio"][key]
            .as_array()
            .and_then(|v| v.iter().find(|d| d["default"] == true));
        let v = dev.and_then(|d| d["volume"].as_f64()).unwrap_or(0.);
        r.push(vec![
            crate::mixer::volume(label, target, Value::from("default"), v),
            Cell::button(
                "Open mixer",
                Action::Rpc(
                    "panel.open",
                    json!({"kind":"mixer","view":target,"seat":m.seat,"output":m.output}),
                    true,
                ),
            ),
        ]);
    }
    crate::media::rows(m, r, true);
    crate::capture::rows(m, r);
    r.info("Notifications");
    let entries = m.data["notifications"].as_array();
    if entries.map_or(true, Vec::is_empty) {
        r.info("No recent notifications");
    } else {
        r.button("Clear all", Action::ClearNotifications);
    }
    for n in entries.into_iter().flatten().rev() {
        let id = &n["id"];
        let title = n["summary"].as_str().unwrap_or("Notification");
        let default = n["actions"]
            .as_array()
            .is_some_and(|v| v.iter().any(|a| a["key"] == "default"));
        let mut c = if default {
            Cell::button(
                title,
                Action::Rpc(
                    "notification.action",
                    json!({"id":id,"key":"default"}),
                    true,
                ),
            )
        } else {
            Cell::label(title)
        };
        c.wide = true;
        r.push(vec![
            c,
            Cell::button(
                "×",
                Action::Rpc("notification.close", json!({"id":id}), false),
            ),
        ]);
        if let Some(body) = n["body"].as_str().filter(|s| !s.is_empty()) {
            r.info(body);
        }
    }
}

use crate::{Action, Cell, Model, Rows, Slider};
use serde_json::{json, Value};
use std::{
    io,
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
};
pub fn player(m: &Model) -> Option<&Value> {
    if !m.media_enabled() {
        return None;
    }
    let list = m.data["media"]["players"].as_array()?;
    list.iter()
        .find(|p| p["bus"] == m.view)
        .or_else(|| list.iter().find(|p| p["bus"] == m.data["media"]["active"]))
        .or(list.first())
}
pub fn rows(m: &Model, r: &mut Rows, mini: bool) {
    let Some(p) = player(m) else {
        if !mini {
            r.info("No active player");
        }
        return;
    };
    let bus = p["bus"].as_str().unwrap_or("");
    if !mini {
        for entry in m.data["media"]["players"].as_array().into_iter().flatten() {
            let name = entry["bus"].as_str().unwrap_or("");
            let label = entry["identity"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(name);
            r.push(vec![
                Cell::button(label, Action::View(name.into())).active(name == bus)
            ]);
        }
        if let Some(path) = m
            .art
            .as_ref()
            .filter(|(key, _)| p["art_url"] == key.as_str())
            .map(|(_, p)| p)
        {
            let mut c = Cell::label("");
            c.image = Some(path.clone());
            c.cover = true;
            r.push(vec![c]);
        }
    }
    r.info(format!(
        "{}   {}",
        p["title"].as_str().unwrap_or(""),
        p["artist"].as_str().unwrap_or("")
    ));
    let btn = |label, op| {
        Cell::button(
            label,
            Action::Rpc("media.action", json!({"player":bus,"action":op}), false),
        )
    };
    r.push(vec![
        btn("Previous", "previous"),
        btn(
            if p["status"] == "Playing" {
                "Pause"
            } else {
                "Play"
            },
            "play-pause",
        ),
        btn("Next", "next"),
    ]);
    if !mini {
        let length = p["length"].as_i64().unwrap_or(0);
        if length > 0 {
            let pos = m
                .position
                .unwrap_or_else(|| p["position"].as_i64().unwrap_or(0));
            r.push(vec![Cell::slider(
                format!(
                    "{}:{:02}  /  {}:{:02}",
                    pos / 60000000,
                    pos / 1000000 % 60,
                    length / 60000000,
                    length / 1000000 % 60
                ),
                pos as f64 / length as f64,
                Slider::Seek(bus.into(), p["track"].as_str().unwrap_or("").into(), length),
            )]);
        }
        r.push(vec![
            Cell::button(
                "Shuffle",
                Action::Media(bus.into(), "Shuffle", json!(p["shuffle"] != true)),
            )
            .active(p["shuffle"] == true),
            Cell::button(
                format!("Loop · {}", p["loop_status"].as_str().unwrap_or("None")),
                Action::Media(
                    bus.into(),
                    "LoopStatus",
                    json!(match p["loop_status"].as_str() {
                        Some("Playlist") => "Track",
                        Some("Track") => "None",
                        _ => "Playlist",
                    }),
                ),
            ),
        ]);
    }
}
const PATH: &str = "/org/mpris/MediaPlayer2";
const IFACE: &str = "org.mpris.MediaPlayer2.Player";
pub fn set(bus: &str, key: &str, value: &Value) -> Result<(), Box<dyn std::error::Error>> {
    let conn = zbus::blocking::Connection::session()?;
    let proxy = zbus::blocking::Proxy::new(&conn, bus, PATH, IFACE)?;
    match key {
        "Shuffle" => proxy.set_property(key, value.as_bool().unwrap_or(false))?,
        "LoopStatus" => proxy.set_property(key, value.as_str().unwrap_or("None"))?,
        "Position" => {
            let track =
                zbus::zvariant::ObjectPath::try_from(value["track"].as_str().unwrap_or(""))?;
            proxy.call::<_, _, ()>(
                "SetPosition",
                &(track, value["position"].as_i64().unwrap_or(0)),
            )?;
        }
        _ => return Err("unknown MPRIS property".into()),
    }
    Ok(())
}
pub fn position(bus: &str) -> Option<i64> {
    let conn = zbus::blocking::Connection::session().ok()?;
    zbus::blocking::Proxy::new(&conn, bus, PATH, IFACE)
        .ok()?
        .get_property("Position")
        .ok()
}
pub fn artwork(url: &str) -> io::Result<image::DynamicImage> {
    let mut cmd = if url.starts_with("https://") || url.starts_with("http://") {
        let mut c = Command::new("curl");
        c.args([
            "-fsSL",
            "--proto",
            "=https,http",
            "--proto-redir",
            "=https,http",
            "--max-time",
            "3",
            "--max-filesize",
            "8388608",
            "--",
            url,
        ]);
        c
    } else if url.starts_with("file:///") {
        let mut c = Command::new("gio");
        c.args(["cat", url]);
        c
    } else {
        return crate::clipboard::load_image(&PathBuf::from(url), 240);
    };
    let mut c = crate::ephemeral(&mut cmd).stdout(Stdio::piped()).spawn()?;
    let mut bytes = Vec::new();
    c.stdout
        .take()
        .unwrap()
        .take((8 << 20) + 1)
        .read_to_end(&mut bytes)?;
    if !c.wait()?.success() || bytes.len() > 8 << 20 {
        return Err(io::Error::other("artwork unavailable"));
    }
    crate::clipboard::image_bytes(&bytes, 240)
}

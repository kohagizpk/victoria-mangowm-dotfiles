use crate::{Action, Cell, Kind, Model, Rows, Slider};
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
fn clock(us: i64) -> String {
    format!("{}:{:02}", us / 60_000_000, us / 1_000_000 % 60)
}
pub fn rows(m: &Model, r: &mut Rows, mini: bool) {
    let Some(p) = player(m) else {
        if !mini {
            r.info("No active player");
        }
        return;
    };
    let bus = p["bus"].as_str().unwrap_or("");
    let title = p["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown track");
    let artist = p["artist"].as_str().unwrap_or("").to_owned();
    let playing = p["status"] == "Playing";
    let btn = |glyph: &str, op: &str, filled: bool| {
        Cell::button(
            glyph,
            Action::Rpc("media.action", json!({"player":bus,"action":op}), false),
        )
        .kind(Kind::Play(filled))
        .fixed(if filled { 40. } else { 34. })
    };
    let toggle = if playing { "\u{f03e4}" } else { "\u{f040a}" };
    if mini {
        r.push(vec![
            Cell::label(title).kind(Kind::Media(artist)),
            btn("\u{f04ae}", "previous", false),
            btn(toggle, "play-pause", true),
            btn("\u{f04ad}", "next", false),
        ]);
        return;
    }
    let players: Vec<&Value> = m.data["media"]["players"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    if players.len() > 1 {
        r.push(
            players
                .iter()
                .map(|entry| {
                    let name = entry["bus"].as_str().unwrap_or("");
                    let label = entry["identity"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(name);
                    Cell::button(label, Action::View(name.into()))
                        .kind(Kind::Tab)
                        .active(name == bus)
                })
                .collect(),
        );
    }
    let mut cover = Cell::label("").kind(Kind::Cover);
    cover.image = m
        .art
        .as_ref()
        .filter(|(key, _)| p["art_url"] == key.as_str())
        .map(|(_, p)| p.clone());
    r.push(vec![cover]);
    r.push(vec![Cell::label(title).kind(Kind::Track(artist))]);
    let length = p["length"].as_i64().unwrap_or(0);
    if length > 0 {
        let pos = m
            .position
            .unwrap_or_else(|| p["position"].as_i64().unwrap_or(0));
        r.push(vec![Cell::slider(
            clock(pos),
            pos as f64 / length as f64,
            Slider::Seek(bus.into(), p["track"].as_str().unwrap_or("").into(), length),
        )
        .kind(Kind::Volume {
            sub: String::new(),
            value: clock(length),
        })]);
    }
    let shuffle = p["shuffle"] == true;
    let loop_status = p["loop_status"].as_str().unwrap_or("None");
    r.push(vec![
        Cell::icon(
            "\u{f049d}",
            Action::Media(bus.into(), "Shuffle", json!(!shuffle)),
        )
        .active(shuffle),
        btn("\u{f04ae}", "previous", false),
        btn(toggle, "play-pause", true),
        btn("\u{f04ad}", "next", false),
        Cell::icon(
            if loop_status == "Track" {
                "\u{f0458}"
            } else {
                "\u{f0456}"
            },
            Action::Media(
                bus.into(),
                "LoopStatus",
                json!(match loop_status {
                    "Playlist" => "Track",
                    "Track" => "None",
                    _ => "Playlist",
                }),
            ),
        )
        .active(loop_status != "None"),
    ]);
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

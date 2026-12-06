use crate::{Action, Cell, Kind, Model, Rows, Slider};
use serde_json::{json, Value};
use std::{
    io,
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
};
/// Icon key of the player: its `DesktopEntry`, else its identity or bus
/// name ("org.mpris.MediaPlayer2.spotify" → "spotify").
pub fn player_icon(p: &Value) -> Option<String> {
    let entry = p["desktop_entry"].as_str().unwrap_or("").trim();
    let entry = entry.strip_suffix(".desktop").unwrap_or(entry);
    let name = if !entry.is_empty() {
        entry.to_owned()
    } else {
        let bus = p["bus"].as_str().unwrap_or("");
        let short = bus
            .strip_prefix("org.mpris.MediaPlayer2.")
            .unwrap_or(bus)
            .split('.')
            .next()
            .unwrap_or("");
        let id = p["identity"].as_str().unwrap_or("");
        if short.is_empty() { id } else { short }.to_lowercase()
    };
    crate::icons::clean(&name).map(|n| crate::icons::key(&n))
}
/// `file:///path%20with%20spaces` → `/path with spaces`.
pub fn file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    use std::os::unix::ffi::OsStringExt;
    let path = PathBuf::from(std::ffi::OsString::from_vec(out));
    (!path
        .components()
        .any(|c| c == std::path::Component::ParentDir))
    .then_some(path)
}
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
        let mut info = Cell::label(title).kind(Kind::Media(artist));
        info.image = player_icon(p);
        r.push(vec![
            info,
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
                        .kind(Kind::Pill)
                        .active(name == bus)
                })
                .collect(),
        );
    }
    // Compact card: square artwork beside the title, the artist and the
    // icon of the app that plays it.
    let icon = player_icon(p);
    let mut cover = Cell::label("").kind(Kind::Cover).fixed(64.);
    cover.image = m
        .art
        .as_ref()
        .filter(|(key, _)| p["art_url"] == key.as_str())
        .map(|(_, p)| p.clone())
        .or_else(|| icon.clone());
    let mut track = Cell::label(title).kind(Kind::Track(artist));
    track.image = icon;
    r.push(vec![cover, track]);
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
        .kind(Kind::Seek(clock(length)))]);
    }
    // Transport: five evenly spread controls, play/pause larger in the middle.
    let wide = |c: Cell| Cell { width: None, ..c };
    let shuffle = p["shuffle"] == true;
    let loop_status = p["loop_status"].as_str().unwrap_or("None");
    r.push(vec![
        wide(
            Cell::icon(
                "\u{f049d}",
                Action::Media(bus.into(), "Shuffle", json!(!shuffle)),
            )
            .active(shuffle),
        ),
        wide(btn("\u{f04ae}", "previous", false)),
        wide(btn(toggle, "play-pause", true)),
        wide(btn("\u{f04ad}", "next", false)),
        wide(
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
        ),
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
    } else if url.starts_with("file://") {
        // Read local covers directly: no `gio` process.
        let path = file_url_path(url).ok_or_else(|| io::Error::other("bad file URL"))?;
        return crate::clipboard::load_image(&path, 240);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_urls_are_percent_decoded() {
        assert_eq!(
            file_url_path("file:///home/u/Music/A%20B/cover%C3%A9.jpg").unwrap(),
            PathBuf::from("/home/u/Music/A B/coveré.jpg")
        );
        assert_eq!(
            file_url_path("file://localhost/tmp/x.png").unwrap(),
            PathBuf::from("/tmp/x.png")
        );
        assert!(file_url_path("file:///tmp/../etc/passwd").is_none());
        assert!(file_url_path("file:///bad%zz").is_none());
        assert!(file_url_path("https://x").is_none());
    }

    #[test]
    fn player_icon_from_desktop_entry_or_bus() {
        let p = json!({"desktop_entry":"spotify","bus":"org.mpris.MediaPlayer2.spotify"});
        assert_eq!(player_icon(&p).as_deref(), Some("icon:spotify"));
        let p = json!({"desktop_entry":"","bus":"org.mpris.MediaPlayer2.firefox.instance_1_42","identity":"Mozilla Firefox"});
        assert_eq!(player_icon(&p).as_deref(), Some("icon:firefox"));
    }
}

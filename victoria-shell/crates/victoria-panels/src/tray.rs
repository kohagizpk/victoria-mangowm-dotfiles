use crate::{Action, Cell, Kind, Model, Rows};
use serde_json::{json, Value};
pub fn item(m: &Model) -> Option<&Value> {
    m.data["tray"]
        .as_array()?
        .iter()
        .find(|i| i["id"] == m.view)
}
pub fn args(m: &Model, id: i32, event: &str) -> Option<Value> {
    let i = item(m)?;
    Some(json!({"service":i["service"],"path":i["menu"],"item":id,"event":event}))
}
pub fn rows(m: &Model, r: &mut Rows) {
    if item(m).is_none() {
        for i in m.data["tray"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["menu"].is_string())
        {
            r.push(vec![Cell::button(
                i["title"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or(i["service"].as_str())
                    .unwrap_or("Item"),
                Action::TrayOpen(i["id"].as_str().unwrap_or("").into()),
            )
            .kind(Kind::Item {
                icon: "\u{f05af}".into(),
                sub: String::new(),
            })]);
        }
        if r.is_empty() {
            r.info("No tray menus available");
        }
        return;
    }
    let Some((_, node)) = m.menu.last() else {
        r.info("Loading menu…");
        return;
    };
    if m.menu.len() > 1 {
        r.push(vec![Cell::button("Back", Action::Back)
            .kind(Kind::Chip("\u{f0141}".into()))
            .fixed(96.)]);
    }
    for child in node["children"].as_array().into_iter().flatten() {
        let props = &child["props"];
        if props["visible"] == false {
            continue;
        }
        if props["type"] == "separator" {
            r.push(vec![Cell::label("").kind(Kind::Section)]);
            continue;
        }
        let id = child["id"].as_i64().unwrap_or(0) as i32;
        let sub = props["children-display"] == "submenu"
            || child["children"].as_array().is_some_and(|v| !v.is_empty());
        let toggled = props["toggle-state"] == 1;
        let icon = match props["toggle-type"].as_str() {
            Some("checkmark") if toggled => "\u{f012c}",
            Some("radio") if toggled => "\u{f043e}",
            Some("checkmark" | "radio") => "\u{f0130}",
            _ if sub => "\u{f0142}",
            _ => "",
        };
        let name = props["label"]
            .as_str()
            .unwrap_or("")
            .replace("__", "\0")
            .replace('_', "")
            .replace('\0', "_");
        let mut cell = if props["enabled"] == false {
            Cell::label(name)
        } else {
            Cell::button(name, Action::Menu(id, sub))
        }
        .kind(Kind::Item {
            icon: icon.into(),
            sub: String::new(),
        })
        .active(toggled && icon != "\u{f0142}");
        cell.image = m.menu_icons.get(&id).cloned();
        r.push(vec![cell]);
    }
}

type IconLoader = Box<dyn FnOnce() -> std::io::Result<image::DynamicImage> + Send>;
pub fn icon(props: &Value) -> Option<IconLoader> {
    if let Some(data) = props["icon-data"]
        .as_array()
        .filter(|d| !d.is_empty() && d.len() <= 32768)
    {
        let bytes: Vec<_> = data
            .iter()
            .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect();
        return Some(Box::new(move || crate::clipboard::image_bytes(&bytes, 32)));
    }
    let name = props["icon-name"].as_str()?.to_owned();
    if !name
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    {
        return None;
    }
    Some(Box::new(move || {
        for theme in ["hicolor", "Adwaita"] {
            for context in ["actions", "apps", "status", "devices"] {
                for size in [24, 32, 48] {
                    let p = format!("/usr/share/icons/{theme}/{size}x{size}/{context}/{name}.png");
                    if let Ok(img) = crate::clipboard::load_image(std::path::Path::new(&p), 32) {
                        return Ok(img);
                    }
                }
            }
        }
        crate::clipboard::load_image(
            &std::path::Path::new("/usr/share/pixmaps").join(format!("{name}.png")),
            32,
        )
    }))
}
pub fn watch(item: &Value, tx: crate::Sender) -> Option<tokio::sync::oneshot::Sender<()>> {
    use futures_lite::StreamExt;
    let bus = item["service"].as_str()?.to_owned();
    let path = item["menu"].as_str()?.to_owned();
    let (cancel, stop) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async {
            let task = async {
                let conn = zbus::Connection::session().await?;
                let p =
                    zbus::Proxy::new(&conn, bus.as_str(), path.as_str(), "com.canonical.dbusmenu")
                        .await?;
                let mut signals = p.receive_all_signals().await?;
                while signals.next().await.is_some() {
                    if tx.send(crate::Update::MenuChanged(bus.clone())).is_err() {
                        break;
                    }
                }
                Ok::<(), zbus::Error>(())
            };
            tokio::select! {_=task=>{},_=stop=>{}}
        });
    });
    Some(cancel)
}

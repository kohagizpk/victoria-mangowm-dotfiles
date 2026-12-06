use crate::Model;
use crate::{Action, Cell, Kind, Rows, Slider};
use serde_json::{json, Value};

pub fn volume(label: &str, target: &'static str, id: Value, value: f64) -> Cell {
    Cell::slider(label.into(), value, Slider::Volume(target, id)).kind(Kind::Volume {
        sub: String::new(),
        value: format!("{:.0}%", value * 100.),
    })
}
/// Badge (mute) + slider row of one device or stream.
fn row(name: &str, sub: &str, target: &'static str, d: &Value, icons: (&str, &str)) -> Vec<Cell> {
    let muted = d["mute"] == true;
    let v = d["volume"].as_f64().unwrap_or(0.);
    vec![
        Cell::button(
            if muted { icons.1 } else { icons.0 },
            Action::Rpc(
                "audio.mute",
                json!({"target":target,"id":d["index"],"on":!muted}),
                false,
            ),
        )
        .kind(Kind::Badge(String::new()))
        .fixed(40.)
        .active(muted),
        volume(name, target, d["index"].clone(), v).kind(Kind::Volume {
            sub: sub.into(),
            value: if muted {
                "Muted".into()
            } else {
                format!("{:.0}%", v * 100.)
            },
        }),
    ]
}
pub fn rows(m: &Model, r: &mut Rows) {
    let mic = m.view == "source";
    r.push(vec![
        Cell::button("Output", Action::View("sink".into()))
            .kind(Kind::Tab)
            .active(!mic),
        Cell::button("Microphone", Action::View("source".into()))
            .kind(Kind::Tab)
            .active(mic),
    ]);
    let audio = &m.data["audio"];
    let (dev, streams, target, stream, icons) = if mic {
        (
            "sources",
            "source_outputs",
            "source",
            "source-output",
            ("\u{f036c}", "\u{f036d}"),
        )
    } else {
        (
            "sinks",
            "sink_inputs",
            "sink",
            "sink-input",
            ("\u{f057e}", "\u{f075f}"),
        )
    };
    r.section("Devices");
    let mut count = 0;
    for d in audio[dev].as_array().into_iter().flatten() {
        if d["monitor"] == true || d["name"].as_str().unwrap_or("").ends_with(".monitor") {
            continue;
        }
        count += 1;
        let desc = d["description"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or(d["name"].as_str())
            .unwrap_or("Device");
        let default = d["default"] == true;
        r.push(vec![Cell::button(
            desc,
            Action::Rpc(
                "audio.default",
                json!({"target":target,"id":d["index"]}),
                false,
            ),
        )
        .kind(Kind::Item {
            icon: icons.0.into(),
            sub: if default {
                "Default".into()
            } else {
                "Set as default".into()
            },
        })
        .active(default)]);
        r.push(row(
            "Volume",
            if mic { "Input level" } else { "Output level" },
            target,
            d,
            icons,
        ));
    }
    if count == 0 {
        r.info("No devices available");
    }
    r.section("Applications");
    if audio[streams].as_array().map_or(true, Vec::is_empty) {
        r.info("No active streams");
    }
    for s in audio[streams].as_array().into_iter().flatten() {
        let name = s["app"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or(s["name"].as_str())
            .unwrap_or("Stream");
        let sub = s["name"].as_str().filter(|n| *n != name).unwrap_or("");
        r.push(row(name, sub, stream, s, ("\u{f0388}", "\u{f075f}")));
    }
}

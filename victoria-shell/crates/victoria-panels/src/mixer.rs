use crate::{Action, Cell, Model, Rows, Slider};
use serde_json::{json, Value};

pub fn volume(label: &str, target: &'static str, id: Value, value: f64) -> Cell {
    Cell::slider(
        format!("{label}   {:.0}%", value * 100.),
        value,
        Slider::Volume(target, id),
    )
}
pub fn rows(m: &Model, r: &mut Rows) {
    let mic = m.view == "source";
    r.push(vec![
        Cell::button("Output", Action::View("sink".into())).active(!mic),
        Cell::button("Microphone", Action::View("source".into())).active(mic),
    ]);
    let audio = &m.data["audio"];
    let (dev, streams, target, stream) = if mic {
        ("sources", "source_outputs", "source", "source-output")
    } else {
        ("sinks", "sink_inputs", "sink", "sink-input")
    };
    r.info("Devices");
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
        r.push(vec![Cell::button(
            desc,
            Action::Rpc(
                "audio.default",
                json!({"target":target,"id":d["index"]}),
                false,
            ),
        )
        .active(d["default"] == true)]);
        r.push(vec![
            volume(
                "Volume",
                target,
                d["index"].clone(),
                d["volume"].as_f64().unwrap_or(0.),
            ),
            mute(target, d),
        ]);
    }
    if count == 0 {
        r.info("No devices available");
    }
    r.info("Applications");
    if audio[streams].as_array().map_or(true, Vec::is_empty) {
        r.info("No active streams");
    }
    for s in audio[streams].as_array().into_iter().flatten() {
        let name = s["app"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or(s["name"].as_str())
            .unwrap_or("Stream");
        r.push(vec![
            volume(
                name,
                stream,
                s["index"].clone(),
                s["volume"].as_f64().unwrap_or(0.),
            ),
            mute(stream, s),
        ]);
    }
}
fn mute(target: &str, d: &Value) -> Cell {
    let on = d["mute"] == true;
    Cell::button(
        if on { "Unmute" } else { "Mute" },
        Action::Rpc(
            "audio.mute",
            json!({"target":target,"id":d["index"],"on":!on}),
            false,
        ),
    )
    .active(on)
}

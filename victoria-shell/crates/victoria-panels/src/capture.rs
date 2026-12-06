use crate::{Action, Cell, Model, Rows};
use serde_json::json;

pub fn rows(m: &Model, r: &mut Rows) {
    let recording = m.data["capture"]["recording"] == true;
    let capture = |label, kind| {
        Cell::button(
            label,
            Action::Rpc("capture.action", json!({"kind":kind}), true),
        )
    };
    r.info("Capture");
    r.push(vec![
        capture("Region", "region"),
        capture("Window", "window"),
        capture("Screen", "screen"),
    ]);
    r.push(vec![
        capture("Annotate", "annotate"),
        if recording {
            capture("Stop recording", "record-stop")
        } else {
            capture("Record", "record-start")
        },
    ]);
    r.info("Session");
    r.push(vec![
        Cell::button("Screens off", Action::Script("screen-off")),
        Cell::button(
            "Suspend",
            Action::Rpc("session.action", json!({"action":"suspend"}), true),
        ),
    ]);
    r.push(vec![
        Cell::button(
            m.confirm_label("Restart"),
            Action::Power("Restart", "reboot"),
        ),
        Cell::button(
            m.confirm_label("Shut down"),
            Action::Power("Shut down", "poweroff"),
        ),
    ]);
}

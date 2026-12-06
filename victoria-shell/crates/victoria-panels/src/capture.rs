use crate::{Action, Cell, Model, Rows};
use serde_json::json;
pub fn rows(m: &Model, r: &mut Rows) {
    let recording = m.data["capture"]["recording"] == true;
    let capture = |icon, label, kind| {
        Cell::square(
            icon,
            label,
            Action::Rpc("capture.action", json!({"kind":kind}), true),
        )
    };
    r.section("Capture");
    r.push(vec![
        capture("\u{f0489}", "Region", "region"),
        capture("\u{f05af}", "Window", "window"),
        capture("\u{f0379}", "Screen", "screen"),
        capture("\u{f03eb}", "Annotate", "annotate"),
        if recording {
            capture("\u{f04db}", "Stop", "record-stop").active(true)
        } else {
            capture("\u{f044a}", "Record", "record-start")
        },
    ]);
    r.section("Quick actions");
    r.push(vec![
        Cell::square("\u{f0e09}", "Wallpaper", Action::Script("wallpaper")),
        Cell::square("\u{f049d}", "Shuffle", Action::Spawn("wallpaper-random.sh")),
        Cell::square("\u{f014c}", "Clipboard", Action::Script("clipboard")),
        Cell::square("\u{f003b}", "Apps", Action::Script("launcher")),
    ]);
    r.section("Session");
    r.push(vec![
        Cell::square("\u{f0379}", "Screens off", Action::Script("screen-off")),
        Cell::square(
            "\u{f04b2}",
            "Suspend",
            Action::Rpc("session.action", json!({"action":"suspend"}), true),
        ),
        Cell::square(
            "\u{f0709}",
            m.confirm_label("Restart"),
            Action::Power("Restart", "reboot"),
        ),
        Cell::square(
            "\u{f0425}",
            m.confirm_label("Shut down"),
            Action::Power("Shut down", "poweroff"),
        ),
    ]);
}

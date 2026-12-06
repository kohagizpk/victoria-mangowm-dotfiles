//! Widgets, painting and the Wayland surface of victoria-settings.
//!
//! Every frame the app state is turned into a flat list of widgets; only
//! widgets that changed since the last commit are damaged and repainted
//! (two SHM buffers, fractional scale through the viewport, as in the panels).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use sctk::reexports::client::{Dispatch, Proxy};
use sctk::reexports::protocols::wp::presentation_time::client::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::{self, WpPresentationFeedback},
};
use sctk::reexports::{
    calloop::{
        channel::{Channel, Event},
        EventLoop,
    },
    calloop_wayland_source::WaylandSource,
    client::{
        globals::registry_queue_init,
        protocol::{
            wl_keyboard::WlKeyboard,
            wl_output::{Transform, WlOutput},
            wl_pointer::WlPointer,
            wl_seat::WlSeat,
            wl_surface::WlSurface,
        },
        Connection, QueueHandle,
    },
};
use sctk::{
    compositor::{CompositorHandler, CompositorState},
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{Shm, ShmHandler},
};
use smithay_client_toolkit as sctk;
use tiny_skia::{Color, Pixmap};
use victoria_common::config::{Module, SeparatorStyle, Zone};
use victoria_common::layout::{elide, RectF, Region};
use victoria_ui::{
    input::{Button, ScrollAccumulator},
    palette::{Palette, Rgb},
    shm::{Canvas, RenderOutcome, ShmCanvas},
    surface::{ScaleGlobals, ScaleHandler, SurfaceScale},
    text::TextRenderer,
};

use crate::builder::{self, Op};
use crate::editor::{Kind, Tab, Val, F};
use crate::{Act, App, AvatarOp, Confirm, Options, Result, Text, Update, Wall};

pub const WALL_COLS: usize = 4;
const SIDE: f64 = 208.0;
const HEADER: f64 = 56.0;
const FOOTER: f64 = 60.0;
const ROW: f64 = 34.0;

#[derive(Debug, Clone, PartialEq)]
pub enum K {
    Panel,
    Card,
    Scrim,
    Title,
    Heading,
    Text,
    Muted,
    Warn,
    Error,
    Check(bool),
    Button {
        primary: bool,
        enabled: bool,
    },
    Tab {
        active: bool,
        dirty: bool,
    },
    Toggle(bool),
    Stepper,
    Choice,
    Field {
        editing: bool,
        invalid: bool,
    },
    Chip {
        enabled: bool,
        reorder: bool,
    },
    Insert,
    Catalog {
        desc: String,
        warn: Option<String>,
    },
    Preview(builder::Preview),
    Thumb {
        key: String,
        loaded: bool,
        selected: bool,
    },
    /// Round profile picture (label = initials when there is none).
    Avatar,
    /// Position of the scrolled content.
    Scroll,
}

#[derive(Debug, Clone, PartialEq)]
pub struct W {
    pub rect: RectF,
    pub kind: K,
    pub label: String,
    pub key: String,
    pub act: Act,
    pub focusable: bool,
    pub focused: bool,
    /// Drawn above everything and the only target while an overlay is open.
    pub modal: bool,
}

fn w(rect: RectF, kind: K, label: impl Into<String>) -> W {
    W {
        rect,
        kind,
        label: label.into(),
        key: String::new(),
        act: Act::None,
        focusable: false,
        focused: false,
        modal: false,
    }
}

fn ctl(rect: RectF, kind: K, label: impl Into<String>, key: impl Into<String>, act: Act) -> W {
    W {
        key: key.into(),
        act,
        focusable: true,
        ..w(rect, kind, label)
    }
}

/// Content builder: virtual coordinates, scrolled and culled afterwards.
struct Col {
    x: f64,
    y: f64,
    cw: f64,
    out: Vec<W>,
}

impl Col {
    fn push(&mut self, item: W) {
        self.out.push(item);
    }
    fn line(&mut self, kind: K, text: impl Into<String>, h: f64) {
        let r = RectF::new(self.x, self.y, self.cw, h);
        self.push(w(r, kind, text));
        self.y += h + 4.0;
    }
    fn gap(&mut self, h: f64) {
        self.y += h;
    }
    fn buttons(&mut self, items: Vec<(String, String, Act, bool, bool)>) {
        let mut x = self.x;
        for (label, key, act, primary, enabled) in items {
            let width = (label.chars().count() as f64 * 8.4 + 28.0).max(84.0);
            self.push(ctl(
                RectF::new(x, self.y, width, 32.0),
                K::Button { primary, enabled },
                label,
                key,
                if enabled { act } else { Act::None },
            ));
            x += width + 8.0;
        }
        self.y += 40.0;
    }
}

fn field_key(f: F) -> String {
    format!("f:{}", f.key())
}

fn field_row(c: &mut Col, app: &App, f: F) {
    let d = &app.ed.draft;
    let edited = f.get(&app.ed.base) != f.get(d);
    let label = if edited {
        format!("{} •", f.label())
    } else {
        f.label().to_owned()
    };
    c.push(w(
        RectF::new(c.x, c.y, c.cw * 0.5 - 8.0, ROW - 2.0),
        K::Text,
        label,
    ));
    let cx = c.x + c.cw * 0.5;
    let cwid = (c.cw * 0.5).min(300.0);
    let r = RectF::new(cx, c.y, cwid, ROW - 2.0);
    let v = f.get(d);
    let invalid = app.ed.diagnostics.iter().any(|(p, _)| p.ends_with(f.key()))
        || crate::editor::check(d).iter().any(|(k, _)| k == f.key());
    let item = match (f.kind(), &v) {
        (Kind::Bool, Val::Bool(b)) => {
            ctl(r, K::Toggle(*b), v.display(), field_key(f), Act::Field(f))
        }
        (Kind::Int { .. } | Kind::Opacity, _) => {
            ctl(r, K::Stepper, v.display(), field_key(f), Act::Field(f))
        }
        (Kind::Choice(_) | Kind::Keyboard { .. }, _) => {
            ctl(r, K::Choice, v.display(), field_key(f), Act::Field(f))
        }
        (Kind::Text { .. }, _) => ctl(
            r,
            K::Field {
                editing: app.editing == Some(Text::Field(f)),
                invalid,
            },
            v.display(),
            field_key(f),
            Act::Field(f),
        ),
        _ => w(r, K::Muted, v.display()),
    };
    c.push(item);
    c.y += ROW + 4.0;
    if let Some(key) = app.ed.shadowed(f) {
        c.line(
            K::Warn,
            format!("\u{f071}  local/custom.conf sets {key}; that line overrides this control"),
            20.0,
        );
    }
    for (p, m) in app
        .ed
        .diagnostics
        .iter()
        .filter(|(p, _)| p.ends_with(f.key()))
    {
        c.line(K::Error, format!("{p}: {m}"), 20.0);
    }
    for (k, m) in crate::editor::check(d) {
        if k == f.key() {
            c.line(K::Error, m, 20.0);
        }
    }
}

fn fields(c: &mut Col, app: &App, tab: Tab) {
    for f in F::ALL.iter().filter(|f| f.tab() == tab) {
        field_row(c, app, *f);
    }
}

fn zone_name(z: Zone) -> &'static str {
    match z {
        Zone::Left => "Left",
        Zone::Center => "Center",
        Zone::Right => "Right",
    }
}

fn chip_label(c: &victoria_common::config::Chip) -> String {
    let mut s = format!("{}  {}", builder::icon(c.module), builder::title(c.module));
    if c.id != c.module.as_str().replace('_', "-") {
        if let Some(n) = c.id.rsplit('-').next().filter(|n| n.parse::<u32>().is_ok()) {
            s.push_str(&format!(" #{n}"));
        } else {
            s.push_str(&format!(" · {}", c.id));
        }
    }
    if !c.enabled {
        s.push_str("  (off)");
    }
    s
}

fn bar_tab(c: &mut Col, app: &App, measure: &mut dyn FnMut(&str) -> f64) {
    let s = &app.ed.draft.settings;
    let sel = app.b.selected.as_deref();
    let p = builder::preview(s, sel, c.cw, |t| measure(t));
    let hidden = p.hidden;
    c.push(w(RectF::new(c.x, c.y, c.cw, 38.0), K::Preview(p), ""));
    c.y += 44.0;
    c.line(
        K::Muted,
        if hidden > 0 {
            format!("Live preview · {hidden} chip(s) do not fit and go to the overflow menu")
        } else {
            "Live preview of the draft (Apply to update the bar)".into()
        },
        18.0,
    );
    c.gap(4.0);
    c.buttons(vec![
        (
            "+  Add module…".into(),
            "bar:add".into(),
            Act::Bar(Op::OpenCatalog),
            false,
            true,
        ),
        (
            "Restore preset".into(),
            "bar:preset".into(),
            Act::Bar(Op::Preset),
            false,
            true,
        ),
    ]);
    field_row(c, app, F::EnableMpris);
    c.gap(4.0);
    // Three zones side by side.
    let gap = 10.0;
    let col_w = (c.cw - 2.0 * gap) / 3.0;
    let order = builder::ordered(&s.bar_layout);
    let rows = Zone::ALL
        .iter()
        .map(|z| s.bar_layout.zone(*z).len())
        .max()
        .unwrap_or(0)
        .max(1);
    let top = c.y;
    let height = 36.0 + rows as f64 * 32.0 + 6.0;
    let drop = app.b.drag.as_ref().and_then(|d| d.1);
    for (zi, z) in Zone::ALL.into_iter().enumerate() {
        let x = c.x + zi as f64 * (col_w + gap);
        let mut card = w(RectF::new(x, top, col_w, height), K::Card, "");
        card.key = format!("zone:{}", z.as_str());
        c.push(card);
        let n = s.bar_layout.zone(z).len();
        c.push(w(
            RectF::new(x + 10.0, top + 6.0, col_w - 20.0, 24.0),
            K::Heading,
            format!("{} · {n}", zone_name(z)),
        ));
        for (i, chip) in s.bar_layout.zone(z).iter().enumerate() {
            let gi = order
                .iter()
                .position(|(oz, oi, _)| *oz == z && *oi == i)
                .unwrap_or(0);
            let r = RectF::new(x + 6.0, top + 34.0 + i as f64 * 32.0, col_w - 12.0, 28.0);
            let reorder = app.b.reorder.as_ref().is_some_and(|r| r.id == chip.id);
            c.push(ctl(
                r,
                K::Chip {
                    enabled: chip.enabled,
                    reorder,
                },
                chip_label(chip),
                format!("chip:{}", chip.id),
                Act::Bar(Op::Select(gi)),
            ));
        }
        if let Some((dz, di)) = drop {
            if dz == z {
                let y = top + 32.0 + di as f64 * 32.0;
                c.push(w(RectF::new(x + 6.0, y, col_w - 12.0, 3.0), K::Insert, ""));
            }
        }
    }
    c.y = top + height + 12.0;
    // The selected chip.
    if let Some(chip) = sel.and_then(|id| builder::chip(&s.bar_layout, id)) {
        let (zone, idx) = builder::find(&s.bar_layout, &chip.id).unwrap_or((Zone::Left, 0));
        c.line(
            K::Heading,
            format!(
                "{} · {} zone, position {}",
                builder::title(chip.module),
                zone_name(zone),
                idx + 1
            ),
            24.0,
        );
        c.line(K::Muted, builder::describe(chip.module), 18.0);
        if let Some(warn) = builder::hardware_warning(chip.module, std::path::Path::new("/")) {
            c.line(K::Warn, format!("\u{f071}  {warn}"), 18.0);
        }
        let reordering = app.b.reorder.is_some();
        c.buttons(vec![
            (
                "↑  Move up".into(),
                "chip-up".into(),
                Act::Bar(Op::Up),
                false,
                true,
            ),
            (
                "↓  Move down".into(),
                "chip-down".into(),
                Act::Bar(Op::Down),
                false,
                true,
            ),
            (
                if reordering {
                    "Done reordering".into()
                } else {
                    "Reorder (Space)".into()
                },
                "chip-reorder".into(),
                Act::Bar(Op::Reorder),
                reordering,
                true,
            ),
        ]);
        c.buttons(
            Zone::ALL
                .into_iter()
                .map(|z| {
                    (
                        format!("Move to {}", zone_name(z)),
                        format!("chip-to-{}", z.as_str()),
                        Act::Bar(Op::ToZone(z)),
                        false,
                        z != zone,
                    )
                })
                .collect(),
        );
        c.buttons(vec![
            (
                if chip.enabled {
                    "Disable".into()
                } else {
                    "Enable".into()
                },
                "chip-toggle".into(),
                Act::Bar(Op::Toggle),
                false,
                true,
            ),
            (
                "Remove".into(),
                "chip-remove".into(),
                Act::Bar(Op::Remove),
                false,
                true,
            ),
        ]);
        let opt_row = |c: &mut Col, label: &str, kind: K, value: String, key: &str, act: Act| {
            c.push(w(
                RectF::new(c.x, c.y, c.cw * 0.5 - 8.0, ROW - 2.0),
                K::Text,
                label,
            ));
            let r = RectF::new(c.x + c.cw * 0.5, c.y, (c.cw * 0.5).min(300.0), ROW - 2.0);
            c.push(ctl(r, kind, value, key, act));
            c.y += ROW + 4.0;
        };
        if chip.module == Module::Separator {
            let style = match chip.options.style.unwrap_or(SeparatorStyle::Line) {
                SeparatorStyle::Line => "line",
                SeparatorStyle::Space => "space",
            };
            opt_row(
                c,
                "Style",
                K::Choice,
                style.into(),
                "opt:style",
                Act::Bar(Op::Style),
            );
            opt_row(
                c,
                "Width",
                K::Stepper,
                format!("{} px", chip.options.width.unwrap_or(9)),
                "opt:width",
                Act::Bar(Op::Width(1)),
            );
        } else {
            let tip = chip.options.tooltip.unwrap_or(true);
            opt_row(
                c,
                "Tooltip",
                K::Toggle(tip),
                if tip { "On".into() } else { "Off".into() },
                "opt:tooltip",
                Act::Bar(Op::Tooltip),
            );
        }
        if let Some(ms) = chip.interval_ms() {
            let text = if ms >= 60_000 {
                format!("{} min", ms / 60_000)
            } else {
                format!("{:.1} s", ms as f64 / 1000.0)
            };
            opt_row(
                c,
                "Refresh every",
                K::Stepper,
                text,
                "opt:interval",
                Act::Bar(Op::Interval(1)),
            );
        }
        if let Some(names) = chip.module.placeholders() {
            let fmt = chip.options.format.clone().unwrap_or_default();
            let err = builder::check_format(chip.module, &fmt)
                .err()
                .filter(|_| !fmt.is_empty());
            opt_row(
                c,
                "Text format",
                K::Field {
                    editing: app.editing == Some(Text::Format),
                    invalid: err.is_some(),
                },
                if fmt.is_empty() && app.editing != Some(Text::Format) {
                    "default".into()
                } else {
                    fmt
                },
                "opt:format",
                Act::Edit(Text::Format),
            );
            c.line(
                K::Muted,
                format!(
                    "Placeholders: {}",
                    names
                        .iter()
                        .map(|n| format!("{{{n}}}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
                18.0,
            );
            if let Some(e) = err {
                c.line(K::Error, e, 18.0);
            }
        }
    } else {
        c.line(
            K::Muted,
            "Select a chip (Tab, or click) to move, disable, remove or configure it. Drag chips between zones.",
            18.0,
        );
    }
    c.gap(8.0);
    c.line(K::Heading, "Clock and bar", 24.0);
    for f in [
        F::BarPosition,
        F::BarMargin,
        F::Clock24h,
        F::ClockSeconds,
        F::DateFormat,
    ] {
        field_row(c, app, f);
    }
}

fn content(app: &App, c: &mut Col, measure: &mut dyn FnMut(&str) -> f64) {
    let ed = &app.ed;
    if ed.read_only {
        c.line(
            K::Warn,
            "\u{f071}  settings.json was written by a newer Victoria: read-only",
            20.0,
        );
    }
    if !ed.conflicts.is_empty() {
        c.line(
            K::Warn,
            "\u{f071}  Changed elsewhere while you edited. Your values were kept:",
            20.0,
        );
        for k in &ed.conflicts {
            c.line(
                K::Warn,
                format!("     {}: yours {} · saved {}", k.field, k.mine, k.theirs),
                20.0,
            );
        }
        c.gap(6.0);
    }
    for (p, m) in ed
        .diagnostics
        .iter()
        .filter(|(p, _)| !F::ALL.iter().any(|f| p.ends_with(f.key())))
    {
        c.line(K::Error, format!("{p}: {m}"), 20.0);
    }
    match app.tab {
        Tab::Profile => {
            // Picture, name and the picture buttons.
            let side = 96.0;
            let name = app.ed.draft.profile.trim().to_owned();
            let initials: String = name
                .split_whitespace()
                .filter_map(|p| p.chars().next())
                .take(2)
                .collect::<String>()
                .to_uppercase();
            let top = c.y;
            c.push(w(RectF::new(c.x, top, side, side), K::Avatar, initials));
            let left = c.x;
            let bx = c.x + side + 20.0;
            c.push(w(
                RectF::new(bx, top + 6.0, c.cw - side - 20.0, 24.0),
                K::Heading,
                if name.is_empty() {
                    "No name".into()
                } else {
                    name
                },
            ));
            c.x = bx;
            c.y = top + 42.0;
            let has = crate::avatar::exists();
            let mut buttons = vec![(
                if app.picking {
                    "Choosing…".to_owned()
                } else {
                    "Choose picture…".to_owned()
                },
                "avatar-choose".to_owned(),
                Act::Avatar(AvatarOp::Choose),
                true,
                !app.picking,
            )];
            if has {
                buttons.push((
                    "Remove picture".into(),
                    "avatar-remove".into(),
                    Act::Avatar(AvatarOp::Remove),
                    false,
                    !app.picking,
                ));
            }
            c.buttons(buttons);
            c.x = left;
            c.y = top + side + 14.0;
            if !app.avatars.is_empty() {
                c.line(K::Muted, "From ~/Pictures/Avatars", 18.0);
                let (tw, th) = (84.0, 84.0 + 26.0);
                let per = ((c.cw + 10.0) / (tw + 10.0)).floor().max(1.0) as usize;
                for (i, p) in app.avatars.iter().enumerate() {
                    let (col, row) = (i % per, i / per);
                    let key = format!("avatar:{i}");
                    let stem = p
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    c.push(ctl(
                        RectF::new(
                            c.x + col as f64 * (tw + 10.0),
                            c.y + row as f64 * (th + 10.0),
                            tw,
                            th,
                        ),
                        K::Thumb {
                            loaded: app.images.contains_key(&key),
                            key: key.clone(),
                            selected: false,
                        },
                        stem,
                        key,
                        if app.picking {
                            Act::None
                        } else {
                            Act::Avatar(AvatarOp::Gallery(i))
                        },
                    ));
                }
                let rows = app.avatars.len().div_ceil(per);
                c.y += rows as f64 * (th + 10.0) + 4.0;
            }
            fields(c, app, Tab::Profile);
            let login = std::env::var("USER").unwrap_or_default();
            c.line(
                K::Muted,
                format!(
                    "Account: {login} · picture saved as ~/.face (also used by the lock screen)"
                ),
                20.0,
            );
        }
        Tab::Appearance => {
            fields(c, app, Tab::Appearance);
            c.line(K::Muted, "Blur stays off (SceneFX #198 workaround).", 20.0);
        }
        Tab::Bar => bar_tab(c, app, measure),
        Tab::Notifications => {
            fields(c, app, Tab::Notifications);
            c.line(
                K::Muted,
                "Critical notifications still show with do not disturb.",
                20.0,
            );
        }
        Tab::Input => fields(c, app, Tab::Input),
        Tab::Idle => {
            fields(c, app, Tab::Idle);
            c.gap(6.0);
            c.buttons(vec![(
                "Lock now".into(),
                "lock".into(),
                Act::Lock,
                false,
                true,
            )]);
        }
        Tab::Setup => {
            fields(c, app, Tab::Setup);
            c.gap(6.0);
            c.line(
                K::Muted,
                "Monitor arrangement is written to local/monitor.conf by the setup wizard.",
                20.0,
            );
            c.buttons(vec![(
                "Open monitor setup…".into(),
                "legacy-setup".into(),
                Act::LegacySetup,
                false,
                true,
            )]);
        }
        Tab::Shortcuts => {
            if app.shortcuts.is_empty() {
                c.line(K::Muted, "No key bindings found in config.conf.", 20.0);
            }
            for (combo, desc) in &app.shortcuts {
                let r = RectF::new(c.x, c.y, 240.0, 22.0);
                c.push(w(r, K::Text, combo.clone()));
                c.push(w(
                    RectF::new(c.x + 250.0, c.y, c.cw - 250.0, 22.0),
                    K::Muted,
                    desc.clone(),
                ));
                c.y += 24.0;
            }
        }
        Tab::Health => {
            match &app.health {
                None => c.line(K::Muted, "Checking…", 20.0),
                Some(rows) => {
                    for (ok, name, hint) in rows {
                        c.push(w(RectF::new(c.x, c.y, 24.0, 22.0), K::Check(*ok), ""));
                        c.push(w(
                            RectF::new(c.x + 28.0, c.y, 230.0, 22.0),
                            K::Text,
                            name.clone(),
                        ));
                        if !ok {
                            c.push(w(
                                RectF::new(c.x + 262.0, c.y, c.cw - 262.0, 22.0),
                                K::Muted,
                                hint.clone(),
                            ));
                        }
                        c.y += 24.0;
                    }
                }
            }
            if !app.collectors.is_empty() {
                c.gap(6.0);
                c.line(K::Heading, "Daemon collectors", 24.0);
                for line in &app.collectors {
                    c.line(K::Muted, line.clone(), 18.0);
                }
            }
            c.gap(6.0);
            c.buttons(vec![
                (
                    "Run checks again".into(),
                    "health:run".into(),
                    Act::Health("run"),
                    false,
                    true,
                ),
                (
                    "Refresh colours".into(),
                    "health:colors".into(),
                    Act::Health("colors"),
                    false,
                    true,
                ),
                (
                    "Restore wallpaper".into(),
                    "health:wall".into(),
                    Act::Health("wallpaper"),
                    false,
                    true,
                ),
            ]);
        }
    }
}

/// All widgets of the settings window and the content height.
fn settings_widgets(
    app: &App,
    width: f64,
    height: f64,
    scroll: f64,
    measure: &mut dyn FnMut(&str) -> f64,
) -> (Vec<W>, f64) {
    let mut out = vec![w(RectF::new(0.0, 0.0, SIDE, height), K::Panel, "")];
    out.push(w(
        RectF::new(20.0, 14.0, SIDE - 30.0, 28.0),
        K::Title,
        "Settings",
    ));
    for (i, t) in Tab::ALL.into_iter().enumerate() {
        let mut item = w(
            RectF::new(10.0, 60.0 + i as f64 * 38.0, SIDE - 20.0, 32.0),
            K::Tab {
                active: app.tab == t,
                dirty: app.ed.tab_dirty(t),
            },
            t.title(),
        );
        item.act = Act::Tab(t);
        item.key = format!("tab:{}", t.title());
        out.push(item);
    }
    out.push(w(
        RectF::new(SIDE + 20.0, 14.0, width - SIDE - 90.0, 28.0),
        K::Title,
        app.tab.title(),
    ));
    let mut close = w(
        RectF::new(width - 50.0, 12.0, 34.0, 32.0),
        K::Button {
            primary: false,
            enabled: true,
        },
        "×",
    );
    close.act = Act::Close;
    close.key = "close".into();
    out.push(close);
    // Scrolled content.
    let top = HEADER + 4.0;
    let bottom = height - FOOTER - 4.0;
    let mut col = Col {
        x: SIDE + 20.0,
        y: 0.0,
        cw: width - SIDE - 40.0,
        out: vec![],
    };
    content(app, &mut col, measure);
    let content_h = col.y;
    let view = bottom - top;
    if content_h > view + 1.0 {
        let max = content_h - view + 16.0;
        let h = (view * view / content_h).max(32.0);
        let y = top + (view - h) * (scroll / max).clamp(0.0, 1.0);
        out.push(w(RectF::new(width - 9.0, y, 4.0, h), K::Scroll, ""));
    }
    for mut item in col.out {
        item.rect.y += top - scroll;
        if item.rect.y >= top - 0.5 && item.rect.y + item.rect.h <= bottom + 0.5 {
            out.push(item);
        } else if item.focusable {
            // Off-screen controls stay in the focus order (no geometry).
            item.rect = RectF::new(-1000.0, -1000.0, 0.0, 0.0);
            out.push(item);
        }
    }
    // Footer: one dirty state and one Apply/Discard for every tab.
    out.push(w(
        RectF::new(SIDE, height - FOOTER, width - SIDE, FOOTER),
        K::Panel,
        "",
    ));
    let dirty = app.ed.dirty_tabs();
    let (kind, text) = if !app.error.is_empty() {
        (K::Error, app.error.clone())
    } else if app.applying {
        (K::Text, app.status.clone())
    } else if !dirty.is_empty() {
        (
            K::Warn,
            format!(
                "● Unsaved changes: {}",
                dirty
                    .iter()
                    .map(|t| t.title())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
    } else {
        (K::Muted, app.status.clone())
    };
    out.push(w(
        RectF::new(
            SIDE + 20.0,
            height - FOOTER + 18.0,
            width - SIDE - 270.0,
            24.0,
        ),
        kind,
        text,
    ));
    let any = app.ed.dirty() && !app.applying;
    out.push(ctl(
        RectF::new(width - 240.0, height - FOOTER + 12.0, 104.0, 36.0),
        K::Button {
            primary: false,
            enabled: any,
        },
        "Discard",
        "discard",
        if any { Act::Discard } else { Act::None },
    ));
    out.push(ctl(
        RectF::new(width - 128.0, height - FOOTER + 12.0, 108.0, 36.0),
        K::Button {
            primary: true,
            enabled: any,
        },
        if app.applying { "Applying…" } else { "Apply" },
        "apply",
        if any { Act::Apply } else { Act::None },
    ));
    if app.b.catalog {
        overlay_catalog(app, &mut out, width, height);
    }
    if app.confirm {
        overlay_confirm(app, &mut out, width, height);
    }
    (out, content_h)
}

fn modal(mut item: W) -> W {
    item.modal = true;
    item
}

fn overlay_catalog(app: &App, out: &mut Vec<W>, width: f64, height: f64) {
    out.push(modal(w(RectF::new(0.0, 0.0, width, height), K::Scrim, "")));
    let bw = (width - 80.0).min(760.0);
    let rows = Module::ALL.len().div_ceil(2);
    let bh = (100.0 + rows as f64 * 44.0).min(height - 40.0);
    let (bx, by) = ((width - bw) / 2.0, (height - bh) / 2.0);
    out.push(modal(w(RectF::new(bx, by, bw, bh), K::Card, "")));
    let s = &app.ed.draft.settings;
    let target = app
        .b
        .selected
        .as_deref()
        .and_then(|id| builder::find(&s.bar_layout, id))
        .map(|(z, i)| format!("{} zone, after position {}", zone_name(z), i + 1))
        .unwrap_or_else(|| "end of the Right zone".into());
    out.push(modal(w(
        RectF::new(bx + 18.0, by + 12.0, bw - 36.0, 26.0),
        K::Heading,
        "Add a module",
    )));
    out.push(modal(w(
        RectF::new(bx + 18.0, by + 38.0, bw - 36.0, 18.0),
        K::Muted,
        format!("Goes to the {target}. Esc closes."),
    )));
    let cw = (bw - 46.0) / 2.0;
    let root = std::path::Path::new("/");
    for (i, m) in Module::ALL.into_iter().enumerate() {
        let (col, row) = (i / rows, i % rows);
        let r = RectF::new(
            bx + 18.0 + col as f64 * (cw + 10.0),
            by + 64.0 + row as f64 * 44.0,
            cw,
            40.0,
        );
        let mut warn = builder::hardware_warning(m, root).map(str::to_owned);
        if m == Module::Mpris && !s.enable_mpris {
            warn = Some("Turns Media (MPRIS) support on".into());
        }
        out.push(modal(ctl(
            r,
            K::Catalog {
                desc: builder::describe(m).into(),
                warn,
            },
            format!("{}  {}", builder::icon(m), builder::title(m)),
            format!("cat:{}", m.as_str()),
            Act::Bar(Op::Add(m)),
        )));
    }
}

fn overlay_confirm(app: &App, out: &mut Vec<W>, width: f64, height: f64) {
    out.push(modal(w(RectF::new(0.0, 0.0, width, height), K::Scrim, "")));
    let (bw, bh) = (520.0_f64.min(width - 40.0), 196.0);
    let (bx, by) = ((width - bw) / 2.0, (height - bh) / 2.0);
    out.push(modal(w(RectF::new(bx, by, bw, bh), K::Card, "")));
    out.push(modal(w(
        RectF::new(bx + 22.0, by + 16.0, bw - 44.0, 28.0),
        K::Heading,
        "Save your changes?",
    )));
    let tabs: Vec<&str> = app.ed.dirty_tabs().iter().map(|t| t.title()).collect();
    out.push(modal(w(
        RectF::new(bx + 22.0, by + 50.0, bw - 44.0, 22.0),
        K::Text,
        format!("Edited: {}", tabs.join(", ")),
    )));
    out.push(modal(w(
        RectF::new(bx + 22.0, by + 76.0, bw - 44.0, 20.0),
        K::Muted,
        "Save applies them now. Discard closes without changing anything.",
    )));
    let y = by + bh - 56.0;
    for (i, (label, key, c, primary)) in [
        ("Save", "confirm:save", Confirm::Save, true),
        ("Discard", "confirm:discard", Confirm::Discard, false),
        ("Cancel", "confirm:cancel", Confirm::Cancel, false),
    ]
    .into_iter()
    .enumerate()
    {
        out.push(modal(ctl(
            RectF::new(
                bx + bw - 22.0 - (3 - i) as f64 * 112.0 + 8.0,
                y,
                104.0,
                36.0,
            ),
            K::Button {
                primary,
                enabled: true,
            },
            label,
            key,
            Act::Confirm(c),
        )));
    }
}

fn wallpaper_widgets(app: &App, width: f64, height: f64) -> Vec<W> {
    let mut out = vec![w(RectF::new(0.0, 0.0, width, HEADER), K::Panel, "")];
    out.push(w(
        RectF::new(20.0, 14.0, 300.0, 28.0),
        K::Title,
        "Wallpapers",
    ));
    out.push(w(
        RectF::new(320.0, 20.0, width - 380.0, 20.0),
        K::Muted,
        match &app.output {
            Some(o) => format!("~/Pictures/Wallpapers · applies to {o}"),
            None => "~/Pictures/Wallpapers".into(),
        },
    ));
    let mut close = w(
        RectF::new(width - 50.0, 12.0, 34.0, 32.0),
        K::Button {
            primary: false,
            enabled: true,
        },
        "×",
    );
    close.act = Act::Wall(Wall::Cancel);
    close.key = "close".into();
    out.push(close);
    let Some(p) = &app.picker else {
        out.push(w(
            RectF::new(20.0, HEADER + 20.0, width - 40.0, 22.0),
            K::Muted,
            "Loading…",
        ));
        return out;
    };
    if p.entries.is_empty() {
        out.push(w(
            RectF::new(20.0, HEADER + 20.0, width - 40.0, 22.0),
            K::Text,
            "No images yet. Put PNG, JPEG or WebP files in ~/Pictures/Wallpapers.",
        ));
    }
    let gap = 12.0;
    let cell_w = (width - 40.0 - gap * (WALL_COLS as f64 - 1.0)) / WALL_COLS as f64;
    let cell_h = cell_w * 0.625 + 26.0;
    let visible_rows = ((height - HEADER - FOOTER - 16.0) / (cell_h + gap))
        .floor()
        .max(1.0) as usize;
    for (i, e) in p.entries.iter().enumerate() {
        let row = i / WALL_COLS;
        if row < p.row || row >= p.row + visible_rows {
            continue;
        }
        let x = 20.0 + (i % WALL_COLS) as f64 * (cell_w + gap);
        let y = HEADER + 10.0 + (row - p.row) as f64 * (cell_h + gap);
        out.push(w(
            RectF::new(x, y, cell_w, cell_h),
            K::Thumb {
                key: e.key.clone(),
                loaded: p.thumbs.contains_key(&e.key),
                selected: i == p.selected,
            },
            e.name.clone(),
        ));
        let last = out.last_mut().expect("pushed");
        last.act = Act::Wall(Wall::Select(i));
        last.key = format!("wall:{i}");
    }
    out.push(w(
        RectF::new(0.0, height - FOOTER, width, FOOTER),
        K::Panel,
        "",
    ));
    let rows = p.entries.len().div_ceil(WALL_COLS);
    let info = if !app.error.is_empty() {
        (K::Error, app.error.clone())
    } else if !app.status.is_empty() {
        (K::Text, app.status.clone())
    } else if let Some(e) = p.entries.get(p.selected) {
        (
            K::Text,
            format!(
                "{}  ·  {} of {}{}",
                e.name,
                p.selected + 1,
                p.entries.len(),
                if rows > visible_rows {
                    "  ·  scroll for more"
                } else {
                    ""
                }
            ),
        )
    } else {
        (K::Muted, String::new())
    };
    out.push(w(
        RectF::new(20.0, height - FOOTER + 18.0, width - 470.0, 24.0),
        info.0,
        info.1,
    ));
    let any = !p.entries.is_empty() && !app.applying;
    let here = app
        .output
        .as_deref()
        .map(|o| format!("Apply on {o}"))
        .unwrap_or_else(|| "Apply".into());
    let buttons = [
        (
            "Cancel".to_owned(),
            "wall:cancel",
            Act::Wall(Wall::Cancel),
            false,
            true,
            96.0,
        ),
        (
            "All outputs".to_owned(),
            "wall:all",
            Act::Wall(Wall::Apply(true)),
            false,
            any,
            120.0,
        ),
        (
            here,
            "wall:apply",
            Act::Wall(Wall::Apply(false)),
            true,
            any,
            170.0,
        ),
    ];
    let mut x = width - 20.0;
    for (label, key, act, primary, enabled, bw) in buttons.into_iter().rev() {
        x -= bw;
        out.push(ctl(
            RectF::new(x, height - FOOTER + 12.0, bw, 36.0),
            K::Button { primary, enabled },
            label,
            key,
            if enabled { act } else { Act::None },
        ));
        x -= 8.0;
    }
    out
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

/// Colours of the Settings window, all from the Wallust palette (opaque,
/// composited over its background) — the same design system as the panels.
#[derive(Clone)]
struct Theme {
    bg: Color,
    panel: Color,
    card: Color,
    card_border: Color,
    control: Color,
    focus: Color,
    disabled: Color,
    off: Color,
    border: Color,
    accent: Color,
    accent_dark: Color,
    ink: Color,
    fg: Color,
    muted: Color,
    scroll: Color,
    warn: Color,
    error: Color,
    ok: Color,
}
impl Theme {
    fn new(p: &Palette) -> Self {
        let over = |c: Rgb, a: f32| c.over(p.bg, a).color(1.0);
        Theme {
            bg: p.bg.color(1.0),
            panel: over(p.fg, 0.03),
            card: over(p.fg, 0.045),
            card_border: over(p.fg, 0.09),
            control: over(p.fg, 0.07),
            focus: over(p.accent, 0.22),
            disabled: over(p.fg, 0.04),
            off: over(p.fg, 0.18),
            border: over(p.accent, 0.5),
            accent: p.accent.color(1.0),
            accent_dark: over(p.accent, 0.22),
            ink: p.on_accent().color(1.0),
            fg: p.fg.color(1.0),
            muted: over(p.fg, 0.55),
            scroll: over(p.fg, 0.22),
            warn: Rgb(240, 196, 120).color(1.0),
            error: p.urgent.color(1.0),
            ok: Rgb(150, 214, 160).color(1.0),
        }
    }
}

struct Painter<'a> {
    th: &'a Theme,
    text: &'a mut TextRenderer,
    thumbs: Option<&'a HashMap<String, Arc<Pixmap>>>,
    images: &'a HashMap<String, Arc<Pixmap>>,
    avatar: Option<&'a Arc<Pixmap>>,
}

impl Painter<'_> {
    fn label(
        &mut self,
        c: &mut Canvas<'_>,
        s: &str,
        (x, y, wd, h): (f32, f32, f32, f32),
        px: f32,
        color: Color,
        center: bool,
    ) {
        let line = s
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(400)
            .collect::<String>();
        let text = &mut *self.text;
        let fitted = elide(&line, wd.max(1.0) as f64, |t| {
            text.measure(t, px, false) as f64
        });
        let shaped = text.shape(&fitted, px, false);
        let tx = if center {
            x + (wd - shaped.width) * 0.5
        } else {
            x
        };
        let ty = y + (h - px * 1.3) * 0.5;
        text.draw(&mut c.pixmap, c.region, &shaped, tx, ty, color);
    }

    fn paint(&mut self, c: &mut Canvas<'_>, it: &W) {
        let th = self.th;
        let sc = c.scale;
        let (x, y, wd, h) = (
            it.rect.x as f32 * sc,
            it.rect.y as f32 * sc,
            it.rect.w as f32 * sc,
            it.rect.h as f32 * sc,
        );
        if wd <= 0.0 || h <= 0.0 {
            return;
        }
        let r = 10.0 * sc;
        let body = 13.0 * sc;
        let focus_ring = |c: &mut Canvas<'_>| {
            if it.focused {
                c.fill_rounded(
                    x - 2.0 * sc,
                    y - 2.0 * sc,
                    wd + 4.0 * sc,
                    h + 4.0 * sc,
                    r + 2.0 * sc,
                    th.accent,
                );
            }
        };
        match &it.kind {
            K::Panel => solid(c, x, y, wd, h, th.panel),
            K::Card => {
                c.fill_rounded(x, y, wd, h, 14.0 * sc, th.card_border);
                c.fill_rounded(
                    x + sc,
                    y + sc,
                    wd - 2.0 * sc,
                    h - 2.0 * sc,
                    13.0 * sc,
                    th.card,
                );
            }
            K::Scrim => solid(c, x, y, wd, h, Color::from_rgba8(0, 0, 0, 140)),
            K::Title => self.label(c, &it.label, (x, y, wd, h), 21.0 * sc, th.fg, false),
            K::Heading => self.label(c, &it.label, (x, y, wd, h), 15.0 * sc, th.fg, false),
            K::Text => self.label(c, &it.label, (x, y, wd, h), body, th.fg, false),
            K::Muted => self.label(c, &it.label, (x, y, wd, h), 12.0 * sc, th.muted, false),
            K::Warn => self.label(c, &it.label, (x, y, wd, h), 12.0 * sc, th.warn, false),
            K::Error => self.label(c, &it.label, (x, y, wd, h), 12.0 * sc, th.error, false),
            K::Check(ok) => self.label(
                c,
                if *ok { "\u{f00c}" } else { "\u{f00d}" },
                (x, y, wd, h),
                body,
                if *ok { th.ok } else { th.error },
                true,
            ),
            K::Button { primary, enabled } => {
                focus_ring(c);
                let bg = match (primary, enabled) {
                    (true, true) => th.accent,
                    (_, false) => th.disabled,
                    _ if it.focused => th.focus,
                    _ => th.control,
                };
                c.fill_rounded(x, y, wd, h, r, bg);
                let fg = match (primary, enabled) {
                    (true, true) => th.ink,
                    (_, false) => th.muted,
                    _ => th.fg,
                };
                self.label(
                    c,
                    &it.label,
                    (x + 6.0 * sc, y, wd - 12.0 * sc, h),
                    body,
                    fg,
                    true,
                );
            }
            K::Tab { active, dirty } => {
                if *active {
                    c.fill_rounded(x, y, wd, h, r, th.accent_dark);
                }
                self.label(
                    c,
                    &it.label,
                    (x + 12.0 * sc, y, wd - 40.0 * sc, h),
                    body,
                    th.fg,
                    false,
                );
                if *dirty {
                    self.label(
                        c,
                        "●",
                        (x + wd - 26.0 * sc, y, 18.0 * sc, h),
                        11.0 * sc,
                        th.warn,
                        true,
                    );
                }
            }
            K::Toggle(on) => {
                focus_ring(c);
                c.fill_rounded(
                    x,
                    y,
                    wd,
                    h,
                    r,
                    if it.focused { th.focus } else { th.control },
                );
                let (pw, ph) = (40.0 * sc, 20.0 * sc);
                let (px_, py) = (x + 10.0 * sc, y + (h - ph) * 0.5);
                c.fill_rounded(
                    px_,
                    py,
                    pw,
                    ph,
                    ph * 0.5,
                    if *on { th.accent } else { th.off },
                );
                let knob = if *on {
                    px_ + pw - ph + 2.0 * sc
                } else {
                    px_ + 2.0 * sc
                };
                c.fill_rounded(
                    knob,
                    py + 2.0 * sc,
                    ph - 4.0 * sc,
                    ph - 4.0 * sc,
                    (ph - 4.0 * sc) * 0.5,
                    if *on { th.ink } else { th.fg },
                );
                self.label(
                    c,
                    &it.label,
                    (x + 60.0 * sc, y, wd - 70.0 * sc, h),
                    body,
                    th.fg,
                    false,
                );
            }
            K::Stepper | K::Choice => {
                focus_ring(c);
                c.fill_rounded(
                    x,
                    y,
                    wd,
                    h,
                    r,
                    if it.focused { th.focus } else { th.control },
                );
                let (a, b) = if it.kind == K::Stepper {
                    ("−", "+")
                } else {
                    ("‹", "›")
                };
                let side = 30.0 * sc;
                self.label(c, a, (x, y, side, h), 15.0 * sc, th.accent, true);
                self.label(
                    c,
                    b,
                    (x + wd - side, y, side, h),
                    15.0 * sc,
                    th.accent,
                    true,
                );
                self.label(
                    c,
                    &it.label,
                    (x + side, y, wd - 2.0 * side, h),
                    body,
                    th.fg,
                    true,
                );
            }
            K::Field { editing, invalid } => {
                focus_ring(c);
                let border = if *invalid {
                    th.error
                } else if *editing {
                    th.accent
                } else {
                    th.control
                };
                c.fill_rounded(x, y, wd, h, r, border);
                c.fill_rounded(
                    x + 1.5 * sc,
                    y + 1.5 * sc,
                    wd - 3.0 * sc,
                    h - 3.0 * sc,
                    r - 1.0,
                    th.bg,
                );
                let mut s = it.label.clone();
                if *editing {
                    s.push('▏');
                }
                self.label(
                    c,
                    &s,
                    (x + 10.0 * sc, y, wd - 20.0 * sc, h),
                    body,
                    th.fg,
                    false,
                );
            }
            K::Chip { enabled, reorder } => {
                focus_ring(c);
                let bg = if *reorder {
                    th.accent_dark
                } else if it.focused {
                    th.focus
                } else {
                    th.control
                };
                c.fill_rounded(x, y, wd, h, r, bg);
                if *reorder {
                    c.fill_rounded(x, y, 4.0 * sc, h, 2.0 * sc, th.accent);
                }
                let fg = if *enabled { th.fg } else { th.muted };
                let mut s = it.label.clone();
                if *reorder {
                    s = format!("\u{f0dc} {s}");
                }
                self.label(
                    c,
                    &s,
                    (x + 10.0 * sc, y, wd - 16.0 * sc, h),
                    body,
                    fg,
                    false,
                );
            }
            K::Insert => c.fill_rect(x, y, wd, h, th.accent),
            K::Scroll => c.fill_rounded(x, y, wd, h, wd * 0.5, th.scroll),
            K::Catalog { desc, warn } => {
                focus_ring(c);
                c.fill_rounded(
                    x,
                    y,
                    wd,
                    h,
                    r,
                    if it.focused { th.focus } else { th.control },
                );
                let half = h * 0.5;
                self.label(
                    c,
                    &it.label,
                    (x + 10.0 * sc, y + 2.0 * sc, wd - 20.0 * sc, half),
                    body,
                    th.fg,
                    false,
                );
                let (t, col) = match warn {
                    Some(wn) => (format!("\u{f071} {wn}"), th.warn),
                    None => (desc.clone(), th.muted),
                };
                self.label(
                    c,
                    &t,
                    (x + 10.0 * sc, y + half - 2.0 * sc, wd - 20.0 * sc, half),
                    11.0 * sc,
                    col,
                    false,
                );
            }
            K::Preview(p) => {
                c.fill_rounded(x, y, wd, h, 9.0 * sc, th.bg);
                for chip in &p.chips {
                    let cx = x + chip.x as f32 * sc;
                    let cw = chip.w as f32 * sc;
                    match chip.separator {
                        Some(SeparatorStyle::Line) => c.fill_rect(
                            cx + cw * 0.5 - 0.5 * sc,
                            y + 10.0 * sc,
                            sc.max(1.0),
                            h - 20.0 * sc,
                            th.scroll,
                        ),
                        Some(SeparatorStyle::Space) => {}
                        None => {
                            let bg = if chip.selected {
                                th.accent_dark
                            } else {
                                th.card
                            };
                            c.fill_rounded(cx, y + 5.0 * sc, cw, h - 10.0 * sc, 6.0 * sc, bg);
                            self.label(
                                c,
                                &chip.label,
                                (cx + 4.0 * sc, y, cw - 8.0 * sc, h),
                                12.0 * sc,
                                th.fg,
                                true,
                            );
                        }
                    }
                    if chip.selected && chip.separator.is_some() {
                        c.fill_rect(cx, y + h - 4.0 * sc, cw, 2.0 * sc, th.accent);
                    }
                }
            }
            K::Avatar => {
                let side = wd.min(h);
                match self.avatar {
                    Some(img) => draw_over(c, img, x, y, side),
                    None => {
                        c.fill_rounded(x, y, side, side, side * 0.5, th.accent);
                        let initials = if it.label.is_empty() { "?" } else { &it.label };
                        self.label(c, initials, (x, y, side, side), 30.0 * sc, th.ink, true);
                    }
                }
            }
            K::Thumb { key, selected, .. } => {
                if *selected {
                    c.fill_rounded(
                        x - 3.0 * sc,
                        y - 3.0 * sc,
                        wd + 6.0 * sc,
                        h + 6.0 * sc,
                        11.0 * sc,
                        th.accent,
                    );
                }
                c.fill_rounded(x, y, wd, h, 9.0 * sc, th.card);
                let ih = h - 26.0 * sc;
                match self
                    .thumbs
                    .and_then(|t| t.get(key))
                    .or_else(|| self.images.get(key))
                {
                    Some(img) if key.starts_with("avatar:") => {
                        let side = ih.min(wd) - 12.0 * sc;
                        draw_over(c, img, x + (wd - side) * 0.5, y + 6.0 * sc, side);
                    }
                    Some(img) => draw_image(c, img, x, y, wd, ih),
                    None => self.label(c, "…", (x, y, wd, ih), 18.0 * sc, th.muted, true),
                }
                self.label(
                    c,
                    &it.label,
                    (x + 8.0 * sc, y + ih, wd - 16.0 * sc, 26.0 * sc),
                    12.0 * sc,
                    if *selected { th.fg } else { th.muted },
                    true,
                );
            }
        }
    }
}

/// Axis-aligned rectangle on whole pixels, clipped to the repaired region:
/// a row fill when opaque, source-over otherwise (no path rasterizer).
fn solid(c: &mut Canvas<'_>, x: f32, y: f32, w: f32, h: f32, color: Color) {
    let bound = victoria_common::layout::Rect::new(
        x.round() as i32,
        y.round() as i32,
        (x + w).round() as i32 - x.round() as i32,
        (y + h).round() as i32 - y.round() as i32,
    );
    let src = color.premultiply().to_color_u8();
    let stride = c.width() as usize;
    let alpha = src.alpha() as u32;
    for rect in c.region.rects() {
        let Some(area) = rect.intersect(&bound) else {
            continue;
        };
        let pixels = c.pixmap.pixels_mut();
        for j in area.y..area.bottom() {
            let row = &mut pixels[j as usize * stride + area.x as usize
                ..j as usize * stride + area.right() as usize];
            if alpha == 255 {
                row.fill(src);
                continue;
            }
            let inv = 255 - alpha;
            for px in row {
                let mix = |s: u8, d: u8| (s as u32 + (d as u32 * inv + 127) / 255).min(255) as u8;
                let a = mix(src.alpha(), px.alpha());
                let out = tiny_skia::PremultipliedColorU8::from_rgba(
                    mix(src.red(), px.red()).min(a),
                    mix(src.green(), px.green()).min(a),
                    mix(src.blue(), px.blue()).min(a),
                    a,
                );
                if let Some(out) = out {
                    *px = out;
                }
            }
        }
    }
}

/// The window outline over whatever panels reach the edge: a 1 px border and
/// transparent rounded corners (panels are plain rectangles).
fn frame_edges(c: &mut Canvas<'_>, pw: f32, ph: f32, r: f32, line: f32, border: Color) {
    solid(c, r, 0.0, pw - 2.0 * r, line, border);
    solid(c, r, ph - line, pw - 2.0 * r, line, border);
    solid(c, 0.0, r, line, ph - 2.0 * r, border);
    solid(c, pw - line, r, line, ph - 2.0 * r, border);
    let stride = c.width() as usize;
    let size = r.ceil() as i32;
    let bg = tiny_skia::PremultipliedColorU8::TRANSPARENT;
    let edge = border.premultiply().to_color_u8();
    for (cx, cy, x0, y0) in [
        (r, r, 0, 0),
        (pw - r, r, pw as i32 - size, 0),
        (r, ph - r, 0, ph as i32 - size),
        (pw - r, ph - r, pw as i32 - size, ph as i32 - size),
    ] {
        let corner = victoria_common::layout::Rect::new(x0, y0, size, size);
        for rect in c.region.rects() {
            let Some(area) = rect.intersect(&corner) else {
                continue;
            };
            for j in area.y..area.bottom() {
                for i in area.x..area.right() {
                    let d = ((i as f32 + 0.5 - cx).powi(2) + (j as f32 + 0.5 - cy).powi(2)).sqrt();
                    let px = &mut c.pixmap.pixels_mut()[j as usize * stride + i as usize];
                    if d > r {
                        *px = bg;
                    } else if d > r - line {
                        *px = edge;
                    }
                }
            }
        }
    }
}

/// Fit `image` in the box (cover-cropped), rounded top corners, nearest sampling.
/// Source-over a (premultiplied, possibly round) image into a `side` square.
fn draw_over(c: &mut Canvas<'_>, image: &Pixmap, x: f32, y: f32, side: f32) {
    let ratio = side / image.width().max(image.height()) as f32;
    let stride = c.width() as usize;
    let bound = victoria_common::layout::Rect::new(
        x.floor() as i32,
        y.floor() as i32,
        side.ceil() as i32,
        side.ceil() as i32,
    );
    for rect in c.region.rects() {
        let Some(area) = rect.intersect(&bound) else {
            continue;
        };
        for j in area.y..area.bottom() {
            for i in area.x..area.right() {
                if i as usize >= stride || j as u32 >= c.height() {
                    continue;
                }
                let sx = (((i as f32 + 0.5 - x) / ratio) as u32).min(image.width() - 1);
                let sy = (((j as f32 + 0.5 - y) / ratio) as u32).min(image.height() - 1);
                let src = image.pixels()[sy as usize * image.width() as usize + sx as usize];
                let a = src.alpha() as f32 / 255.;
                if a <= 0. {
                    continue;
                }
                let dst = &mut c.pixmap.pixels_mut()[j as usize * stride + i as usize];
                let mix = |s: u8, d: u8| (s as f32 + d as f32 * (1. - a)).round().min(255.) as u8;
                *dst = tiny_skia::PremultipliedColorU8::from_rgba(
                    mix(src.red(), dst.red()),
                    mix(src.green(), dst.green()),
                    mix(src.blue(), dst.blue()),
                    mix(src.alpha(), dst.alpha()),
                )
                .unwrap_or(*dst);
            }
        }
    }
}

fn draw_image(c: &mut Canvas<'_>, image: &Pixmap, x: f32, y: f32, bw: f32, bh: f32) {
    let ratio = (bw / image.width() as f32).max(bh / image.height() as f32);
    let (sw, sh) = (bw / ratio, bh / ratio);
    let (ox, oy) = (
        (image.width() as f32 - sw) * 0.5,
        (image.height() as f32 - sh) * 0.5,
    );
    let stride = c.width() as usize;
    let r = 9.0 * c.scale;
    let bound = victoria_common::layout::Rect::new(
        x.floor() as i32,
        y.floor() as i32,
        bw.ceil() as i32,
        bh.ceil() as i32,
    );
    for rect in c.region.rects() {
        let Some(area) = rect.intersect(&bound) else {
            continue;
        };
        for j in area.y..area.bottom() {
            for i in area.x..area.right() {
                let a = i as f32 + 0.5 - x;
                let b = j as f32 + 0.5 - y;
                if b < r && (a - a.clamp(r, bw - r)).powi(2) + (b - r).powi(2) > r * r {
                    continue;
                }
                let sx = ((ox + a / ratio) as u32).min(image.width() - 1);
                let sy = ((oy + b / ratio) as u32).min(image.height() - 1);
                let src = image.pixels()[sy as usize * image.width() as usize + sx as usize];
                if src.alpha() > 0 && (i as usize) < stride {
                    c.pixmap.pixels_mut()[j as usize * stride + i as usize] = src;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wayland
// ---------------------------------------------------------------------------

struct Window {
    layer: LayerSurface,
    scale: SurfaceScale,
    canvas: Option<ShmCanvas>,
    configured: bool,
    frame: bool,
}

struct State {
    app: App,
    seat_name: String,
    registry: RegistryState,
    outputs: OutputState,
    seat: SeatState,
    shm: Shm,
    window: Option<Window>,
    output: Option<WlOutput>,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    mods: Modifiers,
    focused_kb: bool,
    /// Unmapped while the file chooser is open.
    hidden: bool,
    text: TextRenderer,
    items: Vec<W>,
    width: u32,
    height: u32,
    first: bool,
    started: bool,
    dirty: bool,
    content_h: f64,
    wheel: ScrollAccumulator,
    press: Option<(f64, f64, Option<String>)>,
    qh: QueueHandle<Self>,
    trace: Option<PathBuf>,
    presentation: Option<WpPresentation>,
    clock_id: Option<u32>,
    theme: Theme,
}

pub fn stamp(path: &Option<PathBuf>, what: &str) {
    if let Some(path) = path {
        use std::io::Write;
        let mut t = std::mem::MaybeUninit::uninit();
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, t.as_mut_ptr()) } == 0 {
            let t = unsafe { t.assume_init() };
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(
                    f,
                    "{} {what} {}",
                    std::process::id(),
                    i128::from(t.tv_sec) * 1_000_000_000 + i128::from(t.tv_nsec)
                );
            }
        }
    }
}

fn fonts() -> TextRenderer {
    let files: Vec<PathBuf> = [
        "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Bold.ttf",
    ]
    .iter()
    .map(PathBuf::from)
    .filter(|p| p.is_file())
    .collect();
    if files.is_empty() {
        TextRenderer::new()
    } else {
        TextRenderer::with_files(&files)
    }
}

pub fn run(o: Options, app: App, rx: Channel<Update>) -> Result<()> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let layers = LayerShell::bind(&globals, &qh)?;
    let scales = ScaleGlobals::bind(&globals, &qh);
    let (width, height) = if o.wallpaper {
        (1000, 640)
    } else {
        (1000, 680)
    };
    let theme = {
        let set = &app.ed.base.settings;
        Theme::new(&Palette::load(&set.color_mode, &set.accent))
    };
    let mut st = State {
        app,
        seat_name: o.seat.clone(),
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seat: SeatState::new(&globals, &qh),
        shm: Shm::bind(&globals, &qh)?,
        window: None,
        output: None,
        keyboard: None,
        pointer: None,
        mods: Modifiers::default(),
        focused_kb: false,
        hidden: false,
        text: fonts(),
        items: vec![],
        width,
        height,
        first: true,
        started: false,
        dirty: true,
        content_h: 0.0,
        wheel: Default::default(),
        press: None,
        qh: qh.clone(),
        trace: std::env::var_os("VICTORIA_PANEL_TRACE").map(PathBuf::from),
        presentation: globals.bind(&qh, 1..=1, ()).ok(),
        clock_id: None,
        theme,
    };
    queue.roundtrip(&mut st)?;
    let output = match o.output.as_ref() {
        Some(name) => st
            .outputs
            .outputs()
            .find(|out| st.outputs.info(out).and_then(|i| i.name).as_ref() == Some(name)),
        None => st.outputs.outputs().next(),
    }
    .ok_or("requested output is unavailable")?;
    if st.app.output.is_none() {
        st.app.output = st.outputs.info(&output).and_then(|i| i.name);
    }
    let (ow, oh) = st
        .outputs
        .info(&output)
        .and_then(|i| i.logical_size)
        .unwrap_or((1920, 1080));
    st.width = width.min((ow - 24).max(320) as u32);
    st.height = height.min((oh - 24).max(240) as u32);
    let surface = compositor.create_surface(&qh);
    let scale = scales.attach(&surface, &qh);
    let ns = if o.wallpaper {
        "victoria-wallpaper"
    } else {
        "victoria-settings"
    };
    let layer = layers.create_layer_surface(&qh, surface, Layer::Overlay, Some(ns), Some(&output));
    layer.set_size(st.width, st.height);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    layer.commit();
    st.window = Some(Window {
        layer,
        scale,
        canvas: None,
        configured: false,
        frame: false,
    });
    st.output = Some(output);
    let mut ev = EventLoop::try_new()?;
    let handle = ev.handle();
    handle
        .insert_source(rx, |event, _, s: &mut State| {
            if let Event::Msg(msg) = event {
                s.app.update(msg);
                s.dirty = true;
            }
        })
        .map_err(|e| e.to_string())?;
    WaylandSource::new(conn.clone(), queue).insert(handle)?;
    while !st.app.exit {
        if st.dirty {
            st.draw();
        }
        if !st.first && !st.started {
            conn.flush()?;
            st.started = true;
            st.app.start();
            st.dirty = true;
            continue;
        }
        conn.flush()?;
        ev.dispatch(None, &mut st)?;
    }
    Ok(())
}

impl State {
    fn scroll(&self) -> f64 {
        self.app.scroll.get(&self.app.tab).copied().unwrap_or(0.0)
    }

    fn layout(&mut self) -> Vec<W> {
        let (wd, ht) = (self.width as f64, self.height as f64);
        let mut items = if self.app.wallpaper {
            wallpaper_widgets(&self.app, wd, ht)
        } else {
            let text = &mut self.text;
            let mut measure = |s: &str| text.measure(s, 12.0, false) as f64 + 2.0;
            let scroll = self.app.scroll.get(&self.app.tab).copied().unwrap_or(0.0);
            let (items, h) = settings_widgets(&self.app, wd, ht, scroll, &mut measure);
            self.content_h = h;
            items
        };
        let modal = items.iter().any(|i| i.modal);
        for it in &mut items {
            if modal && !it.modal {
                it.focusable = false;
            }
            it.focused = it.focusable && self.app.focus.as_deref() == Some(it.key.as_str());
        }
        items
    }

    /// Keep the focused control inside the scrolled viewport.
    fn reveal(&mut self) {
        if self.app.wallpaper {
            return;
        }
        let top = HEADER + 4.0;
        let bottom = self.height as f64 - FOOTER - 4.0;
        let view = bottom - top;
        let scroll = self.scroll();
        let items = self.layout();
        let Some(f) = self.app.focus.clone() else {
            return;
        };
        let Some(it) = items.iter().find(|i| i.key == f) else {
            return;
        };
        if it.modal
            || !(f.starts_with("f:")
                || f.starts_with("chip")
                || f.starts_with("opt:")
                || f.starts_with("bar:")
                || f.starts_with("health:")
                || f == "lock"
                || f == "legacy-setup")
        {
            return;
        }
        let mut target = scroll;
        if it.rect.x < -500.0 {
            // Off-screen: rebuild with scroll 0 to find its virtual position.
            self.app.scroll.insert(self.app.tab, 0.0);
            let probe = self.layout();
            if let Some(p) = probe.iter().find(|i| i.key == f) {
                if p.rect.x < -500.0 {
                    // Below the first screen: scroll down until visible.
                    let mut s = 0.0;
                    while s < self.content_h {
                        s += 40.0;
                        self.app.scroll.insert(self.app.tab, s);
                        if self
                            .layout()
                            .iter()
                            .any(|i| i.key == f && i.rect.x > -500.0)
                        {
                            break;
                        }
                    }
                    self.dirty = true;
                    return;
                }
                target = 0.0 + (p.rect.y - top).min(0.0);
            }
        } else if it.rect.y < top {
            target = scroll - (top - it.rect.y) - 8.0;
        } else if it.rect.y + it.rect.h > bottom {
            target = scroll + (it.rect.y + it.rect.h - bottom) + 8.0;
        }
        let max = (self.content_h - view + 16.0).max(0.0);
        self.app.scroll.insert(self.app.tab, target.clamp(0.0, max));
    }

    fn draw(&mut self) {
        // The settings window is an exclusive overlay: while the file
        // chooser is open it unmaps so the dialog is visible and focusable.
        if let Some(win) = &mut self.window {
            if self.app.picking && !self.hidden {
                let surf = win.layer.wl_surface();
                surf.attach(None, 0, 0);
                surf.commit();
                win.configured = false;
                win.frame = false;
                win.canvas = None;
                self.hidden = true;
                return;
            }
            if !self.app.picking && self.hidden {
                // An empty commit remaps the layer surface after a new configure.
                self.hidden = false;
                self.items.clear();
                win.layer.commit();
                return;
            }
        }
        if self
            .window
            .as_ref()
            .map_or(true, |w| !w.configured || w.frame)
        {
            return;
        }
        self.dirty = false;
        let items = self.layout();
        let win = self.window.as_mut().expect("window");
        let (bw, bh) = win.scale.buffer_size(self.width, self.height);
        let sc = win.scale.factor();
        let scale120 = win.scale.scale120;
        if win.canvas.is_none() {
            win.canvas = ShmCanvas::new(&self.shm, bw, bh);
        }
        let Some(canvas) = &mut win.canvas else {
            self.app.exit = true;
            return;
        };
        canvas.resize(bw, bh);
        let mut damage = Region::new();
        let overlay_changed = items.iter().any(|i| i.modal) != self.items.iter().any(|i| i.modal);
        if overlay_changed || items.len() != self.items.len() {
            damage.add(victoria_common::layout::Rect::new(
                0, 0, bw as i32, bh as i32,
            ));
        } else {
            for (a, b) in self.items.iter().zip(&items) {
                if a != b {
                    for r in [a.rect, b.rect] {
                        if r.w > 0.0 {
                            damage.add(r.inflate(4.0).to_physical(scale120));
                        }
                    }
                }
            }
        }
        canvas.damage(&damage);
        self.items = items;
        let surf = win.layer.wl_surface();
        win.scale.apply(surf, self.width, self.height);
        let thumbs = self.app.picker.as_ref().map(|p| &p.thumbs);
        let mut painter = Painter {
            th: &self.theme,
            text: &mut self.text,
            thumbs,
            images: &self.app.images,
            avatar: self.app.avatar.as_ref(),
        };
        let items = &self.items;
        let outcome = canvas.render(surf, sc, |c| {
            // Opaque background in one row fill; frame_edges() cuts the
            // rounded corners and draws the border afterwards.
            c.clear(self.theme.bg);
            let (pw, ph) = (bw as f32, bh as f32);
            for it in items {
                if c.needs(&it.rect.inflate(4.0).to_physical(scale120)) {
                    painter.paint(c, it);
                }
            }
            frame_edges(c, pw, ph, 20.0 * sc, sc.max(1.0), self.theme.border);
        });
        if let RenderOutcome::Attached(_) = outcome {
            if self.first && self.trace.is_some() {
                if let Some(p) = &self.presentation {
                    p.feedback(surf, &self.qh, ());
                }
            }
            surf.frame(&self.qh, surf.clone());
            win.layer.commit();
            win.frame = true;
            if self.first {
                self.first = false;
                stamp(&self.trace, "commit");
            }
        }
    }

    /// Keyboard focus works on the current state, not on the last frame
    /// (`self.items` stays what is on screen, so the next draw damages it).
    fn order(&mut self) -> Vec<String> {
        self.layout()
            .into_iter()
            .filter(|i| i.focusable && !i.key.is_empty())
            .map(|i| i.key)
            .collect()
    }

    fn move_focus(&mut self, by: isize) {
        let order = self.order();
        if order.is_empty() {
            return;
        }
        let cur = self
            .app
            .focus
            .as_ref()
            .and_then(|f| order.iter().position(|k| k == f));
        let next = match cur {
            None if by > 0 => 0,
            None => order.len() - 1,
            Some(i) => (i as isize + by).rem_euclid(order.len() as isize) as usize,
        };
        self.set_focus(order[next].clone());
    }

    fn set_focus(&mut self, key: String) {
        if let Some(id) = key.strip_prefix("chip:") {
            self.app.b.selected = Some(id.to_owned());
        }
        if self.app.editing.is_some() && !key.starts_with("f:") && key != "opt:format" {
            self.app.editing = None;
        }
        self.app.focus = Some(key);
        self.dirty = true;
        self.reveal();
    }

    fn focused(&mut self) -> Option<W> {
        let f = self.app.focus.clone()?;
        self.layout().into_iter().find(|i| i.key == f)
    }

    fn activate(&mut self, act: Act, dir: i64) {
        let act = match act {
            Act::Bar(Op::Width(_)) => Act::Bar(Op::Width(if dir < 0 { -1 } else { 1 })),
            Act::Bar(Op::Interval(_)) => Act::Bar(Op::Interval(if dir < 0 { -1 } else { 1 })),
            Act::Bar(Op::Select(i)) => {
                self.app.act(Act::Bar(Op::Select(i)), 0);
                if let Some(id) = self.app.b.selected.clone() {
                    self.app.focus = Some(format!("chip:{id}"));
                }
                self.dirty = true;
                return;
            }
            a => a,
        };
        if let Act::Tab(_) = act {
            self.app.act(act, dir);
            self.dirty = true;
            return;
        }
        self.app.act(act, dir);
        // A chip action keeps the chip focused (it may have moved).
        if matches!(
            act,
            Act::Bar(Op::Up | Op::Down | Op::ToZone(_) | Op::Toggle)
        ) {
            if let Some(id) = &self.app.b.selected {
                if self
                    .app
                    .focus
                    .as_deref()
                    .is_some_and(|f| f.starts_with("chip:"))
                {
                    self.app.focus = Some(format!("chip:{id}"));
                }
            }
        }
        if let Act::Bar(Op::Remove) = act {
            self.app.focus = self.app.b.selected.as_ref().map(|id| format!("chip:{id}"));
        }
        self.dirty = true;
        self.layout_refresh();
    }

    fn layout_refresh(&mut self) {
        self.reveal();
    }

    fn switch_tab(&mut self, by: isize) {
        let i = Tab::ALL
            .iter()
            .position(|t| *t == self.app.tab)
            .unwrap_or(0) as isize;
        let next = Tab::ALL[(i + by).rem_euclid(Tab::ALL.len() as isize) as usize];
        self.app.set_tab(next);
        self.dirty = true;
        self.move_focus(1);
    }

    fn key(&mut self, e: KeyEvent) {
        let ks = e.keysym;
        let shift = self.mods.shift;
        let ctrl = self.mods.ctrl;
        self.dirty = true;
        if self.app.wallpaper {
            self.wall_key(ks, shift);
            return;
        }
        // Text entry first.
        if self.app.editing.is_some() {
            match ks {
                Keysym::Escape | Keysym::Return | Keysym::KP_Enter => {
                    self.app.editing = None;
                    return;
                }
                Keysym::BackSpace => {
                    self.app.backspace();
                    return;
                }
                Keysym::Tab | Keysym::ISO_Left_Tab => {
                    self.app.editing = None;
                }
                _ => {
                    if let Some(s) = e.utf8.filter(|s| !s.chars().any(char::is_control)) {
                        if !ctrl {
                            self.app.type_text(&s);
                            return;
                        }
                    }
                }
            }
        }
        match ks {
            Keysym::Escape => {
                self.app.escape();
                if self.app.confirm {
                    self.app.focus = Some("confirm:cancel".into());
                }
            }
            Keysym::Tab | Keysym::ISO_Left_Tab if ctrl => {
                self.switch_tab(if shift { -1 } else { 1 })
            }
            Keysym::Page_Down if ctrl => self.switch_tab(1),
            Keysym::Page_Up if ctrl => self.switch_tab(-1),
            Keysym::s | Keysym::S if ctrl => self.app.act(Act::Apply, 0),
            Keysym::Tab => self.move_focus(if shift { -1 } else { 1 }),
            Keysym::ISO_Left_Tab => self.move_focus(-1),
            Keysym::Up | Keysym::Down => {
                let dy = if ks == Keysym::Up { -1 } else { 1 };
                if !self.app.reorder_key(0, dy) {
                    self.move_focus(dy as isize);
                } else {
                    self.layout_refresh();
                }
            }
            Keysym::Left | Keysym::Right => {
                let dx = if ks == Keysym::Left { -1 } else { 1 };
                if self.app.reorder_key(dx, 0) {
                    self.layout_refresh();
                    return;
                }
                match self.focused() {
                    Some(it)
                        if matches!(it.kind, K::Stepper | K::Choice | K::Toggle(_))
                            && it.act != Act::None =>
                    {
                        self.activate(it.act, dx as i64)
                    }
                    Some(it) if it.modal || it.key.starts_with("chip-to") => {
                        self.move_focus(dx as isize)
                    }
                    _ => {}
                }
            }
            Keysym::space => match self.focused() {
                Some(it) if it.key.starts_with("chip:") => self.activate(Act::Bar(Op::Reorder), 0),
                Some(it) => self.activate(it.act, 0),
                None => {}
            },
            Keysym::Return | Keysym::KP_Enter => {
                if self.app.b.reorder.is_some() {
                    self.activate(Act::Bar(Op::Reorder), 0);
                } else if let Some(it) = self.focused() {
                    if it.key.starts_with("chip:") {
                        self.activate(Act::Bar(Op::Reorder), 0);
                    } else {
                        self.activate(it.act, 0);
                    }
                }
            }
            Keysym::Delete if self.focused().is_some_and(|it| it.key.starts_with("chip:")) => {
                self.activate(Act::Bar(Op::Remove), 0);
            }
            _ => {}
        }
        if self.app.confirm
            && !self
                .app
                .focus
                .as_deref()
                .is_some_and(|f| f.starts_with("confirm:"))
        {
            self.app.focus = Some("confirm:cancel".into());
        }
    }

    fn wall_key(&mut self, ks: Keysym, shift: bool) {
        let Some(p) = &mut self.app.picker else {
            if ks == Keysym::Escape {
                self.app.request_close();
            }
            return;
        };
        let n = p.entries.len();
        let mv = |p: &mut crate::Picker, d: isize| {
            if n > 0 {
                p.selected = (p.selected as isize + d).clamp(0, n as isize - 1) as usize;
            }
        };
        match ks {
            Keysym::Escape => self.app.act(Act::Wall(Wall::Cancel), 0),
            Keysym::Left => mv(p, -1),
            Keysym::Right => mv(p, 1),
            Keysym::Up => mv(p, -(WALL_COLS as isize)),
            Keysym::Down => mv(p, WALL_COLS as isize),
            Keysym::Home => p.selected = 0,
            Keysym::End => p.selected = n.saturating_sub(1),
            Keysym::Return | Keysym::KP_Enter => {
                self.app.act(Act::Wall(Wall::Apply(shift)), 0);
                return;
            }
            Keysym::Tab | Keysym::ISO_Left_Tab => {
                self.move_focus(if shift || ks == Keysym::ISO_Left_Tab {
                    -1
                } else {
                    1
                });
                return;
            }
            Keysym::space => {
                if let Some(it) = self.focused() {
                    self.app.act(it.act, 0);
                }
                return;
            }
            _ => return,
        }
        self.reveal_wall();
    }

    fn reveal_wall(&mut self) {
        let height = self.height as f64;
        let width = self.width as f64;
        if let Some(p) = &mut self.app.picker {
            let cell_w = (width - 40.0 - 12.0 * (WALL_COLS as f64 - 1.0)) / WALL_COLS as f64;
            let cell_h = cell_w * 0.625 + 26.0;
            let rows = ((height - HEADER - FOOTER - 16.0) / (cell_h + 12.0))
                .floor()
                .max(1.0) as usize;
            let row = p.selected / WALL_COLS;
            if row < p.row {
                p.row = row;
            } else if row >= p.row + rows {
                p.row = row + 1 - rows;
            }
            for e in p
                .entries
                .iter()
                .skip(p.row * WALL_COLS)
                .take(rows * WALL_COLS)
            {
                if !p.thumbs.contains_key(&e.key) {
                    p.queue.push_front(e.clone());
                }
            }
        }
    }

    fn hit(&self, x: f64, y: f64) -> Option<W> {
        let modal = self.items.iter().any(|i| i.modal);
        self.items
            .iter()
            .rev()
            .filter(|i| !modal || i.modal)
            .find(|i| {
                i.rect.contains(x, y)
                    && (i.act != Act::None || matches!(i.kind, K::Card | K::Scrim))
            })
            .cloned()
    }

    fn drop_target(&self, x: f64, y: f64) -> Option<(Zone, usize)> {
        let card = self
            .items
            .iter()
            .find(|i| i.key.starts_with("zone:") && i.rect.contains(x, y))?;
        let zone = match card.key.as_str() {
            "zone:left" => Zone::Left,
            "zone:center" => Zone::Center,
            _ => Zone::Right,
        };
        let rows: Vec<&W> = self
            .items
            .iter()
            .filter(|i| {
                i.key.starts_with("chip:") && card.rect.contains(i.rect.x + 1.0, i.rect.y + 1.0)
            })
            .collect();
        let idx = rows
            .iter()
            .filter(|r| r.rect.y + r.rect.h * 0.5 < y)
            .count();
        Some((zone, idx))
    }

    fn click(&mut self, x: f64, y: f64, button: Button) {
        if button != Button::Left {
            return;
        }
        let Some(it) = self.hit(x, y) else {
            return;
        };
        if it.kind == K::Scrim {
            if self.app.b.catalog {
                self.app.b.catalog = false;
                self.app.focus = Some("bar:add".into());
                self.dirty = true;
            }
            return;
        }
        if it.act == Act::None {
            return;
        }
        let dir = match it.kind {
            K::Stepper | K::Choice => {
                if x < it.rect.x + it.rect.w * 0.4 {
                    -1
                } else {
                    1
                }
            }
            _ => 0,
        };
        if it.focusable {
            self.app.focus = Some(it.key.clone());
        }
        self.activate(it.act, dir);
    }
}

impl Dispatch<WpPresentation, ()> for State {
    fn event(
        s: &mut Self,
        _: &WpPresentation,
        ev: <WpPresentation as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = ev {
            s.clock_id = Some(clk_id);
        }
    }
}

impl Dispatch<WpPresentationFeedback, ()> for State {
    fn event(
        s: &mut Self,
        _: &WpPresentationFeedback,
        ev: <WpPresentationFeedback as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation_feedback::Event::Presented {
            tv_sec_hi,
            tv_sec_lo,
            tv_nsec,
            ..
        } = ev
        {
            if s.clock_id == Some(libc::CLOCK_MONOTONIC as u32) {
                let ns = ((u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo)) * 1_000_000_000
                    + u64::from(tv_nsec);
                if let Some(path) = s.trace.take() {
                    use std::io::Write;
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                    {
                        let _ = writeln!(f, "{} presented {}", std::process::id(), ns);
                    }
                }
            }
        }
    }
}

impl ScaleHandler for State {
    fn preferred_scale(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        scale: u32,
    ) {
        if let Some(w) = &mut self.window {
            if w.scale.set_fractional(scale) {
                self.dirty = true;
                self.items.clear();
            }
        }
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        scale: i32,
    ) {
        if let Some(w) = &mut self.window {
            if w.scale.set_integer(scale) {
                self.dirty = true;
                self.items.clear();
            }
        }
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {
        if let Some(w) = &mut self.window {
            w.frame = false;
        }
        if self.trace.is_some() {
            stamp(&self.trace, "frame");
            if self.presentation.is_none() {
                self.trace = None;
            }
        }
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, o: WlOutput) {
        if self.output.as_ref() == Some(&o) {
            self.app.exit = true;
        }
    }
}

impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.app.exit = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        c: LayerSurfaceConfigure,
        _: u32,
    ) {
        let (w, h) = c.new_size;
        if w > 0 {
            self.width = w.min(4096);
        }
        if h > 0 {
            self.height = h.min(4096);
        }
        if let Some(win) = &mut self.window {
            win.configured = true;
        }
        self.items.clear();
        self.dirty = true;
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        q: &QueueHandle<Self>,
        seat: WlSeat,
        cap: Capability,
    ) {
        if self
            .seat
            .info(&seat)
            .and_then(|i| i.name)
            .is_some_and(|n| n != self.seat_name)
        {
            return;
        }
        match cap {
            Capability::Keyboard => self.keyboard = self.seat.get_keyboard(q, &seat, None).ok(),
            Capability::Pointer => self.pointer = self.seat.get_pointer(q, &seat).ok(),
            _ => {}
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: WlSeat,
        c: Capability,
    ) {
        match c {
            Capability::Keyboard => {
                if let Some(k) = self.keyboard.take() {
                    k.release();
                }
            }
            Capability::Pointer => {
                if let Some(p) = self.pointer.take() {
                    p.release();
                }
            }
            _ => {}
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
}

impl KeyboardHandler for State {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: &WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.focused_kb = true;
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: &WlSurface,
        _: u32,
    ) {
        // MangoWM's sloppy focus moves the keyboard with the pointer, and
        // the file chooser takes it too: losing focus never closes Settings
        // (Esc, Close or the bar do).
        self.focused_kb = false;
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        e: KeyEvent,
    ) {
        self.key(e);
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        m: Modifiers,
        _: u32,
    ) {
        self.mods = m;
    }
}

impl PointerHandler for State {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlPointer,
        events: &[PointerEvent],
    ) {
        for e in events {
            let (x, y) = e.position;
            match e.kind {
                PointerEventKind::Press { button, .. }
                    if Button::from_linux(button) == Button::Left =>
                {
                    let chip = self
                        .hit(x, y)
                        .filter(|i| i.key.starts_with("chip:") && !i.modal)
                        .map(|i| i.key[5..].to_owned());
                    self.press = Some((x, y, chip));
                }
                PointerEventKind::Motion { .. } => {
                    if let Some((px, py, Some(id))) = &self.press {
                        if self.app.b.drag.is_some() || (x - px).abs() + (y - py).abs() > 6.0 {
                            let target = self.drop_target(x, y);
                            self.app.b.drag = Some((id.clone(), target));
                            self.dirty = true;
                        }
                    }
                }
                PointerEventKind::Release { button, .. } => {
                    let press = self.press.take();
                    if self.app.b.drag.is_some() {
                        self.app.b.drag = self
                            .app
                            .b
                            .drag
                            .take()
                            .map(|(id, _)| (id, self.drop_target(x, y)));
                        if self.app.b.drop(&mut self.app.ed.draft.settings) {
                            self.app.status = "Chip moved".into();
                        }
                        self.app.focus =
                            self.app.b.selected.as_ref().map(|id| format!("chip:{id}"));
                        self.dirty = true;
                    } else if press.is_some() || Button::from_linux(button) == Button::Left {
                        self.click(x, y, Button::from_linux(button));
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let steps =
                        self.wheel
                            .feed(vertical.discrete, vertical.absolute, vertical.stop);
                    if steps == 0 {
                        continue;
                    }
                    if self.app.wallpaper {
                        let height = self.height as f64;
                        let width = self.width as f64;
                        if let Some(p) = &mut self.app.picker {
                            let cell_w = (width - 40.0 - 36.0) / WALL_COLS as f64;
                            let rows_vis = ((height - HEADER - FOOTER - 16.0)
                                / (cell_w * 0.625 + 38.0))
                                .floor()
                                .max(1.0) as usize;
                            let rows = p.entries.len().div_ceil(WALL_COLS);
                            p.row = (p.row as isize + steps as isize)
                                .clamp(0, rows.saturating_sub(rows_vis) as isize)
                                as usize;
                        }
                        self.reveal_wall_rows();
                    } else {
                        let view = self.height as f64 - HEADER - FOOTER - 8.0;
                        let max = (self.content_h - view + 16.0).max(0.0);
                        let s = (self.scroll() + steps as f64 * 48.0).clamp(0.0, max);
                        self.app.scroll.insert(self.app.tab, s);
                    }
                    self.dirty = true;
                }
                _ => {}
            }
        }
    }
}

impl State {
    fn reveal_wall_rows(&mut self) {
        if let Some(p) = &self.app.picker {
            for e in p.entries.iter().skip(p.row * WALL_COLS).take(4 * WALL_COLS) {
                if !p.thumbs.contains_key(&e.key) {
                    p.queue.push_front(e.clone());
                }
            }
        }
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

sctk::delegate_compositor!(State);
sctk::delegate_output!(State);
sctk::delegate_layer!(State);
sctk::delegate_seat!(State);
sctk::delegate_pointer!(State);
sctk::delegate_keyboard!(State);
sctk::delegate_shm!(State);
sctk::delegate_registry!(State);
victoria_ui::delegate_scale!(State);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn app() -> App {
        let (tx, _rx) = victoria_ui::sctk::reexports::calloop::channel::channel();
        let o = Options {
            wallpaper: false,
            migrate: false,
            output: Some("DP-1".into()),
            seat: "seat0".into(),
            view: "bar".into(),
        };
        let s = victoria_common::config::Settings::default().to_value();
        App::new(
            &o,
            &json!({"revision": 3, "settings": s, "quick": {}}),
            true,
            tx,
        )
    }

    #[test]
    fn every_tab_lays_out_without_overlap_in_the_viewport() {
        let mut a = app();
        for t in Tab::ALL {
            a.set_tab(t);
            let (items, h) = settings_widgets(&a, 1000.0, 680.0, 0.0, &mut |s| {
                s.chars().count() as f64 * 7.0
            });
            assert!(h > 0.0);
            let keys: Vec<&str> = items
                .iter()
                .filter(|i| i.focusable)
                .map(|i| i.key.as_str())
                .collect();
            let unique: std::collections::HashSet<&&str> = keys.iter().collect();
            assert_eq!(unique.len(), keys.len(), "{t:?}: duplicate focus keys");
            assert!(keys.contains(&"apply") && keys.contains(&"discard"));
            for it in items.iter().filter(|i| i.focusable && i.rect.x > -500.0) {
                assert!(
                    it.rect.y >= 0.0 && it.rect.y + it.rect.h <= 680.0,
                    "{t:?} {}",
                    it.key
                );
            }
        }
    }

    #[test]
    fn bar_tab_shows_three_zones_and_all_chips() {
        let mut a = app();
        a.set_tab(Tab::Bar);
        a.b.selected = Some("cpu".into());
        let (items, _) = settings_widgets(&a, 1000.0, 2000.0, 0.0, &mut |s| {
            s.chars().count() as f64 * 7.0
        });
        let zones = items.iter().filter(|i| i.key.starts_with("zone:")).count();
        assert_eq!(zones, 3);
        let chips = items.iter().filter(|i| i.key.starts_with("chip:")).count();
        assert_eq!(chips, a.ed.draft.settings.bar_layout.chips().count());
        assert!(items.iter().any(|i| matches!(i.kind, K::Preview(_))));
        assert!(items.iter().any(|i| i.key == "opt:interval"));
    }

    #[test]
    fn closing_with_a_draft_asks_first() {
        let mut a = app();
        F::Gaps.step(&mut a.ed.draft, 1);
        a.set_tab(Tab::Notifications);
        F::NotificationTimeout.step(&mut a.ed.draft, 1);
        a.request_close();
        assert!(a.confirm && !a.exit);
        a.act(Act::Confirm(Confirm::Cancel), 0);
        assert!(!a.confirm && !a.exit && a.ed.dirty());
        a.request_close();
        let (items, _) = settings_widgets(&a, 1000.0, 680.0, 0.0, &mut |s| s.len() as f64 * 7.0);
        assert!(items.iter().any(|i| i.key == "confirm:save" && i.modal));
        a.act(Act::Confirm(Confirm::Discard), 0);
        assert!(a.exit);
    }
}

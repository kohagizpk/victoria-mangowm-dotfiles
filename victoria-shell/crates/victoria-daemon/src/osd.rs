//! On-screen display for volume, mic, brightness and keyboard layout.
//!
//! An overlay layer surface that never takes input: keyboard interactivity
//! none and an empty input region (click-through). It hides itself after
//! 1.5 s and the surface and its buffers are destroyed on hide.

use std::time::Duration;

use serde_json::{json, Value};
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::RegistrationToken;
use smithay_client_toolkit::shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer};
use smithay_client_toolkit::shell::WaylandSurface;
use victoria_common::ipc::{ErrorBody, ErrorCode, OsdKind};

use crate::bar::Surface;
use crate::App;

pub const OSD_TIMEOUT: Duration = Duration::from_millis(1500);
pub const OSD_W: u32 = 260;
pub const OSD_H: u32 = 56;

#[derive(Default)]
pub struct Osd {
    pub surface: Option<Surface>,
    pub kind: Option<OsdKind>,
    pub value: f64,
    pub label: String,
    hide: Option<RegistrationToken>,
    pub shows: u64,
}

fn icon(kind: OsdKind, value: f64) -> &'static str {
    match kind {
        OsdKind::Volume if value <= 0.0 => "\u{f0581}",
        OsdKind::Volume => "\u{f028}",
        OsdKind::Mic if value <= 0.0 => "\u{f131}",
        OsdKind::Mic => "\u{f130}",
        OsdKind::Brightness => "\u{f185}",
        OsdKind::Layout => "\u{f030c}",
    }
}

/// `osd.show(kind, value, output)`.
pub fn show(
    app: &mut App,
    kind: OsdKind,
    value: f64,
    output: Option<String>,
) -> Result<Value, ErrorBody> {
    let value = if kind == OsdKind::Layout {
        value
    } else {
        value.clamp(0.0, 1.0)
    };
    let label = if kind == OsdKind::Layout {
        crate::mango::layout_label(app.mango.keyboard_layout())
    } else {
        format!("{:.0}%", value * 100.0)
    };
    app.osd.kind = Some(kind);
    app.osd.value = value;
    app.osd.label = label;
    app.osd.shows += 1;
    let Some(wl) = app.wl.as_ref() else {
        return Err(ErrorBody::new(
            ErrorCode::Unavailable,
            "no Wayland connection",
        ));
    };
    if app.osd.surface.is_none() {
        let target = output
            .as_deref()
            .or_else(|| app.mango.active_monitor().map(|m| m.name.as_str()))
            .and_then(|name| app.bars.iter().find(|b| b.name == name))
            .map(|b| b.output.clone());
        let surface = wl.compositor.create_surface(&wl.qh);
        let layer = wl.layer.create_layer_surface(
            &wl.qh,
            surface,
            Layer::Overlay,
            Some("victoria-osd"),
            target.as_ref(),
        );
        layer.set_anchor(Anchor::BOTTOM);
        layer.set_margin(0, 0, 96, 0);
        layer.set_size(OSD_W, OSD_H);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.commit();
        app.osd.surface = Some(Surface::new(wl, layer));
    } else if let Some(s) = app.osd.surface.as_mut() {
        if let Some(c) = s.canvas.as_mut() {
            c.damage_all();
        }
        s.dirty = true;
        draw(app);
    }
    if let Some(t) = app.osd.hide.take() {
        app.handle.remove(t);
    }
    app.osd.hide = app
        .handle
        .insert_source(Timer::from_duration(OSD_TIMEOUT), |_, _, app: &mut App| {
            app.osd.hide = None;
            hide(app);
            TimeoutAction::Drop
        })
        .ok();
    Ok(json!({"kind": kind.as_str(), "value": value}))
}

/// Destroy the surface (buffers go with it).
pub fn hide(app: &mut App) {
    app.osd.surface = None;
    app.osd.kind = None;
}

pub fn draw(app: &mut App) {
    let Some(wl) = app.wl.as_ref() else { return };
    let Some(text) = app.text.as_mut() else {
        return;
    };
    let Some(s) = app.osd.surface.as_mut() else {
        return;
    };
    let Some(kind) = app.osd.kind else { return };
    let p = &app.palette;
    let (value, label) = (app.osd.value, app.osd.label.clone());
    let (w, h) = (s.width as f32, s.height as f32);
    s.present(&wl.qh, &wl.shm, |c| {
        let sc = c.scale;
        c.clear(tiny_skia::Color::TRANSPARENT);
        c.fill_rounded(0.0, 0.0, w * sc, h * sc, 16.0 * sc, p.bg.color(0.94));
        let ic = text.shape(icon(kind, value), 20.0 * sc, false);
        text.draw(
            &mut c.pixmap,
            c.region,
            &ic,
            (16.0f32 * sc).round(),
            ((h * sc - ic.height) / 2.0).round(),
            p.fg.color(1.0),
        );
        let lab = text.shape(&label, 13.0 * sc, true);
        let lx = (w - 16.0) * sc - lab.width;
        text.draw(
            &mut c.pixmap,
            c.region,
            &lab,
            lx.round(),
            ((h * sc - lab.height) / 2.0).round(),
            p.fg.color(1.0),
        );
        if kind != OsdKind::Layout {
            let x0 = 52.0;
            let track = (w - x0 - 64.0).max(10.0);
            let y = h / 2.0 - 3.0;
            c.fill_rounded(
                x0 * sc,
                y * sc,
                track * sc,
                6.0 * sc,
                3.0 * sc,
                p.fg.mix(p.bg, 0.7).color(1.0),
            );
            let filled = (track * value as f32).max(0.0);
            if filled > 0.5 {
                c.fill_rounded(
                    x0 * sc,
                    y * sc,
                    filled * sc,
                    6.0 * sc,
                    3.0 * sc,
                    p.accent.color(1.0),
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_follow_value() {
        assert_eq!(icon(OsdKind::Volume, 0.0), "\u{f0581}");
        assert_eq!(icon(OsdKind::Volume, 0.5), "\u{f028}");
        assert_eq!(icon(OsdKind::Mic, 0.0), "\u{f131}");
    }
}

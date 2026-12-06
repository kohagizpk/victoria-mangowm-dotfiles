//! Wayland: one bar per output, the notification popups and the OSD.
//!
//! Every surface uses fractional-scale-v1 + viewporter when offered
//! (buffer_scale 1, physical size rounded, viewport destination = logical
//! size), two SHM buffers and dirty tracking: only chips whose position or
//! content changed are repainted and damaged. Clock, CAVA and telemetry use
//! tabular widths, so a ticking value never moves its neighbours.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use sctk::compositor::{CompositorHandler, CompositorState, Region as WlRegion};
use sctk::output::{OutputHandler, OutputState};
use sctk::reexports::calloop::timer::{TimeoutAction, Timer};
use sctk::reexports::calloop::RegistrationToken;
use sctk::reexports::client::globals::GlobalList;
use sctk::reexports::client::protocol::{wl_output, wl_pointer, wl_seat, wl_surface};
use sctk::reexports::client::{Connection, QueueHandle};
use sctk::registry::{ProvidesRegistryState, RegistryState};
use sctk::registry_handlers;
use sctk::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use sctk::seat::{Capability, SeatHandler, SeatState};
use sctk::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use sctk::shell::WaylandSurface;
use sctk::shm::{Shm, ShmHandler};
use smithay_client_toolkit as sctk;
use tiny_skia::{Color, FilterQuality, Pixmap, PixmapPaint, Transform};
use victoria_common::config::{Chip, Module, SeparatorStyle, Zone};
use victoria_common::ipc::{AudioId, AudioTarget, MediaAction};
use victoria_common::layout::{
    diff_chips, elide, layout_zones, ChipBox, Measure, RectF, Region, ZoneMetrics,
};
use victoria_ui::input::{Button, HitMap, PointerPos, ScrollAccumulator};
use victoria_ui::shm::{Canvas, RenderOutcome, ShmCanvas};
use victoria_ui::surface::{ScaleGlobals, ScaleHandler, SurfaceScale};
use victoria_ui::text::TextRenderer;

use crate::collectors::{clock_value, default_clock_format, human_rate, local_now};
use crate::App;

pub const BAR_HEIGHT: u32 = 30;
const FONT_PX: f32 = 13.0;
const ICON_PX: f64 = 16.0;
const TAG_CELL: f64 = 22.0;

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

pub use victoria_ui::palette::{Palette, Rgb};

// ---------------------------------------------------------------------------
// Wayland globals
// ---------------------------------------------------------------------------

use sctk::reexports::client as wayland_client;
use sctk::reexports::protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};
wayland_client::delegate_noop!(App: ignore ZwpIdleInhibitManagerV1);
wayland_client::delegate_noop!(App: ignore ZwpIdleInhibitorV1);
pub struct Wl {
    pub idle_manager: Option<ZwpIdleInhibitManagerV1>,
    pub conn: Connection,
    pub qh: QueueHandle<App>,
    pub registry: RegistryState,
    pub compositor: CompositorState,
    pub outputs: OutputState,
    pub layer: LayerShell,
    pub shm: Shm,
    pub seat: SeatState,
    pub scale: ScaleGlobals,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_on: Option<wl_surface::WlSurface>,
    pos: PointerPos,
    scroll: ScrollAccumulator,
}

impl Wl {
    pub fn new(conn: Connection, globals: &GlobalList, qh: QueueHandle<App>) -> Result<Wl, String> {
        let compositor =
            CompositorState::bind(globals, &qh).map_err(|e| format!("wl_compositor: {e}"))?;
        let layer =
            LayerShell::bind(globals, &qh).map_err(|e| format!("zwlr_layer_shell_v1: {e}"))?;
        let shm = Shm::bind(globals, &qh).map_err(|e| format!("wl_shm: {e}"))?;
        Ok(Wl {
            idle_manager: globals.bind(&qh, 1..=1, ()).ok(),
            registry: RegistryState::new(globals),
            outputs: OutputState::new(globals, &qh),
            seat: SeatState::new(globals, &qh),
            scale: ScaleGlobals::bind(globals, &qh),
            compositor,
            layer,
            shm,
            conn,
            qh,
            pointer: None,
            pointer_on: None,
            pos: PointerPos::default(),
            scroll: ScrollAccumulator::default(),
        })
    }
}

/// One layer surface with its buffers.
pub struct Surface {
    pub layer: LayerSurface,
    pub scale: SurfaceScale,
    pub canvas: Option<ShmCanvas>,
    pub width: u32,
    pub height: u32,
    pub configured: bool,
    pub frame_pending: bool,
    pub dirty: bool,
    pub commits: u64,
}

impl Surface {
    pub fn new(wl: &Wl, layer: LayerSurface) -> Surface {
        let scale = wl.scale.attach(layer.wl_surface(), &wl.qh);
        Surface {
            layer,
            scale,
            canvas: None,
            width: 0,
            height: 0,
            configured: false,
            frame_pending: false,
            dirty: true,
            commits: 0,
        }
    }

    fn is(&self, s: &wl_surface::WlSurface) -> bool {
        self.layer.wl_surface() == s
    }

    fn buffer_size(&self) -> (u32, u32) {
        self.scale
            .buffer_size(self.width.max(1), self.height.max(1))
    }

    fn ensure_canvas(&mut self, shm: &Shm) -> bool {
        let (w, h) = self.buffer_size();
        match &mut self.canvas {
            Some(c) => {
                if c.size() != (w, h) {
                    c.resize(w, h);
                }
                true
            }
            None => {
                self.canvas = ShmCanvas::new(shm, w, h);
                self.canvas.is_some()
            }
        }
    }

    /// Render pending damage; commits when a buffer was attached.
    pub fn present(
        &mut self,
        qh: &QueueHandle<App>,
        shm: &Shm,
        draw: impl FnOnce(&mut Canvas<'_>),
    ) -> bool {
        if !self.configured || self.frame_pending || !self.ensure_canvas(shm) {
            return false;
        }
        let surface = self.layer.wl_surface().clone();
        let factor = self.scale.factor();
        let (w, h) = (self.width, self.height);
        let canvas = self.canvas.as_mut().expect("canvas");
        match canvas.render(&surface, factor, draw) {
            RenderOutcome::Attached(_) => {
                self.scale.apply(&surface, w, h);
                surface.frame(qh, surface.clone());
                self.frame_pending = true;
                surface.commit();
                self.commits += 1;
                self.dirty = false;
                true
            }
            RenderOutcome::Busy => {
                self.dirty = true;
                false
            }
            RenderOutcome::Idle => {
                self.dirty = false;
                false
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Chips
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Hit {
    Tag(u8),
    Script(&'static str, &'static str),
    Audio(AudioTarget),
    Media,
    Tray(String),
    Dnd,
    Calendar,
}

/// What one chip shows.
#[derive(Debug, Clone, PartialEq)]
pub struct ChipView {
    pub id: String,
    pub text: String,
    /// Template for a stable width (digits → 0).
    pub tabular: bool,
    pub color: Rgb,
    pub bold: bool,
    pub fixed: Option<f64>,
    pub kind: ChipKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChipKind {
    Text(Option<Hit>),
    Tags(Vec<(u8, TagLook)>),
    Separator(SeparatorStyle, f64),
    Tray(Vec<(String, Option<std::sync::Arc<crate::tray::Icon>>, String)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TagLook {
    Active,
    Occupied,
    Urgent,
    Empty,
}

fn digits_to_zero(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_digit() { '0' } else { c })
        .collect()
}

fn hash_of(v: &impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

impl ChipView {
    fn content_hash(&self) -> u64 {
        let kind = match &self.kind {
            ChipKind::Text(hit) => format!("t{hit:?}"),
            ChipKind::Tags(t) => format!("g{t:?}"),
            ChipKind::Separator(s, w) => format!("s{s:?}{w}"),
            ChipKind::Tray(items) => items
                .iter()
                .map(|(id, icon, name)| {
                    format!(
                        "{id}:{}:{name}",
                        icon.as_ref()
                            .map(|i| std::sync::Arc::as_ptr(i) as usize)
                            .unwrap_or(0)
                    )
                })
                .collect::<Vec<_>>()
                .join(","),
        };
        hash_of(&(
            &self.text,
            self.color.0,
            self.color.1,
            self.color.2,
            self.bold,
            kind,
        ))
    }
}

fn text_chip(chip: &Chip, text: String, color: Rgb, hit: Option<Hit>, tabular: bool) -> ChipView {
    ChipView {
        id: chip.id.clone(),
        text,
        tabular,
        color,
        bold: false,
        fixed: chip.options.width.map(|w| w as f64),
        kind: ChipKind::Text(hit),
    }
}

fn percent(v: f64) -> String {
    format!("{:>3.0}%", (v * 100.0).clamp(0.0, 999.0))
}

fn memory_label(total_kb: u64, avail_kb: u64) -> String {
    let used_gb = total_kb.saturating_sub(avail_kb) as f64 / 1_048_576.0;
    format!("\u{efc5} {:.1}GB", used_gb)
}

const MPRIS_MAX_CHARS: usize = 32;
const FOCUS_MAX_CHARS: usize = 36;

fn truncate_chars(s: &str, max: usize) -> String {
    let clean = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        return clean;
    }
    if max <= 1 {
        return "…".into();
    }
    let prefix: String = clean.chars().take(max - 1).collect();
    format!("{}…", prefix.trim_end())
}

fn mpris_label(icon: &str, artist: &str, title: &str) -> String {
    let raw = if artist.trim().is_empty() {
        title.to_owned()
    } else if title.trim().is_empty() {
        artist.to_owned()
    } else {
        format!("{artist} – {title}")
    };
    let body = truncate_chars(&raw, MPRIS_MAX_CHARS);
    if body.is_empty() {
        icon.to_owned()
    } else {
        format!("{icon} {body}")
    }
}

/// Build the chips of one output from the shared state.
pub fn chip_views(app: &App, output: &str) -> [Vec<ChipView>; 3] {
    let p = &app.palette;
    let dim = p.fg.mix(p.bg, 0.45);
    let d = &app.collectors.data;
    let mut out: [Vec<ChipView>; 3] = Default::default();
    for (zi, zone) in [Zone::Left, Zone::Center, Zone::Right]
        .into_iter()
        .enumerate()
    {
        for chip in app
            .settings
            .bar_layout
            .zone(zone)
            .iter()
            .filter(|c| c.enabled)
        {
            let fmt = chip.options.format.as_deref();
            let view = match chip.module {
                Module::Tags => {
                    // Strictly this output's tags: never another monitor's.
                    let own = app.mango.tags_of(output);
                    let tags: Vec<(u8, TagLook)> = (1..=9u8)
                        .map(|i| {
                            let t = own.and_then(|ts| ts.iter().find(|t| t.index == i));
                            let look = match t {
                                Some(t) if t.is_urgent => TagLook::Urgent,
                                Some(t) if t.is_active => TagLook::Active,
                                Some(t) if t.client_count > 0 => TagLook::Occupied,
                                _ => TagLook::Empty,
                            };
                            (i, look)
                        })
                        .collect();
                    Some(ChipView {
                        id: chip.id.clone(),
                        text: String::new(),
                        tabular: false,
                        color: p.fg,
                        bold: false,
                        fixed: Some(TAG_CELL * 9.0),
                        kind: ChipKind::Tags(tags),
                    })
                }
                Module::Separator => {
                    let style = chip.options.style.unwrap_or(SeparatorStyle::Line);
                    let w = chip.options.width.unwrap_or(9) as f64;
                    Some(ChipView {
                        id: chip.id.clone(),
                        text: String::new(),
                        tabular: false,
                        color: dim,
                        bold: false,
                        fixed: Some(w),
                        kind: ChipKind::Separator(style, w),
                    })
                }
                Module::Audio | Module::Mic => {
                    let (target, dev, icon_on, icon_off) = if chip.module == Module::Audio {
                        (
                            AudioTarget::Sink,
                            app.audio.state.default_sink(),
                            "\u{f028}",
                            "\u{f0581}",
                        )
                    } else {
                        (
                            AudioTarget::Source,
                            app.audio.state.default_source(),
                            "\u{f130}",
                            "\u{f131}",
                        )
                    };
                    let (text, color) = match dev {
                        Some(d) if d.mute => (format!("{icon_off} {}", percent(d.volume)), dim),
                        Some(d) => (format!("{icon_on} {}", percent(d.volume)), p.fg),
                        None => (format!("{icon_off}  --%"), dim),
                    };
                    Some(text_chip(chip, text, color, Some(Hit::Audio(target)), true))
                }
                Module::Cpu => d.cpu.map(|v| {
                    text_chip(
                        chip,
                        format!("\u{f4bc} {}", percent(v / 100.0)),
                        p.fg,
                        None,
                        true,
                    )
                }),
                Module::Memory => d.memory.map(|(total, avail)| {
                    text_chip(chip, memory_label(total, avail), p.fg, None, true)
                }),
                Module::Temperature => d.temperature.map(|c| {
                    text_chip(
                        chip,
                        format!("\u{f2c9} {:>3.0}°C", c),
                        if c >= 85.0 { p.urgent } else { p.fg },
                        None,
                        true,
                    )
                }),
                Module::Network => Some(match d.net.primary() {
                    Some((iface, addr)) => {
                        let (icon, name) = network_label(
                            d.net.wireless(&iface),
                            d.net_name.as_ref().filter(|n| n.iface == iface),
                            &iface,
                        );
                        // Name only by default; rates/IP need an explicit format.
                        let text = match fmt {
                            Some(f) => victoria_common::config::render_template(f, |k| {
                                Some(match k {
                                    "icon" => icon.to_owned(),
                                    "name" => name.clone(),
                                    "ifname" => iface.clone(),
                                    "ipv4" => {
                                        format!("{}.{}.{}.{}", addr[0], addr[1], addr[2], addr[3])
                                    }
                                    "down" => {
                                        d.net_rates.map(|r| human_rate(r.0)).unwrap_or_default()
                                    }
                                    "up" => {
                                        d.net_rates.map(|r| human_rate(r.1)).unwrap_or_default()
                                    }
                                    _ => return None,
                                })
                            }),
                            None => format!("{icon} {}", name.chars().take(16).collect::<String>()),
                        };
                        text_chip(chip, text, p.fg, Some(Hit::Script("control", "")), false)
                    }
                    None => text_chip(
                        chip,
                        "\u{f092d} Offline".into(),
                        dim,
                        Some(Hit::Script("control", "")),
                        false,
                    ),
                }),
                Module::Battery => d.battery.as_ref().map(|(pct, status)| {
                    let icon = if status == "Charging" {
                        "\u{f0084}"
                    } else {
                        "\u{f0079}"
                    };
                    let color = if *pct <= 15 && status != "Charging" {
                        p.urgent
                    } else {
                        p.fg
                    };
                    text_chip(chip, format!("{icon} {pct:>3}%"), color, None, true)
                }),
                Module::Keyboard => {
                    let label = crate::mango::layout_label(app.mango.keyboard_layout());
                    (!label.is_empty())
                        .then(|| text_chip(chip, format!("\u{f030c} {label}"), p.fg, None, false))
                }
                Module::Focus => {
                    let title = app
                        .mango
                        .monitor(output)
                        .and_then(|m| m.active_client.as_ref())
                        .map(|c| truncate_chars(&c.title, FOCUS_MAX_CHARS))
                        .unwrap_or_default();
                    (!title.is_empty()).then(|| text_chip(chip, title, p.fg, None, false))
                }
                Module::Mpris => crate::media::active_player(&app.media).map(|pl| {
                    let icon = if pl.playing() { "\u{f04b}" } else { "\u{f04c}" };
                    let text = mpris_label(icon, &pl.artist, &pl.title);
                    text_chip(
                        chip,
                        text,
                        if pl.playing() { p.fg } else { dim },
                        Some(Hit::Media),
                        false,
                    )
                }),
                Module::Cava => (!d.cava.is_empty()).then(|| {
                    let mut v = text_chip(chip, d.cava.clone(), p.accent, None, false);
                    v.fixed = v.fixed.or(Some(f64::NAN));
                    v
                }),
                Module::Clock => {
                    let now = local_now();
                    let alt = app.bars.iter().any(|b| b.name == output && b.alt_clock);
                    let date = match app.settings.date_format.as_str() {
                        "mdy" => "{month}/{day}/{year}",
                        "ymd" => "{year}-{month}-{day}",
                        _ => "{day}/{month}/{year}",
                    };
                    let f = if alt {
                        date
                    } else {
                        fmt.unwrap_or(default_clock_format(
                            app.settings.clock_seconds,
                            app.settings.clock_24h,
                        ))
                    };
                    let text = victoria_common::config::render_template(f, |k| {
                        clock_value(&now, k, app.settings.clock_24h)
                    });
                    Some(text_chip(chip, text, p.fg, Some(Hit::Calendar), true))
                }
                Module::Weather => d
                    .weather
                    .as_ref()
                    .map(|w| text_chip(chip, w.text.clone(), p.fg, None, false)),
                Module::Recording => app
                    .recording
                    .map(|_| text_chip(chip, "● REC".into(), app.palette.urgent, None, false)),
                Module::Notifications => {
                    let (n, dnd) = app
                        .notify
                        .lock()
                        .map(|s| (s.len(), s.dnd))
                        .unwrap_or((0, false));
                    let icon = if dnd { "\u{f009b}" } else { "\u{f009a}" };
                    let text = if n > 0 {
                        format!("{icon} {n}")
                    } else {
                        icon.to_owned()
                    };
                    (dnd || n > 0).then(|| {
                        text_chip(
                            chip,
                            text,
                            if dnd { dim } else { p.fg },
                            Some(Hit::Dnd),
                            false,
                        )
                    })
                }
                Module::Tray => {
                    let items: Vec<_> = app
                        .tray
                        .iter()
                        .filter(|i| i.status != "Passive")
                        .map(|i| (i.id.clone(), i.icon.clone(), i.title.clone()))
                        .collect();
                    (!items.is_empty()).then(|| ChipView {
                        id: chip.id.clone(),
                        text: String::new(),
                        tabular: false,
                        color: p.fg,
                        bold: false,
                        fixed: Some(items.len() as f64 * (ICON_PX + 6.0) - 6.0),
                        kind: ChipKind::Tray(items),
                    })
                }
                Module::ControlCenter => Some(text_chip(
                    chip,
                    "\u{f1de}".into(),
                    p.fg,
                    Some(Hit::Script("control", "")),
                    false,
                )),
                Module::Settings => Some(text_chip(
                    chip,
                    "\u{f013}".into(),
                    p.fg,
                    Some(Hit::Script("settings", "")),
                    false,
                )),
                Module::Power => Some(text_chip(
                    chip,
                    "\u{f011}".into(),
                    p.accent,
                    Some(Hit::Script("logout-confirm", "")),
                    false,
                )),
            };
            if let Some(v) = view {
                out[zi].push(v);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Bars
// ---------------------------------------------------------------------------

struct Inhibitor(ZwpIdleInhibitorV1);
impl Drop for Inhibitor {
    fn drop(&mut self) {
        self.0.destroy();
    }
}
pub fn update_inhibitors(app: &mut App) {
    let enabled = app.quick.extra.get("caffeine") == Some(&serde_json::Value::Bool(true));
    let Some(wl) = &app.wl else { return };
    for b in &mut app.bars {
        if !enabled {
            b.inhibitor.take();
        } else if b.inhibitor.is_none() {
            b.inhibitor = wl.idle_manager.as_ref().map(|mgr| {
                Inhibitor(mgr.create_inhibitor(b.surface.layer.wl_surface(), &wl.qh, ()))
            });
        }
    }
}
pub struct BarSurface {
    inhibitor: Option<Inhibitor>,
    pub output: wl_output::WlOutput,
    pub name: String,
    pub surface: Surface,
    pub top: bool,
    pub margin: u32,
    boxes: Vec<ChipBox>,
    views: Vec<(ChipView, f64, f64, bool)>,
    hits: HitMap<Hit>,
    palette_hash: u64,
    /// Left click on the clock shows the date instead of the time.
    pub alt_clock: bool,
}

impl BarSurface {
    pub fn ready(&self) -> bool {
        self.surface.commits > 0
    }
}

fn create_bar(app: &mut App, output: wl_output::WlOutput) {
    let Some(wl) = app.wl.as_ref() else { return };
    let name = wl
        .outputs
        .info(&output)
        .and_then(|i| i.name)
        .unwrap_or_default();
    let surface = wl.compositor.create_surface(&wl.qh);
    let layer = wl.layer.create_layer_surface(
        &wl.qh,
        surface,
        Layer::Top,
        Some("victoria-bar"),
        Some(&output),
    );
    let bottom = app.settings.bar_position == "bottom";
    let m = app.settings.bar_margin as i32;
    layer.set_anchor(
        if bottom { Anchor::BOTTOM } else { Anchor::TOP } | Anchor::LEFT | Anchor::RIGHT,
    );
    layer.set_size(0, BAR_HEIGHT);
    layer.set_exclusive_zone(BAR_HEIGHT as i32 + m);
    layer.set_margin(m, m, m, m);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.commit();
    let surface = Surface::new(wl, layer);
    app.bars.push(BarSurface {
        inhibitor: None,
        output,
        name,
        surface,
        top: !bottom,
        margin: m as u32,
        boxes: Vec::new(),
        views: Vec::new(),
        hits: HitMap::default(),
        palette_hash: 0,
        alt_clock: false,
    });
    update_inhibitors(app);
}

/// Recreate every bar (position or margin changed).
pub fn rebuild_bars(app: &mut App) {
    let outputs: Vec<wl_output::WlOutput> = app.bars.drain(..).map(|b| b.output).collect();
    for o in outputs {
        create_bar(app, o);
    }
    crate::collectors::refresh_demand(app);
}

fn measure_views(text: &mut TextRenderer, views: &[ChipView], scale: f32) -> Vec<Measure> {
    views
        .iter()
        .map(|v| {
            let px = FONT_PX * scale;
            let natural = if v.text.is_empty() {
                0.0
            } else {
                text.measure(&v.text, px, v.bold) as f64 / scale as f64
            };
            let fixed = match v.fixed {
                Some(f) if f.is_nan() => Some(
                    text.tabular_width(&"█".repeat(v.text.chars().count().max(1)), px, false)
                        as f64
                        / scale as f64
                        + 16.0,
                ),
                Some(f) => Some(f),
                None if v.tabular => Some(
                    text.tabular_width(&digits_to_zero(&v.text), px, v.bold) as f64 / scale as f64
                        + 16.0,
                ),
                None => None,
            };
            let elidable = matches!(v.kind, ChipKind::Text(_)) && v.fixed.is_none() && !v.tabular;
            Measure {
                natural,
                min: if elidable { natural.min(48.0) } else { 0.0 },
                fixed,
            }
        })
        .collect()
}

/// Redraw the bars whose content changed.
pub fn draw_bars(app: &mut App) {
    if app.wl.is_none() {
        return;
    }
    for i in 0..app.bars.len() {
        if !app.bars[i].surface.configured {
            continue;
        }
        let name = app.bars[i].name.clone();
        let zones = chip_views(app, &name);
        let palette_hash = hash_of(&format!("{:?}{}", app.palette, app.settings.opacity));
        let Some(text) = app.text.as_mut() else {
            continue;
        };
        let bar = &mut app.bars[i];
        let scale = bar.surface.scale.factor();
        let scale120 = bar.surface.scale.scale120;
        let measures: [Vec<Measure>; 3] = [0, 1, 2].map(|z| measure_views(text, &zones[z], scale));
        let metrics = ZoneMetrics {
            width: bar.surface.width as f64,
            padding: 8.0,
            spacing: 6.0,
            min_spacing: 2.0,
            chip_padding: 8.0,
        };
        let placed = layout_zones([&measures[0], &measures[1], &measures[2]], metrics);
        let mut views = Vec::new();
        let mut boxes = Vec::new();
        for z in 0..3 {
            for (v, pl) in zones[z].iter().zip(&placed[z]) {
                if pl.hidden {
                    continue;
                }
                let mut v = v.clone();
                if pl.elided {
                    let px = FONT_PX * scale;
                    let max = (pl.w - 16.0) * scale as f64;
                    v.text = elide(&v.text, max, |s| text.measure(s, px, v.bold) as f64);
                }
                boxes.push(ChipBox {
                    id: v.id.clone(),
                    x: pl.x,
                    w: pl.w,
                    content: v.content_hash(),
                });
                views.push((v, pl.x, pl.w, pl.elided));
            }
        }
        let mut damage = diff_chips(&bar.boxes, &boxes, BAR_HEIGHT as f64, scale120);
        if palette_hash != bar.palette_hash {
            bar.palette_hash = palette_hash;
            if let Some(c) = bar.surface.canvas.as_mut() {
                c.damage_all();
            }
            damage = Region::new();
        }
        if let Some(c) = bar.surface.canvas.as_mut() {
            c.damage(&damage);
        }
        bar.boxes = boxes;
        bar.views = views;
        bar.hits.clear();
        for (v, x, w, _) in &bar.views {
            match &v.kind {
                ChipKind::Tags(tags) => {
                    for (k, (idx, _)) in tags.iter().enumerate() {
                        bar.hits.push(
                            RectF::new(x + k as f64 * TAG_CELL, 0.0, TAG_CELL, BAR_HEIGHT as f64),
                            Hit::Tag(*idx),
                        );
                    }
                }
                ChipKind::Tray(items) => {
                    for (k, (id, _, _)) in items.iter().enumerate() {
                        bar.hits.push(
                            RectF::new(
                                x + k as f64 * (ICON_PX + 6.0),
                                0.0,
                                ICON_PX + 6.0,
                                BAR_HEIGHT as f64,
                            ),
                            Hit::Tray(id.clone()),
                        );
                    }
                }
                ChipKind::Text(Some(hit)) => bar
                    .hits
                    .push(RectF::new(*x, 0.0, *w, BAR_HEIGHT as f64), hit.clone()),
                _ => {}
            }
        }
        let Some(wl) = app.wl.as_ref() else { return };
        let palette = &app.palette;
        let opacity = app.settings.opacity as f32;
        let views = &bar.views;
        bar.surface.present(&wl.qh, &wl.shm, |canvas| {
            canvas.clear(palette.bg.color(opacity));
            for (v, x, w, _) in views {
                paint_chip(canvas, text, palette, v, *x, *w);
            }
        });
    }
    app.check_ready();
}

fn paint_chip(
    canvas: &mut Canvas<'_>,
    text: &mut TextRenderer,
    p: &Palette,
    v: &ChipView,
    x: f64,
    w: f64,
) {
    let s = canvas.scale;
    let h = BAR_HEIGHT as f32;
    let span = RectF::new(x - 1.0, 0.0, w + 2.0, h as f64).to_physical((s * 120.0).round() as u32);
    if !canvas.needs(&span) {
        return;
    }
    match &v.kind {
        ChipKind::Separator(style, _) => {
            if *style == SeparatorStyle::Line {
                let cx = (x + w / 2.0) as f32;
                canvas.fill_rect(
                    (cx - 0.5) * s,
                    8.0 * s,
                    1.0 * s,
                    (h - 16.0) * s,
                    v.color.color(0.8),
                );
            }
        }
        ChipKind::Tags(tags) => {
            for (k, (idx, look)) in tags.iter().enumerate() {
                let cx = x as f32 + k as f32 * TAG_CELL as f32;
                let style = tag_style(*look);
                let pill = style.pill.map(|(accent, a)| {
                    let base = match accent {
                        TagFill::Accent => p.accent,
                        TagFill::Urgent => p.urgent,
                        TagFill::Fg => p.fg,
                    };
                    base.color(a)
                });
                let fgc = if style.on_pill {
                    p.bg.color(1.0)
                } else {
                    p.fg.color(style.fg_alpha)
                };
                if let Some(c) = pill {
                    canvas.fill_rounded(
                        (cx + 2.0) * s,
                        4.0 * s,
                        (TAG_CELL as f32 - 4.0) * s,
                        (h - 8.0) * s,
                        (h - 8.0) / 2.0 * s,
                        c,
                    );
                }
                let label = idx.to_string();
                let shaped = text.shape(&label, FONT_PX * s, style.bold);
                // Always vertically centred: no dot under occupied tags.
                let tx = cx * s + ((TAG_CELL as f32 * s) - shaped.width) / 2.0;
                let ty = (h * s - shaped.height) / 2.0;
                text.draw(
                    &mut canvas.pixmap,
                    canvas.region,
                    &shaped,
                    tx.round(),
                    ty.round(),
                    fgc,
                );
            }
        }
        ChipKind::Tray(items) => {
            for (k, (_, icon, _)) in items.iter().enumerate() {
                let ix = x + k as f64 * (ICON_PX + 6.0) + 3.0;
                let iy = (BAR_HEIGHT as f64 - ICON_PX) / 2.0;
                match icon {
                    Some(icon) => {
                        draw_icon(canvas, icon.width, icon.height, &icon.rgba, ix, iy, ICON_PX)
                    }
                    None => canvas.fill_rounded(
                        ix as f32 * s,
                        iy as f32 * s,
                        ICON_PX as f32 * s,
                        ICON_PX as f32 * s,
                        4.0 * s,
                        p.fg.color(0.4),
                    ),
                }
            }
        }
        ChipKind::Text(_) => {
            let shaped = text.shape(&v.text, FONT_PX * s, v.bold);
            let inner = (w as f32 - 16.0).max(0.0) * s;
            // Tabular chips: right-aligned inside their stable box.
            let offset = if v.tabular || v.fixed.is_some() {
                (inner - shaped.width).max(0.0)
            } else {
                0.0
            };
            let tx = (x as f32 + 8.0) * s + offset;
            let ty = (h * s - shaped.height) / 2.0;
            text.draw(
                &mut canvas.pixmap,
                canvas.region,
                &shaped,
                tx.round(),
                ty.round(),
                v.color.color(1.0),
            );
        }
    }
}

/// Straight RGBA → premultiplied pixmap, scaled into a `size` logical box.
fn draw_icon(
    canvas: &mut Canvas<'_>,
    width: u32,
    height: u32,
    rgba: &[u8],
    x: f64,
    y: f64,
    size: f64,
) {
    let Some(mut pm) = Pixmap::new(width.max(1), height.max(1)) else {
        return;
    };
    if rgba.len() < (width * height * 4) as usize {
        return;
    }
    for (dst, src) in pm.pixels_mut().iter_mut().zip(rgba.chunks_exact(4)) {
        let c = tiny_skia::ColorU8::from_rgba(src[0], src[1], src[2], src[3]);
        *dst = c.premultiply();
    }
    let s = canvas.scale;
    let fit = (size as f32 * s) / width.max(height) as f32;
    let t = Transform::from_scale(fit, fit).post_translate(x as f32 * s, y as f32 * s);
    let paint = PixmapPaint {
        quality: FilterQuality::Bilinear,
        ..PixmapPaint::default()
    };
    canvas
        .pixmap
        .draw_pixmap(0, 0, pm.as_ref(), &paint, t, Some(canvas.mask));
}

fn bar_click(app: &mut App, hit: Hit, button: Button, x: f64, y: f64, output: &str) {
    use victoria_common::ipc::PanelKind;
    // Same mapping as the Quickshell bar: left acts, right opens the panel.
    let panel = match &hit {
        Hit::Script("control", _) => Some((PanelKind::Control, None)),
        Hit::Dnd if button == Button::Left => Some((PanelKind::Control, None)),
        Hit::Calendar if button == Button::Right => Some((PanelKind::Calendar, None)),
        Hit::Audio(t) if button == Button::Right => Some((PanelKind::Mixer, Some(t.as_str()))),
        Hit::Media if button == Button::Right => Some((PanelKind::Media, None)),
        Hit::Tray(id)
            if button == Button::Right
                || app
                    .tray
                    .iter()
                    .any(|i| &i.id == id && i.item_is_menu && button == Button::Left) =>
        {
            Some((PanelKind::Tray, Some(id.as_str())))
        }
        _ => None,
    };
    if let Some((kind, view)) = panel {
        if crate::server::open_panel(
            app,
            kind,
            Some(output),
            Some((x as i32, y as i32)),
            None,
            view,
        )
        .is_ok()
        {
            return;
        }
    }
    match hit {
        Hit::Tag(index) => {
            let toggle = !matches!(button, Button::Left);
            for argv in crate::mango::tag_commands(output, index, toggle) {
                let _ = crate::spawn_argv(app, &argv);
            }
        }
        Hit::Script(action, _) => {
            let script = victoria_common::paths::scripts_dir().join("victoria-action.sh");
            let _ = crate::spawn_argv(app, &[script.to_string_lossy().into_owned(), action.into()]);
        }
        Hit::Calendar => match button {
            Button::Left => {
                if let Some(b) = app.bars.iter_mut().find(|b| b.name == output) {
                    b.alt_clock = !b.alt_clock;
                }
                app.bar_changed();
            }
            _ => {
                let script = victoria_common::paths::scripts_dir().join("calendar.sh");
                let _ = crate::spawn_argv(app, &[script.to_string_lossy().into_owned()]);
            }
        },
        Hit::Audio(target) => match button {
            Button::Left => {
                let muted = match target {
                    AudioTarget::Sink => app.audio.state.default_sink().map(|d| d.mute),
                    _ => app.audio.state.default_source().map(|d| d.mute),
                };
                if let Some(m) = muted {
                    app.audio_internal(|a, r| a.set_mute(target, AudioId::Default, !m, r));
                }
            }
            _ => {
                let script = victoria_common::paths::scripts_dir().join("victoria-action.sh");
                let _ = crate::spawn_argv(
                    app,
                    &[script.to_string_lossy().into_owned(), "mixer".into()],
                );
            }
        },
        Hit::Media => {
            let action = match button {
                Button::Middle => MediaAction::Previous,
                _ => MediaAction::PlayPause,
            };
            app.dbus
                .send(crate::DbusCmd::Media(crate::media::MediaCmd::Action {
                    player: None,
                    action,
                    reply: None,
                }));
        }
        Hit::Tray(id) => {
            let kind = match button {
                Button::Right => crate::tray::Click::Context,
                Button::Middle => crate::tray::Click::Secondary,
                _ => crate::tray::Click::Primary,
            };
            app.dbus
                .send(crate::DbusCmd::Tray(crate::tray::TrayCmd::Activate {
                    id,
                    x: x as i32,
                    y: y as i32,
                    kind,
                }));
        }
        Hit::Dnd => {
            let on = !app.quick.dnd;
            let _ = crate::config::quick_set(app, "dnd", serde_json::Value::Bool(on));
        }
    }
}

/// One wheel step changes the volume by 2 %.
pub const VOLUME_STEP: f64 = 0.02;

pub fn stepped_volume(volume: f64, steps: i32) -> f64 {
    (volume - steps as f64 * VOLUME_STEP).clamp(0.0, 1.0)
}

fn bar_scroll(app: &mut App, hit: Hit, steps: i32) {
    match hit {
        Hit::Audio(target) => {
            let dev = match target {
                AudioTarget::Sink => app.audio.state.default_sink(),
                _ => app.audio.state.default_source(),
            };
            if let Some(d) = dev {
                let v = stepped_volume(d.volume, steps);
                app.audio_internal(|a, r| a.set_volume(target, AudioId::Default, v, r));
            }
        }
        Hit::Media => {
            let action = if steps > 0 {
                MediaAction::Next
            } else {
                MediaAction::Previous
            };
            app.dbus
                .send(crate::DbusCmd::Media(crate::media::MediaCmd::Action {
                    player: None,
                    action,
                    reply: None,
                }));
        }
        Hit::Tray(id) => app
            .dbus
            .send(crate::DbusCmd::Tray(crate::tray::TrayCmd::Scroll {
                id,
                delta: steps * 120,
            })),
        Hit::Tag(_) => {
            let cmd = if steps > 0 {
                "viewtoright"
            } else {
                "viewtoleft"
            };
            let _ = crate::spawn_argv(app, &["mmsg".into(), "dispatch".into(), cmd.into()]);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Notification popups
// ---------------------------------------------------------------------------

pub const POPUP_WIDTH_MIN: u32 = 280;
const POPUP_ENTRY_H: f64 = 76.0;
const POPUP_GAP: f64 = 8.0;

#[derive(Default)]
pub struct Popups {
    pub surface: Option<Surface>,
    ids: Vec<u32>,
    hits: HitMap<(u32, bool)>,
    hovered: bool,
    expire: Option<RegistrationToken>,
}

/// The store changed: show, resize or destroy the popup surface.
pub fn update_popups(app: &mut App) {
    let (ids, deadline) = match app.notify.lock() {
        Ok(store) => (
            store.popups().iter().map(|e| e.id).collect::<Vec<u32>>(),
            store.next_deadline(),
        ),
        Err(_) => return,
    };
    schedule_expire(app, deadline);
    let Some(wl) = app.wl.as_ref() else { return };
    if ids.is_empty() {
        app.popups.surface = None;
        app.popups.ids.clear();
        app.popups.hovered = false;
        return;
    }
    let width = app.settings.notification_width.max(POPUP_WIDTH_MIN);
    let height = (ids.len() as f64 * (POPUP_ENTRY_H + POPUP_GAP) - POPUP_GAP) as u32;
    if app.popups.surface.is_none() {
        let surface = wl.compositor.create_surface(&wl.qh);
        let output = app
            .mango
            .active_monitor()
            .and_then(|m| app.bars.iter().find(|b| b.name == m.name))
            .map(|b| b.output.clone());
        let layer = wl.layer.create_layer_surface(
            &wl.qh,
            surface,
            Layer::Overlay,
            Some("victoria-notifications"),
            output.as_ref(),
        );
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        app.popups.surface = Some(Surface::new(wl, layer));
    }
    let pos = app.settings.notification_position.as_str();
    let Some(s) = app.popups.surface.as_mut() else {
        return;
    };
    let mut anchor = if pos.starts_with("bottom") {
        Anchor::BOTTOM
    } else {
        Anchor::TOP
    };
    anchor |= if pos.ends_with("left") {
        Anchor::LEFT
    } else if pos.ends_with("center") {
        Anchor::empty()
    } else {
        Anchor::RIGHT
    };
    s.layer.set_anchor(anchor);
    s.layer.set_margin(10, 10, 10, 10);
    s.layer.set_size(width, height);
    if (s.width, s.height) != (width, height) || ids != app.popups.ids {
        if let Some(c) = s.canvas.as_mut() {
            c.damage_all();
        }
        s.dirty = true;
    }
    if !s.configured {
        s.layer.commit();
    }
    app.popups.ids = ids;
    draw_popups(app);
}

fn schedule_expire(app: &mut App, deadline: Option<Instant>) {
    if let Some(t) = app.popups.expire.take() {
        app.handle.remove(t);
    }
    let Some(at) = deadline else { return };
    let delay = at.saturating_duration_since(Instant::now()) + Duration::from_millis(5);
    app.popups.expire = app
        .handle
        .insert_source(Timer::from_duration(delay), |_, _, app: &mut App| {
            app.popups.expire = None;
            app.expire_notifications();
            TimeoutAction::Drop
        })
        .ok();
}

pub fn draw_popups(app: &mut App) {
    let Some(wl) = app.wl.as_ref() else { return };
    let Some(text) = app.text.as_mut() else {
        return;
    };
    let Some(s) = app.popups.surface.as_mut() else {
        return;
    };
    if !s.dirty {
        return;
    }
    let p = &app.palette;
    let entries: Vec<crate::notify::Entry> = match app.notify.lock() {
        Ok(store) => store.popups().into_iter().cloned().collect(),
        Err(_) => return,
    };
    let width = s.width as f64;
    app.popups.hits.clear();
    for (k, e) in entries.iter().enumerate() {
        let y = k as f64 * (POPUP_ENTRY_H + POPUP_GAP);
        app.popups.hits.push(
            RectF::new(0.0, y, width, POPUP_ENTRY_H),
            (e.id, e.has_default_action()),
        );
    }
    let radius = 12.0;
    let images = app.settings.notification_images;
    s.present(&wl.qh, &wl.shm, |c| {
        c.clear(Color::TRANSPARENT);
        let sc = c.scale;
        for (k, e) in entries.iter().enumerate() {
            let y = k as f32 * (POPUP_ENTRY_H + POPUP_GAP) as f32;
            let border = if e.urgency >= 2 { p.urgent } else { p.accent };
            c.fill_rounded(
                0.0,
                y * sc,
                width as f32 * sc,
                POPUP_ENTRY_H as f32 * sc,
                radius * sc,
                border.color(0.9),
            );
            c.fill_rounded(
                sc,
                (y + 1.0) * sc,
                (width as f32 - 2.0) * sc,
                (POPUP_ENTRY_H as f32 - 2.0) * sc,
                (radius - 1.0) * sc,
                p.bg.color(0.97),
            );
            let mut tx = 14.0f64;
            if let (true, Some(img)) = (images, &e.image) {
                draw_icon(
                    c,
                    img.width,
                    img.height,
                    &img.rgba,
                    12.0,
                    y as f64 + 14.0,
                    48.0,
                );
                tx = 70.0;
            }
            let max = (width - tx - 14.0) * sc as f64;
            let summary = elide(&e.summary, max, |t| text.measure(t, 14.0 * sc, true) as f64);
            let shaped = text.shape(&summary, 14.0 * sc, true);
            text.draw(
                &mut c.pixmap,
                c.region,
                &shaped,
                (tx as f32 * sc).round(),
                ((y + 12.0) * sc).round(),
                p.fg.color(1.0),
            );
            let body_line = e.body.lines().next().unwrap_or("");
            let body = elide(body_line, max, |t| text.measure(t, 12.0 * sc, false) as f64);
            let shaped = text.shape(&body, 12.0 * sc, false);
            text.draw(
                &mut c.pixmap,
                c.region,
                &shaped,
                (tx as f32 * sc).round(),
                ((y + 36.0) * sc).round(),
                p.fg.mix(p.bg, 0.3).color(1.0),
            );
            let app_line = elide(&e.app_name, max, |t| {
                text.measure(t, 10.0 * sc, false) as f64
            });
            let shaped = text.shape(&app_line, 10.0 * sc, false);
            text.draw(
                &mut c.pixmap,
                c.region,
                &shaped,
                (tx as f32 * sc).round(),
                ((y + 56.0) * sc).round(),
                p.fg.mix(p.bg, 0.55).color(1.0),
            );
        }
    });
}

fn popup_pointer(app: &mut App, ev: &PointerEvent) {
    let (x, y) = ev.position;
    match ev.kind {
        PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
            if !app.popups.hovered {
                app.popups.hovered = true;
                let now = Instant::now();
                if let Ok(mut store) = app.notify.lock() {
                    for id in &app.popups.ids {
                        store.pause(*id, now);
                    }
                }
                schedule_expire(app, None);
            }
        }
        PointerEventKind::Leave { .. } => {
            app.popups.hovered = false;
            let now = Instant::now();
            let deadline = match app.notify.lock() {
                Ok(mut store) => {
                    for id in &app.popups.ids {
                        store.resume(*id, now);
                    }
                    store.next_deadline()
                }
                Err(_) => None,
            };
            schedule_expire(app, deadline);
        }
        PointerEventKind::Release { button, .. } => {
            if let Some((id, default)) = app.popups.hits.find(x, y) {
                if Button::from_linux(button) == Button::Left && default {
                    let _ = app.notification_action(id, "default");
                } else {
                    let _ = app.notification_close(id);
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

impl App {
    fn surface_mut(&mut self, s: &wl_surface::WlSurface) -> Option<&mut Surface> {
        if let Some(b) = self.bars.iter_mut().find(|b| b.surface.is(s)) {
            return Some(&mut b.surface);
        }
        if let Some(p) = self.popups.surface.as_mut().filter(|p| p.is(s)) {
            return Some(p);
        }
        self.osd.surface.as_mut().filter(|o| o.is(s))
    }

    fn redraw_surface(&mut self, s: &wl_surface::WlSurface) {
        if self.bars.iter().any(|b| b.surface.is(s)) {
            draw_bars(self);
        } else if self.popups.surface.as_ref().is_some_and(|p| p.is(s)) {
            draw_popups(self);
        } else if self.osd.surface.as_ref().is_some_and(|o| o.is(s)) {
            crate::osd::draw(self);
        }
    }
}

impl ScaleHandler for App {
    fn preferred_scale(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        scale120: u32,
    ) {
        if let Some(s) = self.surface_mut(surface) {
            if s.scale.set_fractional(scale120) {
                if let Some(c) = s.canvas.as_mut() {
                    c.damage_all();
                }
                s.dirty = true;
                for b in &mut self.bars {
                    b.boxes.clear();
                }
                self.redraw_surface(surface);
            }
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if let Some(s) = self.surface_mut(surface) {
            if s.scale.set_integer(factor) {
                if let Some(c) = s.canvas.as_mut() {
                    c.damage_all();
                }
                s.dirty = true;
                self.redraw_surface(surface);
            }
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        let dirty = match self.surface_mut(surface) {
            Some(s) => {
                s.frame_pending = false;
                s.dirty || s.canvas.as_ref().is_some_and(|c| c.has_pending())
            }
            None => false,
        };
        if dirty {
            self.redraw_surface(surface);
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.wl.as_mut().expect("wayland").outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        create_bar(self, output);
        crate::collectors::refresh_demand(self);
    }

    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let name = self
            .wl
            .as_ref()
            .and_then(|wl| wl.outputs.info(&output))
            .and_then(|i| i.name)
            .unwrap_or_default();
        if let Some(b) = self.bars.iter_mut().find(|b| b.output == output) {
            if b.name != name {
                b.name = name;
                b.boxes.clear();
                self.bar_changed();
            }
        }
    }

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.bars.retain(|b| b.output != output);
        crate::collectors::refresh_demand(self);
        self.check_ready();
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        let s = layer.wl_surface();
        if let Some(pos) = self.bars.iter().position(|b| b.surface.is(s)) {
            let output = self.bars.remove(pos).output;
            create_bar(self, output);
        } else if self.popups.surface.as_ref().is_some_and(|p| p.is(s)) {
            self.popups.surface = None;
        } else if self.osd.surface.as_ref().is_some_and(|o| o.is(s)) {
            self.osd.surface = None;
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let s = layer.wl_surface().clone();
        let osd = self.osd.surface.as_ref().is_some_and(|o| o.is(&s));
        if let Some(surface) = self.surface_mut(&s) {
            let (w, h) = configure.new_size;
            if w > 0 {
                surface.width = w;
            }
            if h > 0 {
                surface.height = h;
            }
            if surface.width == 0 {
                surface.width = 400;
            }
            if surface.height == 0 {
                surface.height = BAR_HEIGHT;
            }
            surface.configured = true;
            surface.dirty = true;
            if let Some(c) = surface.canvas.as_mut() {
                c.damage_all();
            }
            if osd {
                // Click-through: an empty input region.
                if let Some(wl) = self.wl.as_ref() {
                    if let Ok(region) = WlRegion::new(&wl.compositor) {
                        s.set_input_region(Some(region.wl_region()));
                    }
                }
            }
        }
        for b in &mut self.bars {
            if b.surface.is(&s) {
                b.boxes.clear();
            }
        }
        self.redraw_surface(&s);
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.wl.as_mut().expect("wayland").seat
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        let Some(wl) = self.wl.as_mut() else { return };
        if capability == Capability::Pointer && wl.pointer.is_none() {
            wl.pointer = wl.seat.get_pointer(qh, &seat).ok();
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        let Some(wl) = self.wl.as_mut() else { return };
        if capability == Capability::Pointer {
            if let Some(p) = wl.pointer.take() {
                p.release();
            }
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for ev in events {
            if self
                .popups
                .surface
                .as_ref()
                .is_some_and(|p| p.is(&ev.surface))
            {
                popup_pointer(self, ev);
                continue;
            }
            let Some(idx) = self.bars.iter().position(|b| b.surface.is(&ev.surface)) else {
                continue;
            };
            let (x, y) = ev.position;
            if let Some(wl) = self.wl.as_mut() {
                wl.pos = PointerPos { x, y, inside: true };
                wl.pointer_on = Some(ev.surface.clone());
            }
            match &ev.kind {
                PointerEventKind::Leave { .. } => {
                    if let Some(wl) = self.wl.as_mut() {
                        wl.pos.inside = false;
                        wl.pointer_on = None;
                    }
                }
                PointerEventKind::Release { button, .. } => {
                    let hit = self.bars[idx].hits.find(x, y);
                    let name = self.bars[idx].name.clone();
                    if let Some(hit) = hit {
                        bar_click(self, hit, Button::from_linux(*button), x, y, &name);
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let steps = match self.wl.as_mut() {
                        Some(wl) => {
                            wl.scroll
                                .feed(vertical.discrete, vertical.absolute, vertical.stop)
                        }
                        None => 0,
                    };
                    if steps != 0 {
                        if let Some(hit) = self.bars[idx].hits.find(x, y) {
                            bar_scroll(self, hit, steps);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.wl.as_mut().expect("wayland").shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.wl.as_mut().expect("wayland").registry
    }
    registry_handlers![OutputState, SeatState];
}

sctk::delegate_compositor!(App);
sctk::delegate_output!(App);
sctk::delegate_layer!(App);
sctk::delegate_seat!(App);
sctk::delegate_pointer!(App);
sctk::delegate_shm!(App);
sctk::delegate_registry!(App);
victoria_ui::delegate_scale!(App);

#[derive(Debug, Clone, Copy, PartialEq)]
enum TagFill {
    Accent,
    Urgent,
    Fg,
}
/// How one workspace number is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TagStyle {
    pill: Option<(TagFill, f32)>,
    /// Number in `bg` on a solid pill.
    on_pill: bool,
    fg_alpha: f32,
    bold: bool,
}
/// Four unmistakable states on any palette, without dots: solid accent pill
/// (active), solid urgent pill, bold full-fg number on a faint pill
/// (occupied) and a dim number (empty).
fn tag_style(look: TagLook) -> TagStyle {
    match look {
        TagLook::Active => TagStyle {
            pill: Some((TagFill::Accent, 1.0)),
            on_pill: true,
            fg_alpha: 1.0,
            bold: true,
        },
        TagLook::Urgent => TagStyle {
            pill: Some((TagFill::Urgent, 1.0)),
            on_pill: true,
            fg_alpha: 1.0,
            bold: true,
        },
        TagLook::Occupied => TagStyle {
            pill: Some((TagFill::Fg, 0.08)),
            on_pill: false,
            fg_alpha: 1.0,
            bold: true,
        },
        TagLook::Empty => TagStyle {
            pill: None,
            on_pill: false,
            fg_alpha: 0.32,
            bold: false,
        },
    }
}

/// Icon and text of the network chip: on a cable (also a bridge over the
/// NIC) it says "Wired", never a Wi-Fi SSID that happens to be up as well.
fn network_label(
    wireless: bool,
    nm: Option<&crate::nm::NetName>,
    iface: &str,
) -> (&'static str, String) {
    if wireless {
        (
            "\u{f0928}",
            nm.map(|n| n.name.clone())
                .unwrap_or_else(|| iface.to_owned()),
        )
    } else {
        ("\u{f0200}", "Wired".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupied_tags_have_no_dot_and_stay_distinct() {
        let occupied = tag_style(TagLook::Occupied);
        let empty = tag_style(TagLook::Empty);
        assert!(occupied.bold && occupied.fg_alpha == 1.0 && !occupied.on_pill);
        assert!(matches!(occupied.pill, Some((TagFill::Fg, a)) if a < 0.15));
        assert!(!empty.bold && empty.pill.is_none() && empty.fg_alpha < 0.4);
        assert_eq!(
            tag_style(TagLook::Active).pill,
            Some((TagFill::Accent, 1.0))
        );
        assert_eq!(
            tag_style(TagLook::Urgent).pill,
            Some((TagFill::Urgent, 1.0))
        );
    }

    #[test]
    fn wired_network_never_shows_an_ssid() {
        let wifi = crate::nm::NetName {
            iface: "wlan0".into(),
            name: "HomeWiFi".into(),
            wireless: true,
        };
        assert_eq!(
            network_label(false, None, "br0"),
            ("\u{f0200}", "Wired".into())
        );
        assert_eq!(
            network_label(true, Some(&wifi), "wlan0"),
            ("\u{f0928}", "HomeWiFi".into())
        );
        assert_eq!(network_label(true, None, "wlan0").1, "wlan0");
    }

    #[test]
    fn palette_from_css() {
        let css = "@define-color background #101010;\n@define-color foreground #eeeeee;\n@define-color color5 #b18aa6;\n@define-color color1 #aa0000;\n";
        let p = Palette::parse(css, "wallpaper", "#B9413E");
        assert_eq!(p.bg, Rgb(0x10, 0x10, 0x10));
        assert_eq!(p.urgent, Rgb(0xaa, 0, 0));
        assert_eq!(p.accent, Rgb(0xb1, 0x8a, 0xa6).lighter(1.6));
        let fixed = Palette::parse(css, "fixed", "#B9413E");
        assert_eq!(fixed.accent, Rgb(0xb9, 0x41, 0x3e));
    }

    #[test]
    fn volume_step_clamped() {
        assert!((stepped_volume(0.5, -1) - 0.52).abs() < 1e-9);
        assert!((stepped_volume(0.5, 1) - 0.48).abs() < 1e-9);
        assert_eq!(stepped_volume(0.99, -3), 1.0);
        assert_eq!(stepped_volume(0.01, 2), 0.0);
    }

    #[test]
    fn tabular_template() {
        assert_eq!(digits_to_zero("12:34:56"), "00:00:00");
        assert_eq!(digits_to_zero(" 7%"), " 0%");
    }

    #[test]
    fn content_hash_tracks_text() {
        let chip = Chip::new("clock", Module::Clock);
        let a = text_chip(&chip, "12:00".into(), Rgb(1, 2, 3), None, true);
        let mut b = a.clone();
        assert_eq!(a.content_hash(), b.content_hash());
        b.text = "12:01".into();
        assert_ne!(a.content_hash(), b.content_hash());
    }

    #[test]
    fn memory_shown_in_gibibytes() {
        assert_eq!(memory_label(16_777_216, 12_582_912), "\u{efc5} 4.0GB");
        assert_eq!(memory_label(16_000_000, 11_596_000), "\u{efc5} 4.2GB");
        assert_eq!(memory_label(1_000, 2_000), "\u{efc5} 0.0GB");
    }

    #[test]
    fn mpris_and_focus_titles_are_truncated_safely() {
        assert_eq!(truncate_chars("Curto", 10), "Curto");
        assert_eq!(
            truncate_chars("Música   com\nquebra", 32),
            "Música com quebra"
        );
        let long = mpris_label(
            "\u{f04b}",
            "Steve614b",
            "If You See Me Use Ubuntu (Too Late I've Already Deleted Windows) Extended",
        );
        assert!(long.ends_with('…'));
        // Icon + space + at most MPRIS_MAX_CHARS chars.
        assert!(long.chars().count() <= MPRIS_MAX_CHARS + 2);
        assert_eq!(
            mpris_label("\u{f04c}", "", "Só título com acentuação"),
            "\u{f04c} Só título com acentuação"
        );
    }
}

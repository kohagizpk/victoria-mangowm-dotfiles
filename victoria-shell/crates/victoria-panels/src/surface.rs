use super::{Action, Cell, Kind, Model, Options, Result, Slider, Update};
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
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{
        slot::{Buffer, SlotPool},
        Shm, ShmHandler,
    },
};
use smithay_client_toolkit as sctk;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tiny_skia::{Color, Pixmap};
use victoria_common::{
    ipc::PanelKind,
    layout::{elide, RectF, Region},
};
use victoria_ui::{
    input::{Button, ScrollAccumulator},
    palette::{Palette, Rgb},
    shm::{Canvas, RenderOutcome, ShmCanvas},
    surface::{ScaleGlobals, ScaleHandler, SurfaceScale, WpViewport},
    text::TextRenderer,
};

struct Window {
    layer: LayerSurface,
    scale: SurfaceScale,
    canvas: Option<ShmCanvas>,
    configured: bool,
    frame: bool,
}
/// Transparent click catcher under the popup: a press anywhere outside the
/// panel closes it (moving the pointer away never does). One 1×1 ARGB pixel
/// stretched by `wp_viewport`, so it costs 4 bytes of buffer memory.
struct Backdrop {
    layer: LayerSurface,
    viewport: WpViewport,
    pool: SlotPool,
    buffer: Option<Buffer>,
}
impl Backdrop {
    fn configure(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return;
        }
        if self.buffer.is_none() {
            let Ok((buffer, pixel)) = self.pool.create_buffer(
                1,
                1,
                4,
                sctk::reexports::client::protocol::wl_shm::Format::Argb8888,
            ) else {
                return;
            };
            pixel.fill(0);
            self.buffer = Some(buffer);
        }
        let surf = self.layer.wl_surface();
        surf.set_buffer_scale(1);
        self.viewport.set_destination(w as i32, h as i32);
        if let Some(b) = &self.buffer {
            let _ = b.attach_to(surf);
        }
        surf.damage_buffer(0, 0, 1, 1);
        self.layer.commit();
    }
}
impl Drop for Backdrop {
    fn drop(&mut self) {
        self.viewport.destroy();
    }
}
struct State {
    m: Model,
    backdrop: Option<Backdrop>,
    registry: RegistryState,
    outputs: OutputState,
    seat: SeatState,
    shm: Shm,
    window: Option<Window>,
    output: Option<WlOutput>,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    focused: bool,
    text: TextRenderer,
    tiles: Vec<Tile>,
    width: u32,
    height: u32,
    /// Height last requested for a panel that fits its rows (Media).
    fit: u32,
    first: bool,
    started: bool,
    dirty: bool,
    /// Smooth scroll: current and target offsets (logical px).
    scroll: f64,
    target: f64,
    max_scroll: f64,
    drawn_scroll: Option<f64>,
    /// Content-space (y, height) of every row of the last layout.
    spans: Vec<(f64, f64)>,
    selected: (usize, usize),
    /// The keyboard moved the selection: show it as a focus highlight.
    key_nav: bool,
    hover: Option<(usize, usize)>,
    close_hot: bool,
    theme: Theme,
    wheel: ScrollAccumulator,
    drag: Option<(Slider, RectF, Instant, f64)>,
    qh: QueueHandle<Self>,
    trace: Option<PathBuf>,
    presentation: Option<WpPresentation>,
    clock_id: Option<u32>,
}
pub(super) fn stamp(path: &Option<PathBuf>, what: &str) {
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
pub(super) fn run(opts: Options, m: Model, rx: Channel<Update>) -> Result<()> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let layers = LayerShell::bind(&globals, &qh)?;
    let scales = ScaleGlobals::bind(&globals, &qh);
    let (width, height) = match opts.kind {
        PanelKind::Control => (420, 880),
        PanelKind::Calendar => (340, 410),
        PanelKind::Mixer => (420, 560),
        // Horizontal card; the height then fits the rows (`fit_height`).
        PanelKind::Media => (440, 224),
        PanelKind::Tray => (320, 420),
        _ => (520, 480),
    };
    let dir = PathBuf::from("/usr/share/fonts/TTF");
    let files: Vec<PathBuf> = ["Regular", "Bold"]
        .iter()
        .map(|s| dir.join(format!("JetBrainsMonoNerdFont-{s}.ttf")))
        .filter(|f| f.is_file())
        .collect();
    let text = if files.len() == 2 {
        TextRenderer::with_files(&files)
    } else {
        TextRenderer::new()
    };
    let theme = Theme::new(m.palette.clone());
    let mut app = State {
        m,
        backdrop: None,
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seat: SeatState::new(&globals, &qh),
        shm: Shm::bind(&globals, &qh)?,
        window: None,
        output: None,
        keyboard: None,
        pointer: None,
        focused: false,
        text,
        tiles: vec![],
        width,
        height,
        fit: 0,
        first: true,
        started: false,
        dirty: true,
        scroll: 0.,
        target: 0.,
        max_scroll: 0.,
        drawn_scroll: None,
        spans: vec![],
        selected: (0, 0),
        key_nav: false,
        hover: None,
        close_hot: false,
        theme,
        wheel: Default::default(),
        drag: None,
        qh: qh.clone(),
        clock_id: None,
        presentation: globals.bind(&qh, 1..=1, ()).ok(),
        trace: std::env::var_os("VICTORIA_PANEL_TRACE").map(PathBuf::from),
    };
    // Search panels act on the first result: show it as selected.
    app.key_nav = app.m.search();
    queue.roundtrip(&mut app)?;
    let output = match opts.output.as_ref() {
        Some(name) => app
            .outputs
            .outputs()
            .find(|o| app.outputs.info(o).and_then(|i| i.name).as_ref() == Some(name)),
        None => app.outputs.outputs().next(),
    }
    .ok_or("requested output is unavailable")?;
    let info = app.outputs.info(&output);
    let usable = info.and_then(|i| {
        i.logical_size.or_else(|| {
            i.modes.iter().find(|m| m.current).map(|m| {
                (
                    m.dimensions.0 / i.scale_factor.max(1),
                    m.dimensions.1 / i.scale_factor.max(1),
                )
            })
        })
    });
    let (ow, oh) = usable.unwrap_or((1920, 1080));
    app.width = width.min((ow - 8).max(1) as u32);
    app.height = app
        .fit_height()
        .unwrap_or(height)
        .min((oh - 50).max(1) as u32);
    app.fit = app.height;
    let surface = compositor.create_surface(&qh);
    let scale = scales.attach(&surface, &qh);
    let ns = match opts.kind {
        PanelKind::Launcher => "victoria-launcher",
        PanelKind::Clipboard => "victoria-clipboard",
        _ => "victoria-popup",
    };
    let layer = layers.create_layer_surface(&qh, surface, Layer::Overlay, Some(ns), Some(&output));
    layer.set_size(app.width, app.height);
    layer.set_exclusive_zone(-1);
    if opts.anchor.is_some() || !app.m.search() {
        let bottom = app.m.settings()["bar_position"] == "bottom";
        let (x, y) = opts.anchor.unwrap_or((ow, 0));
        let left = (x - app.width as i32 / 2).clamp(4, (ow - app.width as i32 - 4).max(4));
        let margin =
            (if bottom { 32 } else { y.max(32) }).clamp(0, (oh - app.height as i32).max(0));
        layer.set_anchor(Anchor::LEFT | if bottom { Anchor::BOTTOM } else { Anchor::TOP });
        layer.set_margin(
            if bottom { 0 } else { margin },
            0,
            if bottom { margin } else { 0 },
            left,
        );
    }
    layer.set_keyboard_interactivity(if opts.anchor.is_some() {
        KeyboardInteractivity::OnDemand
    } else {
        KeyboardInteractivity::Exclusive
    });
    layer.commit();
    // Below the popup (Top < Overlay) and outside the bar's exclusive zone,
    // so the bar keeps working while a click elsewhere closes the panel.
    let back = compositor.create_surface(&qh);
    if let Some(viewport) = scales.viewport(&back, &qh) {
        match SlotPool::new(4, &app.shm) {
            Ok(pool) => {
                let blayer = layers.create_layer_surface(
                    &qh,
                    back,
                    Layer::Top,
                    Some("victoria-backdrop"),
                    Some(&output),
                );
                blayer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
                blayer.set_exclusive_zone(0);
                blayer.set_keyboard_interactivity(KeyboardInteractivity::None);
                blayer.set_size(0, 0);
                blayer.commit();
                app.backdrop = Some(Backdrop {
                    layer: blayer,
                    viewport,
                    pool,
                    buffer: None,
                });
            }
            Err(_) => viewport.destroy(),
        }
    }
    app.window = Some(Window {
        layer,
        scale,
        canvas: None,
        configured: false,
        frame: false,
    });
    app.output = Some(output);
    let mut ev = EventLoop::try_new()?;
    let handle = ev.handle();
    handle
        .insert_source(rx, |event, _, s: &mut State| {
            if let Event::Msg(msg) = event {
                if let Err(e) = s.m.update(msg) {
                    s.m.error = e.to_string();
                }
                s.dirty = true;
            }
        })
        .map_err(|e| e.to_string())?;
    WaylandSource::new(conn.clone(), queue).insert(handle)?;
    while !app.m.exit {
        if app.dirty {
            app.draw();
        }
        if !app.first && !app.started {
            conn.flush()?;
            app.started = true;
            if let Err(e) = app.m.start() {
                app.m.error = e.to_string();
            }
            app.dirty = true;
            continue;
        }
        conn.flush()?;
        ev.dispatch(None, &mut app)?;
    }
    Ok(())
}
/// Logical side padding of every popup.
const PAD: f64 = 18.;
/// Width of the chevron strip of a split tile (logical px).
const CHEVRON: f64 = 40.;
/// Wheel step of the smooth scroll (logical px).
const WHEEL: f64 = 52.;

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Title,
    Close,
    Query,
    Body,
    Card,
    Footer,
    Scrollbar,
}
#[derive(Clone)]
struct Tile {
    rect: RectF,
    cell: Cell,
    style: Style,
    hot: bool,
    image: Option<Arc<Pixmap>>,
    at: Option<(usize, usize)>,
}
impl Tile {
    fn same(&self, b: &Self) -> bool {
        self.rect == b.rect
            && self.cell == b.cell
            && self.style == b.style
            && self.hot == b.hot
            && match (&self.image, &b.image) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}
/// Opaque colours of the design system, all composited over `palette.bg`
/// (the popup surface is opaque, so translucency is resolved once).
struct Theme {
    p: Palette,
    ink: Rgb,
}
impl Theme {
    fn new(p: Palette) -> Self {
        let ink = p.on_accent();
        Self { p, ink }
    }
    fn fg(&self, a: f32) -> Color {
        self.p.fg.over(self.p.bg, a).color(1.)
    }
    fn ac(&self, a: f32) -> Color {
        self.p.accent.over(self.p.bg, a).color(1.)
    }
    fn bg(&self) -> Color {
        self.p.bg.color(1.)
    }
}
fn cell_height(c: &Cell) -> f64 {
    match &c.kind {
        Kind::Plain if c.image.is_some() => 46.,
        Kind::Plain if c.action == Action::None => 22.,
        Kind::Plain => 38.,
        Kind::Text => 22.,
        Kind::Section if c.label.is_empty() => 9.,
        Kind::Section => 18.,
        Kind::Header(_) => 48.,
        Kind::Icon => 32.,
        Kind::Tile { .. } => 54.,
        Kind::Badge(_) | Kind::Volume { .. } => 48.,
        Kind::Chip(_) => 30.,
        Kind::Square(_) => 64.,
        Kind::Media(_) => 58.,
        Kind::Play(_) => 50.,
        Kind::Note(_) => 50.,
        Kind::Day(true) => 22.,
        Kind::Day(false) => 36.,
        Kind::Month => 36.,
        Kind::Item { .. } => 44.,
        Kind::Tab => 34.,
        Kind::Pill => 28.,
        Kind::Cover | Kind::Track(_) => 64.,
        Kind::Seek(_) => 30.,
    }
}
/// Content-space (y, height) of every row and the total content height.
fn row_spans(rows: &[Vec<Cell>]) -> (Vec<(f64, f64)>, f64) {
    let mut spans = Vec::with_capacity(rows.len());
    let mut y = 0.;
    for (i, row) in rows.iter().enumerate() {
        if i > 0 && is_section(row) && !row[0].label.is_empty() {
            y += 8.;
        }
        let h = row.iter().map(cell_height).fold(0., f64::max);
        spans.push((y, h));
        y += h + row_gap(row);
    }
    (spans, (y - 8.).max(0.))
}
fn is_section(row: &[Cell]) -> bool {
    row.first().is_some_and(|c| c.kind == Kind::Section)
}
fn cell_gap(row: &[Cell]) -> f64 {
    if row.iter().any(|c| matches!(c.kind, Kind::Day(_))) {
        4.
    } else if row.iter().any(|c| c.kind == Kind::Cover) {
        14.
    } else {
        8.
    }
}
fn row_gap(row: &[Cell]) -> f64 {
    if is_section(row) {
        6.
    } else if row
        .iter()
        .any(|c| matches!(c.kind, Kind::Day(_) | Kind::Item { .. }))
    {
        4.
    } else {
        8.
    }
}
impl State {
    fn is_backdrop(&self, surface: &WlSurface) -> bool {
        self.backdrop
            .as_ref()
            .is_some_and(|b| b.layer.wl_surface() == surface)
    }
    /// The Media card hugs its rows: no dead space under the controls.
    fn fit_height(&self) -> Option<u32> {
        (self.m.kind == PanelKind::Media).then(|| {
            let (_, content) = row_spans(&self.m.rows());
            let (top, _) = self.viewport();
            let foot = if self.m.error.is_empty() { 14. } else { 36. };
            (top + content + foot).ceil().max(96.) as u32
        })
    }
    fn viewport(&self) -> (f64, f64) {
        let top = if self.m.search() { 102. } else { 50. };
        let bottom = self.height as f64 - if self.m.error.is_empty() { 14. } else { 36. };
        (top, bottom.max(top + 1.))
    }
    fn layout(&mut self) -> Vec<Tile> {
        let rows = self.m.rows();
        let width = self.width as f64;
        let height = self.height as f64;
        let mut tiles = vec![];
        let image_of =
            |m: &Model, cell: &Cell| cell.image.as_ref().and_then(|k| m.images.get(k)).cloned();
        tiles.push(Tile {
            rect: RectF::new(PAD, 14., width - 2. * PAD - 30., 24.),
            cell: Cell::label(self.m.title()),
            style: Style::Title,
            hot: false,
            image: None,
            at: None,
        });
        tiles.push(Tile {
            rect: RectF::new(width - PAD - 24., 14., 24., 24.),
            cell: Cell::icon("\u{f0156}", Action::Close),
            style: Style::Close,
            hot: self.close_hot,
            image: None,
            at: None,
        });
        if self.m.search() {
            let label = if self.m.query.is_empty() {
                if self.m.kind == PanelKind::Launcher {
                    "Search apps or calculate…"
                } else {
                    "Filter clipboard…"
                }
            } else {
                &self.m.query
            };
            let mut c = Cell::label(label);
            c.active = !self.m.query.is_empty();
            tiles.push(Tile {
                rect: RectF::new(PAD, 50., width - 2. * PAD, 40.),
                cell: c,
                style: Style::Query,
                hot: false,
                image: None,
                at: None,
            });
        }
        let (top, bottom) = self.viewport();
        let inner = width - 2. * PAD;
        let (spans, content) = row_spans(&rows);
        let max_scroll = (content - (bottom - top)).max(0.);
        self.target = self.target.clamp(0., max_scroll);
        self.scroll = self.scroll.clamp(0., max_scroll);
        self.max_scroll = max_scroll;
        let mut clip_ids = vec![];
        let mut icon_keys = vec![];
        for (i, row) in rows.iter().enumerate() {
            let (ry, rh) = spans[i];
            let ry = top + ry - self.scroll;
            if ry + rh < top || ry > bottom {
                continue;
            }
            let gap = cell_gap(row);
            let fixed: f64 = row.iter().filter_map(|c| c.width).sum();
            let gaps = gap * row.len().saturating_sub(1) as f64;
            let weight: f64 = row
                .iter()
                .filter(|c| c.width.is_none())
                .map(|c| if c.wide { 2. } else { 1. })
                .sum();
            let unit = if weight > 0. {
                ((inner - fixed - gaps) / weight).max(0.)
            } else {
                0.
            };
            let used = fixed + gaps + unit * weight;
            let centered = weight == 0.
                && !row
                    .iter()
                    .any(|c| matches!(c.kind, Kind::Square(_) | Kind::Chip(_)));
            let mut x = PAD + if centered { (inner - used) / 2. } else { 0. };
            if matches!(row.first().map(|c| &c.kind), Some(Kind::Media(_))) {
                tiles.push(Tile {
                    rect: RectF::new(PAD, ry, inner, rh),
                    cell: Cell::label(""),
                    style: Style::Card,
                    hot: false,
                    image: None,
                    at: None,
                });
            }
            for (col, cell) in row.iter().enumerate() {
                let w = cell
                    .width
                    .unwrap_or(if cell.wide { 2. * unit } else { unit });
                let mut cell = cell.clone();
                if let Some((slider, _, _, v)) = &self.drag {
                    if cell.action == Action::Adjust(slider.clone()) {
                        cell.slider = Some(*v);
                    }
                }
                if let Action::Copy(id) = cell.action {
                    clip_ids.push(id);
                }
                if let Some(k) = cell.image.as_ref().filter(|k| k.starts_with("icon:")) {
                    icon_keys.push(k.clone());
                }
                let hot = cell.action != Action::None
                    && (self.hover == Some((i, col))
                        || (self.key_nav && self.selected == (i, col)));
                tiles.push(Tile {
                    rect: RectF::new(x, ry, w, rh),
                    image: image_of(&self.m, &cell),
                    cell,
                    style: Style::Body,
                    hot,
                    at: Some((i, col)),
                });
                x += w + gap;
            }
        }
        self.spans = spans;
        if !self.m.error.is_empty() {
            tiles.push(Tile {
                rect: RectF::new(PAD, height - 30., inner, 18.),
                cell: Cell::label(self.m.error.clone()),
                style: Style::Footer,
                hot: false,
                image: None,
                at: None,
            });
        }
        if max_scroll > 0. {
            let view = bottom - top;
            let thumb = (view * view / content).clamp(28., view);
            let ty = top + (view - thumb) * (self.scroll / max_scroll);
            tiles.push(Tile {
                rect: RectF::new(width - 8., ty, 3., thumb),
                cell: Cell::label(""),
                style: Style::Scrollbar,
                hot: false,
                image: None,
                at: None,
            });
        }
        self.m.visible_thumbs(&clip_ids);
        if !icon_keys.is_empty() {
            let sc = self.window.as_ref().map_or(1., |w| w.scale.factor());
            let px = (crate::icons::SIDE * sc as f64).ceil() as u32;
            self.m.visible_icons(&icon_keys, px);
        }
        tiles
    }
    fn draw(&mut self) {
        if self
            .window
            .as_ref()
            .map_or(true, |w| !w.configured || w.frame)
        {
            return;
        }
        self.dirty = false;
        // Players or an error appeared: ask the compositor for the new
        // height; the configure that answers it repaints at that size.
        if let Some(want) = self.fit_height().filter(|&h| h != self.fit) {
            self.fit = want;
            if let Some(win) = &self.window {
                win.layer.set_size(self.width, want);
            }
        }
        // Ease towards the scroll target, one step per frame.
        let delta = self.target - self.scroll;
        self.scroll = if delta.abs() < 0.5 {
            self.target
        } else {
            self.scroll + delta * 0.35
        };
        let tiles = self.layout();
        let (top, bottom) = self.viewport();
        let win = self.window.as_mut().unwrap();
        let (w, h) = win.scale.buffer_size(self.width, self.height);
        let sc = win.scale.factor();
        let scale = win.scale.scale120;
        if win.canvas.is_none() {
            win.canvas = ShmCanvas::new(&self.shm, w, h);
        }
        let Some(canvas) = &mut win.canvas else {
            self.m.exit = true;
            return;
        };
        canvas.resize(w, h);
        if self.drawn_scroll != Some(self.scroll) || self.tiles.len() != tiles.len() {
            canvas.damage_all();
        } else {
            let mut damage = Region::new();
            for (a, b) in self.tiles.iter().zip(&tiles) {
                if !a.same(b) {
                    for t in [a, b] {
                        damage.add(t.rect.inflate(2.).to_physical(scale));
                    }
                }
            }
            canvas.damage(&damage);
        }
        self.drawn_scroll = Some(self.scroll);
        self.tiles = tiles;
        let view = RectF::new(0., top, self.width as f64, bottom - top).to_physical(scale);
        let theme = &self.theme;
        let surf = win.layer.wl_surface();
        win.scale.apply(surf, self.width, self.height);
        if let RenderOutcome::Attached(_) = canvas.render(surf, sc, |c| {
            c.clear(Color::TRANSPARENT);
            let (pw, ph) = (w as f32, h as f32);
            let all = c.region.clone();
            // Frame: 1 px accent @ 50 % border, radius 20, opaque Wallust bg.
            rounded(c, &all, 0., 0., pw, ph, 20. * sc, theme.ac(0.5));
            rounded(
                c,
                &all,
                sc,
                sc,
                pw - 2. * sc,
                ph - 2. * sc,
                19. * sc,
                theme.bg(),
            );
            let mut clipped = Region::new();
            for r in all.rects() {
                if let Some(i) = r.intersect(&view) {
                    clipped.add(i);
                }
            }
            for t in &self.tiles {
                let clip = if matches!(t.style, Style::Body | Style::Card) {
                    &clipped
                } else {
                    &all
                };
                if clip.intersects(&t.rect.inflate(1.).to_physical(scale)) {
                    paint(c, clip, &mut self.text, theme, t);
                }
            }
        }) {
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
        if (self.target - self.scroll).abs() >= 0.5 {
            self.dirty = true;
        }
    }
    fn action(&mut self, a: Action) {
        if let Err(e) = self.m.act(a) {
            self.m.error = e.to_string();
        }
        self.dirty = true;
    }
    /// Scroll so that row `i` is fully visible.
    fn reveal(&mut self, i: usize) {
        let Some(&(y, h)) = self.spans.get(i) else {
            return;
        };
        let (top, bottom) = self.viewport();
        let view = bottom - top;
        if y < self.target {
            self.target = (y - 8.).max(0.);
        } else if y + h > self.target + view {
            self.target = (y + h - view + 8.).min(self.max_scroll);
        }
    }
    fn move_selection(&mut self, by: isize) {
        let rows = self.m.rows();
        if rows.is_empty() {
            return;
        }
        self.key_nav = true;
        self.selected.0 = self
            .selected
            .0
            .saturating_add_signed(by)
            .min(rows.len() - 1);
        self.selected.1 = self
            .selected
            .1
            .min(rows[self.selected.0].len().saturating_sub(1));
        self.reveal(self.selected.0);
        self.dirty = true;
    }
    fn slide(&mut self, x: f64, release: bool) {
        let Some((slider, rect, last, value)) = &mut self.drag else {
            return;
        };
        let f = ((x - rect.x - 7.) / (rect.w - 14.).max(1.)).clamp(0., 1.);
        *value = f;
        if release || last.elapsed() >= Duration::from_millis(16) {
            *last = Instant::now();
            if let Err(e) = self.m.slide(slider, f, release) {
                self.m.error = e.to_string();
            }
        }
        if release {
            self.drag = None;
        }
        self.dirty = true;
    }
    /// The tile under the pointer (body tiles only inside the viewport).
    fn tile_at(&self, x: f64, y: f64) -> Option<Tile> {
        let (top, bottom) = self.viewport();
        self.tiles
            .iter()
            .rev()
            .filter(|t| !matches!(t.style, Style::Card | Style::Scrollbar))
            .find(|t| {
                t.rect.contains(x, y) && (t.style != Style::Body || (y >= top && y <= bottom))
            })
            .cloned()
    }
}
// Opaque popup surfaces have only solid rounded shapes. Fill the interior
// by scanline and blend the two antialiased edge pixels, clipped to `clip`.
#[allow(clippy::too_many_arguments)]
fn rounded(
    c: &mut Canvas<'_>,
    clip: &Region,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Color,
) {
    if w <= 0. || h <= 0. {
        return;
    }
    let px = color.premultiply().to_color_u8();
    let stride = c.width() as usize;
    let bounds = victoria_common::layout::Rect::new(
        x.floor() as i32,
        y.floor() as i32,
        (x + w).ceil() as i32 - x.floor() as i32,
        (y + h).ceil() as i32 - y.floor() as i32,
    );
    let r = r.min(w * 0.5).min(h * 0.5);
    let height = c.height() as i32;
    for area in clip.rects() {
        let Some(area) = area
            .intersect(&bounds)
            .and_then(|a| a.clamp_to(stride as i32, height))
        else {
            continue;
        };
        for j in area.y..area.bottom() {
            let ordinate = j as f32 + 0.5;
            let dy = (y + r - ordinate)
                .max(ordinate - (y + h - r))
                .max(0.)
                .min(r);
            let inset = if dy > 0. {
                r - (r * r - dy * dy).sqrt()
            } else {
                0.
            };
            let (left, right) = (x + inset, x + w - inset);
            // Vertical coverage of the first/last scanline of the shape.
            let vcov = ((y + h).min(j as f32 + 1.) - y.max(j as f32)).clamp(0., 1.);
            let row = &mut c.pixmap.pixels_mut()[j as usize * stride..][..stride];
            let blend_at = |row: &mut [tiny_skia::PremultipliedColorU8], i: i32, alpha: f32| {
                if i >= area.x && i < area.right() && alpha > 0. {
                    let old = row[i as usize];
                    let mix =
                        |a: u8, b: u8| (a as f32 * alpha + b as f32 * (1. - alpha)).round() as u8;
                    row[i as usize] = tiny_skia::PremultipliedColorU8::from_rgba(
                        mix(px.red(), old.red()),
                        mix(px.green(), old.green()),
                        mix(px.blue(), old.blue()),
                        mix(px.alpha(), old.alpha()),
                    )
                    .unwrap_or(old);
                }
            };
            let (a, b) = (
                (left.ceil() as i32).max(area.x),
                (right.floor() as i32).min(area.right()),
            );
            if vcov >= 0.999 {
                if a < b {
                    row[a as usize..b as usize].fill(px);
                }
            } else {
                for i in a..b {
                    blend_at(row, i, vcov);
                }
            }
            if left.floor() as i32 == right.floor() as i32 {
                blend_at(row, left.floor() as i32, (right - left) * vcov);
            } else {
                blend_at(row, left.floor() as i32, (left.ceil() - left) * vcov);
                blend_at(row, right.floor() as i32, (right - right.floor()) * vcov);
            }
        }
    }
}
/// Rounded box with a 1 px (logical) border.
#[allow(clippy::too_many_arguments)]
fn boxed(c: &mut Canvas<'_>, clip: &Region, r: [f32; 4], radius: f32, fill: Color, border: Color) {
    let s = c.scale;
    rounded(c, clip, r[0], r[1], r[2], r[3], radius, border);
    rounded(
        c,
        clip,
        r[0] + s,
        r[1] + s,
        r[2] - 2. * s,
        r[3] - 2. * s,
        (radius - s).max(0.),
        fill,
    );
}
enum Align {
    Left,
    Center,
    Right,
}
/// One line of text elided to `w`, vertically centred in `h` (physical).
#[allow(clippy::too_many_arguments)]
fn label(
    c: &mut Canvas<'_>,
    clip: &Region,
    text: &mut TextRenderer,
    s: &str,
    px: f32,
    bold: bool,
    color: Color,
    r: [f32; 4],
    align: Align,
) -> f32 {
    let line: String = s.lines().next().unwrap_or("").chars().take(512).collect();
    let content = elide(&line, r[2].max(1.) as f64, |t| {
        text.measure(t, px, bold) as f64
    });
    let shaped = text.shape(&content, px, bold);
    let x = match align {
        Align::Left => r[0],
        Align::Center => r[0] + (r[2] - shaped.width) * 0.5,
        Align::Right => r[0] + r[2] - shaped.width,
    };
    let y = r[1] + (r[3] - shaped.height) * 0.5;
    text.draw(&mut c.pixmap, clip, &shaped, x.round(), y.round(), color);
    shaped.width
}
/// Uppercase text with letter spacing (section and window titles).
#[allow(clippy::too_many_arguments)]
fn spaced(
    c: &mut Canvas<'_>,
    clip: &Region,
    text: &mut TextRenderer,
    s: &str,
    px: f32,
    color: Color,
    x: f32,
    y: f32,
    h: f32,
) {
    let mut x = x;
    let track = px * 0.28;
    for ch in s.to_uppercase().chars() {
        let shaped = text.shape(&ch.to_string(), px, false);
        let ty = y + (h - shaped.height) * 0.5;
        text.draw(&mut c.pixmap, clip, &shaped, x.round(), ty.round(), color);
        x += shaped.width + track;
    }
}
/// Icon glyph centred in a box.
fn glyph(
    c: &mut Canvas<'_>,
    clip: &Region,
    text: &mut TextRenderer,
    g: &str,
    px: f32,
    color: Color,
    r: [f32; 4],
) {
    if g.is_empty() {
        return;
    }
    let shaped = text.shape(g, px, false);
    let x = r[0] + (r[2] - shaped.width) * 0.5;
    let y = r[1] + (r[3] - shaped.height) * 0.5;
    text.draw(&mut c.pixmap, clip, &shaped, x.round(), y.round(), color);
}
/// Square badge with an icon (tiles, list items, volume rows).
#[allow(clippy::too_many_arguments)]
fn badge(
    c: &mut Canvas<'_>,
    clip: &Region,
    text: &mut TextRenderer,
    th: &Theme,
    icon: &str,
    on: bool,
    x: f32,
    y: f32,
    side: f32,
) {
    let s = c.scale;
    let (bg, fg) = if on {
        (th.p.accent.color(1.), th.ink.color(1.))
    } else {
        (th.fg(0.08), th.p.fg.color(1.))
    };
    rounded(c, clip, x, y, side, side, 10. * s, bg);
    glyph(c, clip, text, icon, 14. * s, fg, [x, y, side, side]);
}
/// Thin slider: 6 px track, accent fill and a 14 px round thumb.
fn slider(c: &mut Canvas<'_>, clip: &Region, th: &Theme, f: f64, x: f32, y: f32, w: f32) {
    let s = c.scale;
    let inset = 7. * s;
    let track = (w - 2. * inset).max(1.);
    rounded(
        c,
        clip,
        x + inset,
        y - 3. * s,
        track,
        6. * s,
        3. * s,
        th.fg(0.12),
    );
    let filled = track * f.clamp(0., 1.) as f32;
    rounded(
        c,
        clip,
        x + inset,
        y - 3. * s,
        filled.max(6. * s),
        6. * s,
        3. * s,
        th.p.accent.color(1.),
    );
    let cx = x + inset + filled;
    rounded(
        c,
        clip,
        cx - 7. * s,
        y - 7. * s,
        14. * s,
        14. * s,
        7. * s,
        th.p.accent.color(1.),
    );
}
fn paint(c: &mut Canvas<'_>, clip: &Region, text: &mut TextRenderer, th: &Theme, t: &Tile) {
    let s = c.scale;
    let (x, y, w, h) = (
        t.rect.x as f32 * s,
        t.rect.y as f32 * s,
        t.rect.w as f32 * s,
        t.rect.h as f32 * s,
    );
    let r = [x, y, w, h];
    let fg = th.p.fg.color(1.);
    let dim = th.fg(0.55);
    match t.style {
        Style::Title => {
            rounded(
                c,
                clip,
                x,
                y + h * 0.5 - 3. * s,
                6. * s,
                6. * s,
                3. * s,
                th.p.accent.color(1.),
            );
            spaced(
                c,
                clip,
                text,
                &t.cell.label,
                10.5 * s,
                th.fg(0.6),
                x + 14. * s,
                y,
                h,
            );
            return;
        }
        Style::Close => {
            if t.hot {
                rounded(c, clip, x, y, w, h, 8. * s, th.fg(0.1));
            }
            glyph(c, clip, text, &t.cell.label, 13. * s, th.fg(0.7), r);
            return;
        }
        Style::Query => {
            boxed(c, clip, r, 12. * s, th.fg(0.06), th.ac(0.35));
            glyph(
                c,
                clip,
                text,
                "\u{f0349}",
                14. * s,
                th.ac(0.9),
                [x + 4. * s, y, 32. * s, h],
            );
            let color = if t.cell.active { fg } else { th.fg(0.45) };
            label(
                c,
                clip,
                text,
                &t.cell.label,
                13. * s,
                false,
                color,
                [x + 38. * s, y, w - 48. * s, h],
                Align::Left,
            );
            return;
        }
        Style::Footer => {
            label(
                c,
                clip,
                text,
                &t.cell.label,
                11. * s,
                false,
                th.p.urgent.color(1.),
                r,
                Align::Left,
            );
            return;
        }
        Style::Scrollbar => {
            rounded(c, clip, x, y, w, h, 1.5 * s, th.fg(0.22));
            return;
        }
        Style::Card => {
            boxed(c, clip, r, 14. * s, th.ac(0.10), th.ac(0.30));
            return;
        }
        Style::Body => {}
    }
    let cell = &t.cell;
    let button = cell.action != Action::None;
    match &cell.kind {
        Kind::Plain | Kind::Text if !button => {
            label(
                c,
                clip,
                text,
                &cell.label,
                11.5 * s,
                false,
                dim,
                [x + 2. * s, y, w - 4. * s, h],
                Align::Left,
            );
        }
        Kind::Plain | Kind::Text => {
            let (bg, border) = if cell.active {
                (th.ac(0.22), th.ac(0.55))
            } else if t.hot {
                (th.fg(0.09), th.fg(0.12))
            } else {
                (th.fg(0.045), th.fg(0.08))
            };
            boxed(c, clip, r, 12. * s, bg, border);
            let mut left = 14. * s;
            if let Some(image) = &t.image {
                let side = h - 12. * s;
                draw_image(c, clip, image, x + 6. * s, y + 6. * s, side, 8. * s);
                left = side + 16. * s;
            }
            label(
                c,
                clip,
                text,
                &cell.label,
                12.5 * s,
                false,
                fg,
                [x + left, y, w - left - 12. * s, h],
                Align::Left,
            );
        }
        Kind::Section => {
            if cell.label.is_empty() {
                rounded(
                    c,
                    clip,
                    x + 6. * s,
                    y + h * 0.5,
                    w - 12. * s,
                    s.max(1.),
                    0.,
                    th.fg(0.1),
                );
            } else {
                spaced(
                    c,
                    clip,
                    text,
                    &cell.label,
                    9.5 * s,
                    th.fg(0.45),
                    x + 2. * s,
                    y,
                    h,
                );
            }
        }
        Kind::Header(sub) => {
            let side = 40. * s;
            let ay = y + (h - side) * 0.5;
            match &t.image {
                Some(image) => draw_image(c, clip, image, x, ay, side, side * 0.5),
                None => {
                    rounded(
                        c,
                        clip,
                        x,
                        ay,
                        side,
                        side,
                        side * 0.5,
                        th.p.accent.color(1.),
                    );
                    let initial: String = cell
                        .label
                        .chars()
                        .take(1)
                        .collect::<String>()
                        .to_uppercase();
                    glyph(
                        c,
                        clip,
                        text,
                        &initial,
                        16. * s,
                        th.ink.color(1.),
                        [x, ay, side, side],
                    );
                }
            }
            let tx = x + side + 12. * s;
            let tw = w - side - 12. * s;
            label(
                c,
                clip,
                text,
                &cell.label,
                13. * s,
                true,
                fg,
                [tx, y + 5. * s, tw, 20. * s],
                Align::Left,
            );
            label(
                c,
                clip,
                text,
                sub,
                10. * s,
                false,
                dim,
                [tx, y + 24. * s, tw, 16. * s],
                Align::Left,
            );
        }
        Kind::Icon => {
            let side = h.min(w).min(32. * s);
            let (bx, by) = (x + (w - side) * 0.5, y + (h - side) * 0.5);
            let color = if cell.active {
                rounded(c, clip, bx, by, side, side, 10. * s, th.ac(0.22));
                th.p.accent.color(1.)
            } else {
                if t.hot {
                    rounded(c, clip, bx, by, side, side, 10. * s, th.fg(0.09));
                }
                th.fg(0.8)
            };
            glyph(
                c,
                clip,
                text,
                &cell.label,
                15. * s,
                color,
                [bx, by, side, side],
            );
        }
        Kind::Tile { icon, sub, chevron } => {
            let (bg, border) = match (cell.active, t.hot) {
                (true, false) => (th.ac(0.22), th.ac(0.55)),
                (true, true) => (th.ac(0.30), th.ac(0.70)),
                (false, false) => (th.fg(0.045), th.fg(0.08)),
                (false, true) => (th.fg(0.08), th.ac(0.40)),
            };
            boxed(c, clip, r, 16. * s, bg, border);
            let side = 30. * s;
            badge(
                c,
                clip,
                text,
                th,
                icon,
                cell.active,
                x + 12. * s,
                y + (h - side) * 0.5,
                side,
            );
            let tx = x + 52. * s;
            let tw = w
                - 52. * s
                - if *chevron {
                    CHEVRON as f32 * s
                } else {
                    10. * s
                };
            label(
                c,
                clip,
                text,
                &cell.label,
                12.5 * s,
                true,
                fg,
                [tx, y + 9. * s, tw, 18. * s],
                Align::Left,
            );
            label(
                c,
                clip,
                text,
                sub,
                10. * s,
                false,
                dim,
                [tx, y + 27. * s, tw, 16. * s],
                Align::Left,
            );
            if *chevron {
                let cw = CHEVRON as f32 * s;
                if cell.alt != Action::None {
                    // Split tile: a hairline separates the expand strip.
                    rounded(
                        c,
                        clip,
                        x + w - cw,
                        y + 12. * s,
                        s.max(1.),
                        h - 24. * s,
                        0.,
                        if cell.active {
                            th.ac(0.55)
                        } else {
                            th.fg(0.14)
                        },
                    );
                }
                glyph(
                    c,
                    clip,
                    text,
                    "\u{f0142}",
                    14. * s,
                    th.fg(0.7),
                    [x + w - cw, y, cw, h],
                );
            }
        }
        Kind::Badge(_) => {
            let side = 32. * s;
            let (bx, by) = (x, y + (h - side) * 0.5);
            let (bg, ink) = if cell.active {
                (th.fg(if t.hot { 0.14 } else { 0.08 }), th.fg(0.45))
            } else {
                (
                    th.ac(if t.hot { 0.30 } else { 0.18 }),
                    th.p.accent.color(1.),
                )
            };
            rounded(c, clip, bx, by, side, side, 10. * s, bg);
            glyph(
                c,
                clip,
                text,
                &cell.label,
                14. * s,
                ink,
                [bx, by, side, side],
            );
        }
        Kind::Volume { sub, value } => {
            let vw = text.measure(value, 11. * s, true) + 4. * s;
            let top = if sub.is_empty() {
                y + 6. * s
            } else {
                y + 1. * s
            };
            label(
                c,
                clip,
                text,
                &cell.label,
                12. * s,
                false,
                fg,
                [x + 2. * s, top, w - vw - 8. * s, 18. * s],
                Align::Left,
            );
            if !sub.is_empty() {
                label(
                    c,
                    clip,
                    text,
                    sub,
                    10. * s,
                    false,
                    dim,
                    [x + 2. * s, y + 18. * s, w - vw - 8. * s, 14. * s],
                    Align::Left,
                );
            }
            label(
                c,
                clip,
                text,
                value,
                11. * s,
                true,
                th.p.accent.color(1.),
                [x, top, w - 2. * s, 18. * s],
                Align::Right,
            );
            slider(c, clip, th, cell.slider.unwrap_or(0.), x, y + h - 9. * s, w);
        }
        Kind::Chip(icon) => {
            let bg = if cell.active {
                Some(th.ac(0.22))
            } else if t.hot {
                Some(th.fg(0.09))
            } else {
                None
            };
            if let Some(bg) = bg {
                rounded(c, clip, x, y, w, h, 10. * s, bg);
            }
            glyph(
                c,
                clip,
                text,
                icon,
                13. * s,
                th.fg(0.85),
                [x + 4. * s, y, 22. * s, h],
            );
            label(
                c,
                clip,
                text,
                &cell.label,
                12. * s,
                false,
                th.fg(0.85),
                [x + 30. * s, y, w - 34. * s, h],
                Align::Left,
            );
        }
        Kind::Square(icon) => {
            let side = 42. * s;
            let bx = x + (w - side) * 0.5;
            let bg = if cell.active {
                th.p.accent.color(1.)
            } else if t.hot {
                th.ac(0.28)
            } else {
                th.fg(0.06)
            };
            rounded(c, clip, bx, y, side, side, 14. * s, bg);
            let ink = if cell.active { th.ink.color(1.) } else { fg };
            glyph(c, clip, text, icon, 16. * s, ink, [bx, y, side, side]);
            label(
                c,
                clip,
                text,
                &cell.label,
                9.5 * s,
                false,
                th.fg(0.6),
                [x - 4. * s, y + side + 4. * s, w + 8. * s, 16. * s],
                Align::Center,
            );
        }
        Kind::Media(sub) => {
            match &t.image {
                Some(image) => {
                    let side = 28. * s;
                    draw_image(c, clip, image, x + 10. * s, y + (h - side) * 0.5, side, 0.);
                }
                None => glyph(
                    c,
                    clip,
                    text,
                    "\u{f075a}",
                    18. * s,
                    th.p.accent.color(1.),
                    [x + 10. * s, y, 28. * s, h],
                ),
            }
            let tx = x + 46. * s;
            let tw = w - 50. * s;
            label(
                c,
                clip,
                text,
                &cell.label,
                12.5 * s,
                true,
                fg,
                [tx, y + 11. * s, tw, 18. * s],
                Align::Left,
            );
            label(
                c,
                clip,
                text,
                sub,
                10. * s,
                false,
                dim,
                [tx, y + 29. * s, tw, 16. * s],
                Align::Left,
            );
        }
        Kind::Play(filled) => {
            // Spread transport row of the Media panel: bigger targets than
            // the fixed-width buttons of the Control Center card.
            let large = w >= 56. * s;
            let side = match (large, *filled) {
                (true, true) => 46. * s,
                (true, false) => 38. * s,
                (false, true) => 34. * s,
                (false, false) => 30. * s,
            };
            let (bx, by) = (x + (w - side) * 0.5, y + (h - side) * 0.5);
            let ink = if *filled {
                let bg = if t.hot {
                    th.p.accent.mix(th.p.fg, 0.2)
                } else {
                    th.p.accent
                };
                let radius = if large { side * 0.5 } else { 11. * s };
                rounded(c, clip, bx, by, side, side, radius, bg.color(1.));
                th.ink.color(1.)
            } else {
                if t.hot {
                    rounded(c, clip, bx, by, side, side, 10. * s, th.fg(0.1));
                }
                th.fg(0.85)
            };
            let px = match (large, *filled) {
                (true, true) => 20. * s,
                (true, false) => 17. * s,
                _ => 15. * s,
            };
            glyph(c, clip, text, &cell.label, px, ink, [bx, by, side, side]);
        }
        Kind::Note(body) => {
            let bg = if t.hot { th.fg(0.08) } else { th.fg(0.045) };
            boxed(c, clip, r, 12. * s, bg, th.fg(0.08));
            label(
                c,
                clip,
                text,
                &cell.label,
                12. * s,
                true,
                fg,
                [x + 14. * s, y + 7. * s, w - 24. * s, 18. * s],
                Align::Left,
            );
            label(
                c,
                clip,
                text,
                body,
                10.5 * s,
                false,
                dim,
                [x + 14. * s, y + 25. * s, w - 24. * s, 16. * s],
                Align::Left,
            );
        }
        Kind::Day(heading) => {
            if *heading {
                label(
                    c,
                    clip,
                    text,
                    &cell.label,
                    10. * s,
                    false,
                    th.fg(0.45),
                    r,
                    Align::Center,
                );
            } else if cell.active {
                let side = h.min(w) - 4. * s;
                rounded(
                    c,
                    clip,
                    x + (w - side) * 0.5,
                    y + (h - side) * 0.5,
                    side,
                    side,
                    side * 0.5,
                    th.p.accent.color(1.),
                );
                label(
                    c,
                    clip,
                    text,
                    &cell.label,
                    12.5 * s,
                    true,
                    th.ink.color(1.),
                    r,
                    Align::Center,
                );
            } else if !cell.label.is_empty() {
                label(
                    c,
                    clip,
                    text,
                    &cell.label,
                    12.5 * s,
                    false,
                    th.fg(0.85),
                    r,
                    Align::Center,
                );
            }
        }
        Kind::Month => {
            if t.hot {
                rounded(c, clip, x, y, w, h, 10. * s, th.fg(0.06));
            }
            label(
                c,
                clip,
                text,
                &cell.label,
                14. * s,
                true,
                fg,
                r,
                Align::Center,
            );
        }
        Kind::Item { icon, sub } => {
            let (bg, border) = if cell.active {
                (Some(th.ac(0.22)), th.ac(0.55))
            } else if t.hot {
                (Some(th.fg(0.07)), th.fg(0.10))
            } else {
                (None, th.fg(0.))
            };
            if let Some(bg) = bg {
                boxed(c, clip, r, 12. * s, bg, border);
            }
            let side = 32. * s;
            let by = y + (h - side) * 0.5;
            let theme_icon = cell.image.as_ref().is_some_and(|k| k.starts_with("icon:"));
            match &t.image {
                Some(image) => draw_image(
                    c,
                    clip,
                    image,
                    x + 6. * s,
                    by,
                    side,
                    if theme_icon { 0. } else { 8. * s },
                ),
                None if !icon.is_empty() => {
                    rounded(c, clip, x + 6. * s, by, side, side, 10. * s, th.fg(0.08));
                    let ink = if cell.active {
                        th.p.accent.color(1.)
                    } else {
                        th.fg(0.85)
                    };
                    glyph(
                        c,
                        clip,
                        text,
                        icon,
                        14. * s,
                        ink,
                        [x + 6. * s, by, side, side],
                    );
                }
                None => {}
            }
            let tx = x + side + 16. * s;
            let tw = w - side - 24. * s;
            let color = if button || cell.active {
                fg
            } else {
                th.fg(0.45)
            };
            if sub.is_empty() {
                label(
                    c,
                    clip,
                    text,
                    &cell.label,
                    12.5 * s,
                    false,
                    color,
                    [tx, y, tw, h],
                    Align::Left,
                );
            } else {
                label(
                    c,
                    clip,
                    text,
                    &cell.label,
                    12.5 * s,
                    false,
                    color,
                    [tx, y + 5. * s, tw, 18. * s],
                    Align::Left,
                );
                label(
                    c,
                    clip,
                    text,
                    sub,
                    10. * s,
                    false,
                    dim,
                    [tx, y + 23. * s, tw, 15. * s],
                    Align::Left,
                );
            }
        }
        Kind::Tab | Kind::Pill => {
            let pill = cell.kind == Kind::Pill;
            let (bg, ink, bold) = if cell.active {
                (th.p.accent.color(1.), th.ink.color(1.), true)
            } else if t.hot {
                (th.fg(0.09), fg, false)
            } else {
                (th.fg(0.045), th.fg(0.75), false)
            };
            rounded(
                c,
                clip,
                x,
                y,
                w,
                h,
                if pill { h * 0.5 } else { 12. * s },
                bg,
            );
            label(
                c,
                clip,
                text,
                &cell.label,
                if pill { 11.5 * s } else { 12. * s },
                bold,
                ink,
                [x + 8. * s, y, w - 16. * s, h],
                Align::Center,
            );
        }
        Kind::Cover => {
            let side = h.min(w);
            let (cx, cy) = (x + (w - side) * 0.5, y + (h - side) * 0.5);
            let radius = 12. * s;
            let theme_icon = cell.image.as_ref().is_some_and(|k| k.starts_with("icon:"));
            match &t.image {
                Some(image) if !theme_icon => draw_image(c, clip, image, cx, cy, side, radius),
                image => {
                    boxed(
                        c,
                        clip,
                        [cx, cy, side, side],
                        radius,
                        th.ac(0.12),
                        th.ac(0.28),
                    );
                    match image {
                        Some(icon) => {
                            let inner = side * 0.5;
                            let o = (side - inner) * 0.5;
                            draw_image(c, clip, icon, cx + o, cy + o, inner, 0.);
                        }
                        None => glyph(
                            c,
                            clip,
                            text,
                            "\u{f075a}",
                            24. * s,
                            th.ac(0.75),
                            [cx, cy, side, side],
                        ),
                    }
                }
            }
        }
        Kind::Track(artist) => {
            // App badge at the right of the title line.
            let badge = 18. * s;
            let room = if t.image.is_some() {
                badge + 10. * s
            } else {
                0.
            };
            let (title_y, line) = if artist.is_empty() {
                (y + (h - 22. * s) * 0.5, 22. * s)
            } else {
                (y + 10. * s, 22. * s)
            };
            if let Some(icon) = &t.image {
                let by = title_y + (line - badge) * 0.5;
                draw_image(c, clip, icon, x + w - badge, by, badge, 0.);
            }
            label(
                c,
                clip,
                text,
                &cell.label,
                15.5 * s,
                true,
                fg,
                [x, title_y, w - room, line],
                Align::Left,
            );
            if !artist.is_empty() {
                label(
                    c,
                    clip,
                    text,
                    artist,
                    12.5 * s,
                    false,
                    dim,
                    [x, y + 34. * s, w, 18. * s],
                    Align::Left,
                );
            }
        }
        Kind::Seek(total) => {
            let line = [x + 2. * s, y, w - 4. * s, 14. * s];
            label(
                c,
                clip,
                text,
                &cell.label,
                11. * s,
                false,
                dim,
                line,
                Align::Left,
            );
            label(
                c,
                clip,
                text,
                total,
                11. * s,
                false,
                dim,
                line,
                Align::Right,
            );
            slider(c, clip, th, cell.slider.unwrap_or(0.), x, y + h - 8. * s, w);
        }
    }
}
fn draw_image(
    c: &mut Canvas<'_>,
    clip: &Region,
    image: &Pixmap,
    x: f32,
    y: f32,
    side: f32,
    radius: f32,
) {
    let ratio = (side / image.width() as f32).min(side / image.height() as f32);
    let w = image.width() as f32 * ratio;
    let h = image.height() as f32 * ratio;
    let x = x + (side - w) * 0.5;
    let y = y + (side - h) * 0.5;
    let r = radius.min(w * 0.5).min(h * 0.5);
    let stride = c.width() as usize;
    let bound =
        victoria_common::layout::Rect::new(x as i32, y as i32, w.ceil() as i32, h.ceil() as i32);
    for rect in clip.rects() {
        let Some(area) = rect
            .intersect(&bound)
            .and_then(|a| a.clamp_to(stride as i32, c.height() as i32))
        else {
            continue;
        };
        for j in area.y..area.bottom() {
            for i in area.x..area.right() {
                let a = i as f32 + 0.5 - x;
                let b = j as f32 + 0.5 - y;
                let d = ((a - a.clamp(r, w - r)).powi(2) + (b - b.clamp(r, h - r)).powi(2)).sqrt();
                // Antialiased corner: coverage over the last pixel.
                let cover = if r <= 0. {
                    1.
                } else {
                    (r + 0.5 - d).clamp(0., 1.)
                };
                if cover <= 0. {
                    continue;
                }
                let src = image.pixels()[((b / ratio) as u32).min(image.height() - 1) as usize
                    * image.width() as usize
                    + ((a / ratio) as u32).min(image.width() - 1) as usize];
                let alpha = src.alpha() as f32 / 255. * cover;
                if alpha <= 0. {
                    continue;
                }
                let dst = &mut c.pixmap.pixels_mut()[j as usize * stride + i as usize];
                let k = cover;
                let mix =
                    |s: u8, d: u8| (s as f32 * k + d as f32 * (1. - alpha)).round().min(255.) as u8;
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
        surface: &WlSurface,
        scale: u32,
    ) {
        if self.is_backdrop(surface) {
            return;
        }
        if let Some(w) = &mut self.window {
            if w.scale.set_fractional(scale) {
                self.dirty = true;
            }
        }
    }
}
impl CompositorHandler for State {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        scale: i32,
    ) {
        if self.is_backdrop(surface) {
            return;
        }
        if let Some(w) = &mut self.window {
            if w.scale.set_integer(scale) {
                self.dirty = true;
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
        if (self.target - self.scroll).abs() >= 0.5 {
            self.dirty = true;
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
            self.m.exit = true;
        }
    }
}
impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.is_backdrop(layer.wl_surface()) {
            self.backdrop = None;
            return;
        }
        self.m.exit = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        c: LayerSurfaceConfigure,
        _: u32,
    ) {
        let (w, h) = c.new_size;
        if self.is_backdrop(layer.wl_surface()) {
            if let Some(b) = &mut self.backdrop {
                b.configure(w, h);
            }
            return;
        }
        if w > 0 {
            self.width = w.min(4096)
        }
        if h > 0 {
            self.height = h.min(4096)
        }
        if let Some(win) = &mut self.window {
            win.configured = true;
        }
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
            .is_some_and(|n| n != self.m.seat)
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
        self.focused = true;
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: &WlSurface,
        _: u32,
    ) {
        // MangoWM's sloppy focus moves the keyboard with the pointer: losing
        // focus must not close the panel. Only Esc, × or a click outside do.
        self.focused = false;
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        e: KeyEvent,
    ) {
        let rows = self.m.rows();
        let cell = rows
            .get(self.selected.0)
            .and_then(|r| r.get(self.selected.1));
        match e.keysym {
            Keysym::Escape => self.m.exit = true,
            Keysym::Down | Keysym::Tab => self.move_selection(1),
            Keysym::Up => self.move_selection(-1),
            Keysym::Left => {
                self.key_nav = true;
                self.selected.1 = self.selected.1.saturating_sub(1)
            }
            Keysym::Right => {
                self.key_nav = true;
                if let Some(row) = rows.get(self.selected.0) {
                    self.selected.1 = (self.selected.1 + 1).min(row.len().saturating_sub(1));
                }
            }
            Keysym::Page_Down => {
                let (top, bottom) = self.viewport();
                self.target = (self.target + (bottom - top) * 0.8).min(self.max_scroll);
            }
            Keysym::Page_Up => {
                let (top, bottom) = self.viewport();
                self.target = (self.target - (bottom - top) * 0.8).max(0.);
            }
            // Split tiles: Return opens the list (which has its own on/off
            // row), Space flips the switch, as the tile body does on click.
            Keysym::Return | Keysym::KP_Enter => {
                if let Some(c) = cell {
                    self.action(if c.alt != Action::None {
                        c.alt.clone()
                    } else {
                        c.action.clone()
                    });
                }
            }
            Keysym::space if !self.m.search() => {
                if let Some(c) = cell {
                    self.action(c.action.clone());
                }
            }
            Keysym::Delete => {
                if let Some(Cell {
                    action: Action::Copy(id),
                    ..
                }) = cell
                {
                    if let Err(e) = self.m.delete(*id) {
                        self.m.error = e.to_string();
                    }
                }
            }
            Keysym::BackSpace if self.m.search() => {
                self.m.query.pop();
                self.selected = (0, 0);
                self.target = 0.;
            }
            _ if self.m.search() => {
                if let Some(s) = e.utf8.filter(|s| s.chars().all(|c| !c.is_control())) {
                    if self.m.query.len() + s.len() <= 256 {
                        self.m.query.push_str(&s);
                        self.selected = (0, 0);
                        self.target = 0.;
                    }
                }
            }
            _ => {}
        }
        self.dirty = true;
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
        _: Modifiers,
        _: u32,
    ) {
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
            if self.is_backdrop(&e.surface) {
                if matches!(e.kind, PointerEventKind::Press { .. }) {
                    self.m.exit = true;
                }
                continue;
            }
            let (x, y) = e.position;
            let tile = self.tile_at(x, y);
            match e.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    if self.drag.is_some() {
                        self.slide(x, false);
                    }
                    let hover = tile.as_ref().and_then(|t| t.at);
                    let close = tile.as_ref().is_some_and(|t| t.style == Style::Close);
                    if hover != self.hover || close != self.close_hot {
                        self.hover = hover;
                        self.close_hot = close;
                        self.dirty = true;
                    }
                }
                PointerEventKind::Leave { .. } => {
                    if self.hover.is_some() || self.close_hot {
                        self.hover = None;
                        self.close_hot = false;
                        self.dirty = true;
                    }
                }
                PointerEventKind::Press { button, .. }
                    if Button::from_linux(button) == Button::Left =>
                {
                    if let Some(Tile {
                        cell:
                            Cell {
                                action: Action::Adjust(s),
                                ..
                            },
                        rect,
                        ..
                    }) = tile
                    {
                        self.drag = Some((s, rect, Instant::now() - Duration::from_millis(16), 0.));
                        self.slide(x, false);
                    }
                }
                PointerEventKind::Release { button, .. } => {
                    if self.drag.is_some() {
                        self.slide(x, true);
                    } else if let Some(t) = tile {
                        match Button::from_linux(button) {
                            Button::Left => {
                                // Split tile: the chevron strip has its own action.
                                let chevron =
                                    matches!(t.cell.kind, Kind::Tile { chevron: true, .. })
                                        && t.cell.alt != Action::None
                                        && x >= t.rect.x + t.rect.w - CHEVRON;
                                self.action(if chevron { t.cell.alt } else { t.cell.action })
                            }
                            Button::Middle => {
                                if let Action::Copy(id) = t.cell.action {
                                    if let Err(e) = self.m.delete(id) {
                                        self.m.error = e.to_string();
                                    }
                                    self.dirty = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let steps =
                        self.wheel
                            .feed(vertical.discrete, vertical.absolute, vertical.stop);
                    if steps != 0 {
                        self.target =
                            (self.target + steps as f64 * WHEEL).clamp(0., self.max_scroll);
                        self.dirty = true;
                    }
                }
                _ => {}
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

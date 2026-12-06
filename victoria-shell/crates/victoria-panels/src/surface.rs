use super::{Action, Cell, Model, Options, Result, Slider, Update};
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
    shm::{Shm, ShmHandler},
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
    shm::{Canvas, RenderOutcome, ShmCanvas},
    surface::{ScaleGlobals, ScaleHandler, SurfaceScale},
    text::TextRenderer,
};

#[derive(Clone, PartialEq)]
enum Style {
    Title,
    Query,
    Body,
    Footer,
}
#[derive(Clone)]
struct Tile {
    rect: RectF,
    cell: Cell,
    style: Style,
    selected: bool,
    image: Option<Arc<Pixmap>>,
}
impl Tile {
    fn same(&self, b: &Self) -> bool {
        self.rect == b.rect
            && self.cell == b.cell
            && self.style == b.style
            && self.selected == b.selected
            && match (&self.image, &b.image) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}
struct Window {
    layer: LayerSurface,
    scale: SurfaceScale,
    canvas: Option<ShmCanvas>,
    configured: bool,
    frame: bool,
}
struct State {
    m: Model,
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
    first: bool,
    started: bool,
    dirty: bool,
    scroll: usize,
    selected: (usize, usize),
    wheel: ScrollAccumulator,
    drag: Option<(Slider, RectF, Instant, f64)>,
    qh: QueueHandle<Self>,
    rows: usize,
    visible: usize,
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
        PanelKind::Control => (460, 724),
        PanelKind::Calendar => (360, 402),
        PanelKind::Mixer => (440, 490),
        PanelKind::Media => (416, 496),
        PanelKind::Tray => (352, 396),
        _ => (504, 460),
    };
    let file = PathBuf::from("/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf");
    let text = if file.is_file() {
        TextRenderer::with_files(&[file])
    } else {
        TextRenderer::new()
    };
    let mut app = State {
        m,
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
        first: true,
        started: false,
        dirty: true,
        scroll: 0,
        selected: (0, 0),
        wheel: Default::default(),
        drag: None,
        qh: qh.clone(),
        rows: 0,
        visible: 0,
        clock_id: None,
        presentation: globals.bind(&qh, 1..=1, ()).ok(),
        trace: std::env::var_os("VICTORIA_PANEL_TRACE").map(PathBuf::from),
    };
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
    app.height = height.min((oh - 50).max(1) as u32);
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
impl State {
    fn layout(&mut self) -> Vec<Tile> {
        let rows = self.m.rows();
        self.rows = rows.len();
        let width = self.width as f64;
        let height = self.height as f64;
        let mut tiles = vec![];
        let mut add = |rect: RectF, cell: Cell, style, selected| {
            let image = cell
                .image
                .as_ref()
                .and_then(|k| self.m.images.get(k))
                .cloned();
            tiles.push(Tile {
                rect,
                cell,
                style,
                selected,
                image,
            });
        };
        add(
            RectF::new(16., 12., width - 32., 36.),
            Cell::label(self.m.title()),
            Style::Title,
            false,
        );
        let mut y = 58.;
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
            add(
                RectF::new(16., 54., width - 32., 34.),
                Cell::label(label),
                Style::Query,
                false,
            );
            y = 98.;
        }
        self.scroll = self.scroll.min(rows.len().saturating_sub(1));
        self.visible = 0;
        let mut clip_ids = vec![];
        for (idx, row) in rows.iter().enumerate().skip(self.scroll) {
            let h = if row.iter().any(|c| c.cover) {
                116.
            } else {
                32.
            };
            if y + h > height - 30. {
                break;
            }
            self.visible += 1;
            let total = row
                .iter()
                .map(|c| if c.wide { 2 } else { 1 })
                .sum::<usize>()
                .max(1) as f64;
            let unit = (width - 32. - 6. * row.len().saturating_sub(1) as f64) / total;
            let mut x = 16.;
            for (col, cell) in row.iter().enumerate() {
                let w = if cell.wide { 2. * unit } else { unit };
                let mut cell = cell.clone();
                if let Some((slider, _, _, v)) = &self.drag {
                    if cell.action == Action::Adjust(slider.clone()) {
                        cell.slider = Some(*v);
                    }
                }
                if let Action::Copy(id) = cell.action {
                    clip_ids.push(id);
                }
                add(
                    RectF::new(x, y, w, h),
                    cell,
                    Style::Body,
                    self.selected == (idx, col),
                );
                x += w + 6.;
            }
            y += h + 5.;
        }
        let footer = if !self.m.error.is_empty() {
            self.m.error.clone()
        } else if self.visible < rows.len() {
            format!(
                "{}–{} / {}",
                self.scroll + 1,
                self.scroll + self.visible,
                rows.len()
            )
        } else {
            String::new()
        };
        add(
            RectF::new(16., height - 26., width - 32., 18.),
            Cell::label(footer),
            Style::Footer,
            false,
        );
        self.m.visible_thumbs(&clip_ids);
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
        let tiles = self.layout();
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
        let mut damage = Region::new();
        for i in 0..tiles.len().max(self.tiles.len()) {
            let a = self.tiles.get(i);
            let b = tiles.get(i);
            if a.zip(b).is_some_and(|(a, b)| a.same(b)) {
                continue;
            }
            for t in [a, b].into_iter().flatten() {
                damage.add(t.rect.inflate(1.).to_physical(scale));
            }
        }
        canvas.damage(&damage);
        self.tiles = tiles;
        let surf = win.layer.wl_surface();
        win.scale.apply(surf, self.width, self.height);
        if let RenderOutcome::Attached(_) = canvas.render(surf, sc, |c| {
            c.clear(Color::TRANSPARENT);
            let (pw, ph) = (w as f32, h as f32);
            rounded(c, 0., 0., pw, ph, 14. * sc, rgb(102, 86, 99));
            rounded(
                c,
                sc,
                sc,
                pw - 2. * sc,
                ph - 2. * sc,
                13. * sc,
                rgb(27, 24, 30),
            );
            for t in &self.tiles {
                if c.needs(&t.rect.to_physical(scale)) {
                    paint(c, &mut self.text, t);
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
    }
    fn action(&mut self, a: Action) {
        if let Err(e) = self.m.act(a) {
            self.m.error = e.to_string();
        }
        self.dirty = true;
    }
    fn move_selection(&mut self, by: isize) {
        let rows = self.m.rows();
        if rows.is_empty() {
            return;
        }
        self.selected.0 = self
            .selected
            .0
            .saturating_add_signed(by)
            .min(rows.len() - 1);
        self.selected.1 = self
            .selected
            .1
            .min(rows[self.selected.0].len().saturating_sub(1));
        if self.selected.0 < self.scroll {
            self.scroll = self.selected.0;
        } else if self.selected.0 >= self.scroll + self.visible {
            self.scroll = self
                .selected
                .0
                .saturating_sub(self.visible.saturating_sub(1));
        }
        self.dirty = true;
    }
    fn slide(&mut self, x: f64, release: bool) {
        let Some((slider, rect, last, value)) = &mut self.drag else {
            return;
        };
        let f = ((x - rect.x - 8.) / (rect.w - 16.).max(1.)).clamp(0., 1.);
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
}
fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgba8(r, g, b, 255)
}
// Opaque popup surfaces have only solid rounded cards. Fill the interior
// by scanline and blend the two antialiased edge pixels, clipped to damage.
fn rounded(c: &mut Canvas<'_>, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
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
    for clip in c.region.rects() {
        let Some(area) = clip.intersect(&bounds) else {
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
            let row = &mut c.pixmap.pixels_mut()[j as usize * stride..][..stride];
            let (a, b) = (
                (left.ceil() as i32).max(area.x),
                (right.floor() as i32).min(area.right()),
            );
            if a < b {
                row[a as usize..b as usize].fill(px);
            }
            for (i, alpha) in [
                (left.floor() as i32, left.ceil() - left),
                (right.floor() as i32, right - right.floor()),
            ] {
                if i >= area.x && i < area.right() && alpha > 0. {
                    let old = row[i as usize];
                    let blend =
                        |a: u8, b: u8| (a as f32 * alpha + b as f32 * (1. - alpha)).round() as u8;
                    row[i as usize] = tiny_skia::PremultipliedColorU8::from_rgba(
                        blend(px.red(), old.red()),
                        blend(px.green(), old.green()),
                        blend(px.blue(), old.blue()),
                        blend(255, old.alpha()),
                    )
                    .unwrap();
                }
            }
        }
    }
}
fn paint(c: &mut Canvas<'_>, text: &mut TextRenderer, t: &Tile) {
    let sc = c.scale;
    let (x, y, w, h) = (
        t.rect.x as f32 * sc,
        t.rect.y as f32 * sc,
        t.rect.w as f32 * sc,
        t.rect.h as f32 * sc,
    );
    let body = t.style == Style::Body;
    let button = t.cell.action != Action::None;
    let accent = rgb(221, 172, 200);
    if body && (button || t.cell.active) || t.style == Style::Query {
        rounded(
            c,
            x,
            y,
            w,
            h,
            7. * sc,
            if t.cell.active {
                rgb(93, 65, 83)
            } else if t.selected && button {
                rgb(71, 53, 66)
            } else {
                rgb(47, 42, 51)
            },
        );
    }
    let mut left = if t.style == Style::Title { 0. } else { 9. * sc };
    if let Some(image) = &t.image {
        let size = if t.cell.cover { h - 4. * sc } else { 24. * sc };
        let ix = if t.cell.cover {
            x + (w - size) * 0.5
        } else {
            x + 5. * sc
        };
        let iy = y + (h - size) * 0.5;
        draw_image(c, image, ix, iy, size);
        if !t.cell.cover {
            left += size;
        }
    }
    if let Some(f) = t.cell.slider {
        let bar = (w - 18. * sc).max(1.);
        c.fill_rect(x + 9. * sc, y + h - 5. * sc, bar, 2. * sc, rgb(92, 78, 89));
        c.fill_rect(
            x + 9. * sc,
            y + h - 5. * sc,
            bar * f as f32,
            2. * sc,
            accent,
        );
    }
    let px = match t.style {
        Style::Title => 22.,
        Style::Footer => 11.,
        _ => 13.,
    } * sc;
    let fg = if t.style == Style::Footer || (!button && body && !t.cell.active) {
        rgb(202, 190, 201)
    } else {
        rgb(246, 237, 243)
    };
    let sanitized = t
        .cell
        .label
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(512)
        .collect::<String>();
    let content = elide(&sanitized, (w - left - 6. * sc).max(1.) as f64, |s| {
        text.measure(s, px, false) as f64
    });
    let shaped = text.shape(&content, px, false);
    let centered = body && !t.cell.wide && t.image.is_none() && w < 180. * sc;
    let tx = if centered {
        x + (w - shaped.width) * 0.5
    } else {
        x + left
    };
    let ty = y + (h - px * 1.3) * 0.5 - if t.cell.slider.is_some() { 2. * sc } else { 0. };
    text.draw(&mut c.pixmap, c.region, &shaped, tx, ty, fg);
}
fn draw_image(c: &mut Canvas<'_>, image: &Pixmap, x: f32, y: f32, side: f32) {
    let ratio = (side / image.width() as f32).min(side / image.height() as f32);
    let w = image.width() as f32 * ratio;
    let h = image.height() as f32 * ratio;
    let x = x + (side - w) * 0.5;
    let y = y + (side - h) * 0.5;
    let r = (6. * c.scale).min(w * 0.5).min(h * 0.5);
    let stride = c.width() as usize;
    let bound =
        victoria_common::layout::Rect::new(x as i32, y as i32, w.ceil() as i32, h.ceil() as i32);
    for rect in c.region.rects() {
        if let Some(area) = rect.intersect(&bound) {
            for j in area.y..area.bottom() {
                for i in area.x..area.right() {
                    let a = i as f32 + 0.5 - x;
                    let b = j as f32 + 0.5 - y;
                    if (a - a.clamp(r, w - r)).powi(2) + (b - b.clamp(r, h - r)).powi(2) > r * r {
                        continue;
                    }
                    let src = image.pixels()[((b / ratio) as u32).min(image.height() - 1) as usize
                        * image.width() as usize
                        + ((a / ratio) as u32).min(image.width() - 1) as usize];
                    if src.alpha() > 0 {
                        c.pixmap.pixels_mut()[j as usize * stride + i as usize] = src;
                    }
                }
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
        _: &WlSurface,
        scale: u32,
    ) {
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
        _: &WlSurface,
        scale: i32,
    ) {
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
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.m.exit = true;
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
        if self.focused {
            self.m.exit = true;
        }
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
            Keysym::Left => self.selected.1 = self.selected.1.saturating_sub(1),
            Keysym::Right => {
                if let Some(row) = rows.get(self.selected.0) {
                    self.selected.1 = (self.selected.1 + 1).min(row.len().saturating_sub(1));
                }
            }
            Keysym::Return | Keysym::KP_Enter => {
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
                self.scroll = 0;
            }
            _ if self.m.search() => {
                if let Some(s) = e.utf8.filter(|s| s.chars().all(|c| !c.is_control())) {
                    if self.m.query.len() + s.len() <= 256 {
                        self.m.query.push_str(&s);
                        self.selected = (0, 0);
                        self.scroll = 0;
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
            let (x, y) = e.position;
            let tile = self.tiles.iter().find(|t| t.rect.contains(x, y)).cloned();
            match e.kind {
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
                PointerEventKind::Motion { .. } if self.drag.is_some() => self.slide(x, false),
                PointerEventKind::Release { button, .. } => {
                    if self.drag.is_some() {
                        self.slide(x, true);
                    } else if let Some(t) = tile {
                        match Button::from_linux(button) {
                            Button::Left => self.action(t.cell.action),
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
                    self.scroll = self
                        .scroll
                        .saturating_add_signed(steps as isize)
                        .min(self.rows.saturating_sub(self.visible.max(1)));
                    self.dirty = true;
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

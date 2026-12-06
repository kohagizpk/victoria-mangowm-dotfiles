//! Double-buffered SHM canvas with partial damage.
//!
//! Two premultiplied 32-bit buffers per surface. Each buffer remembers the
//! regions that went out of date since it was last presented; before it is
//! reused those regions are repaired (redrawn with clipping) together with the
//! new changes. Only the changes since the previous commit are sent with
//! `wl_surface.damage_buffer`. A buffer still held by the compositor is never
//! written: when both are busy the damage accumulates until a frame/release.
//!
//! Pixel order: tiny-skia writes `[R, G, B, A]` bytes. `ABGR8888` has exactly
//! that memory layout on little-endian machines, so it is used without any
//! conversion when the compositor offers it. With `ARGB8888` (`[B, G, R, A]`)
//! red and blue are swapped only inside the repaired rectangles.

use smithay_client_toolkit::reexports::client::protocol::{wl_shm, wl_surface::WlSurface};
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::Shm;
use tiny_skia::{FillRule, Mask, Paint, Path, PathBuilder, PixmapMut, Transform};
use victoria_common::layout::{Rect, Region};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelOrder {
    /// `ABGR8888`: bytes R, G, B, A — tiny-skia's own order.
    Rgba,
    /// `ARGB8888`: bytes B, G, R, A — swap within damage.
    Bgra,
}

/// Prefer the format that needs no conversion. `ARGB8888` is mandatory.
pub fn choose_format(formats: &[wl_shm::Format]) -> (wl_shm::Format, PixelOrder) {
    if cfg!(target_endian = "little") && formats.contains(&wl_shm::Format::Abgr8888) {
        (wl_shm::Format::Abgr8888, PixelOrder::Rgba)
    } else {
        (wl_shm::Format::Argb8888, PixelOrder::Bgra)
    }
}

/// Swap R and B inside `rect` of a `width`-pixel-wide RGBA buffer.
pub fn swizzle_rect(data: &mut [u8], width: u32, rect: &Rect) {
    let stride = width as usize * 4;
    for y in rect.y..rect.bottom() {
        let row = y as usize * stride;
        let start = row + rect.x as usize * 4;
        let end = row + rect.right() as usize * 4;
        for px in data[start..end].chunks_exact_mut(4) {
            px.swap(0, 2);
        }
    }
}

/// Damage bookkeeping of two buffers, independent of Wayland.
#[derive(Debug, Clone)]
pub struct DamageTracker {
    /// Regions each buffer must repair before it is presented again.
    stale: [Region; 2],
    /// Frame counter at the last presentation of each buffer.
    pub generation: [u64; 2],
    frame: u64,
    width: i32,
    height: i32,
    last: Option<usize>,
}

impl DamageTracker {
    /// A new pair: both buffers have never been drawn.
    pub fn new(width: i32, height: i32) -> DamageTracker {
        DamageTracker {
            stale: [Region::full(width, height), Region::full(width, height)],
            generation: [0, 0],
            frame: 0,
            width,
            height,
            last: None,
        }
    }

    /// Order in which buffers should be tried: the one not presented last.
    pub fn preference(&self) -> [usize; 2] {
        match self.last {
            Some(0) => [1, 0],
            _ => [0, 1],
        }
    }

    /// Everything buffer `index` must redraw to show the current state with
    /// `changes` applied.
    pub fn repair(&self, index: usize, changes: &Region) -> Region {
        let mut r = self.stale[index].clone();
        r.add_region(changes);
        r.clip(self.width, self.height)
    }

    /// Buffer `index` now shows the current state; the other buffer missed
    /// `changes`.
    pub fn presented(&mut self, index: usize, changes: &Region) {
        self.frame += 1;
        self.generation[index] = self.frame;
        self.stale[index].clear();
        self.stale[1 - index].add_region(&changes.clip(self.width, self.height));
        self.last = Some(index);
    }

    pub fn stale(&self, index: usize) -> &Region {
        &self.stale[index]
    }
}

/// What `ShmCanvas::render` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderOutcome {
    /// A buffer was attached with this damage; commit the surface.
    Attached(Region),
    /// Both buffers are held by the compositor: damage kept for later.
    Busy,
    /// Nothing changed.
    Idle,
}

/// Drawing context of one frame: the pixmap, a clip mask covering the
/// repaired region and the scale factor.
pub struct Canvas<'a> {
    pub pixmap: PixmapMut<'a>,
    pub mask: &'a Mask,
    pub region: &'a Region,
    pub scale: f32,
}

impl Canvas<'_> {
    pub fn width(&self) -> u32 {
        self.pixmap.width()
    }

    pub fn height(&self) -> u32 {
        self.pixmap.height()
    }

    /// Replace the repaired pixels with `color` (no blending).
    pub fn clear(&mut self, color: tiny_skia::Color) {
        let c = color.premultiply().to_color_u8();
        let w = self.pixmap.width() as i32;
        let pixels = self.pixmap.pixels_mut();
        for r in self.region.rects() {
            for y in r.y..r.bottom() {
                let row = (y * w) as usize;
                pixels[row + r.x as usize..row + r.right() as usize].fill(c);
            }
        }
    }

    pub fn fill_path(&mut self, path: &Path, color: tiny_skia::Color) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        self.pixmap.fill_path(
            path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            Some(self.mask),
        );
    }

    /// Physical rectangle in pixels, clipped by the mask.
    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: tiny_skia::Color) {
        if let Some(rect) = tiny_skia::Rect::from_xywh(x, y, w, h) {
            let path = PathBuilder::from_rect(rect);
            self.fill_path(&path, color);
        }
    }

    pub fn fill_rounded(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        color: tiny_skia::Color,
    ) {
        if let Some(path) = rounded_rect(x, y, w, h, radius) {
            self.fill_path(&path, color);
        }
    }

    /// Does the repaired region touch this physical rectangle?
    pub fn needs(&self, rect: &Rect) -> bool {
        self.region.intersects(rect)
    }
}

/// A rounded rectangle path (quadratic corners).
pub fn rounded_rect(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
    if r < 0.5 {
        return Some(PathBuilder::from_rect(tiny_skia::Rect::from_xywh(
            x, y, w, h,
        )?));
    }
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Two SHM buffers of one surface.
pub struct ShmCanvas {
    pool: SlotPool,
    buffers: [Option<Buffer>; 2],
    width: u32,
    height: u32,
    format: wl_shm::Format,
    pub order: PixelOrder,
    tracker: DamageTracker,
    /// Changes since the last commit, not yet presented anywhere.
    pending: Region,
    mask: Mask,
    mask_region: Region,
}

impl ShmCanvas {
    pub fn new(shm: &Shm, width: u32, height: u32) -> Option<ShmCanvas> {
        let (format, order) = choose_format(shm.formats());
        let width = width.max(1);
        let height = height.max(1);
        let pool = SlotPool::new((width * height * 4 * 2) as usize, shm).ok()?;
        Some(ShmCanvas {
            pool,
            buffers: [None, None],
            width,
            height,
            format,
            order,
            tracker: DamageTracker::new(width as i32, height as i32),
            pending: Region::full(width as i32, height as i32),
            mask: Mask::new(width, height)?,
            mask_region: Region::new(),
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// New size: old buffers are dropped (destroyed once released) and the
    /// whole surface is damaged.
    pub fn resize(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        if (width, height) == (self.width, self.height) {
            return;
        }
        self.buffers = [None, None];
        let needed = (width * height * 4 * 2) as usize;
        if self.pool.len() < needed {
            let _ = self.pool.resize(needed);
        }
        self.width = width;
        self.height = height;
        self.tracker = DamageTracker::new(width as i32, height as i32);
        self.pending = Region::full(width as i32, height as i32);
        self.mask = Mask::new(width, height).expect("non-zero mask");
        self.mask_region.clear();
    }

    /// Mark a physical region as changed.
    pub fn damage(&mut self, region: &Region) {
        self.pending
            .add_region(&region.clip(self.width as i32, self.height as i32));
    }

    pub fn damage_all(&mut self) {
        self.pending = Region::full(self.width as i32, self.height as i32);
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn ensure_buffer(&mut self, index: usize) -> bool {
        if self.buffers[index].is_some() {
            return true;
        }
        let stride = (self.width * 4) as i32;
        match self
            .pool
            .create_buffer(self.width as i32, self.height as i32, stride, self.format)
        {
            Ok((buffer, _)) => {
                self.buffers[index] = Some(buffer);
                true
            }
            Err(_) => false,
        }
    }

    fn set_mask(&mut self, region: &Region) {
        let w = self.width as usize;
        let data = self.mask.data_mut();
        for r in self.mask_region.rects() {
            for y in r.y..r.bottom() {
                let row = y as usize * w;
                data[row + r.x as usize..row + r.right() as usize].fill(0);
            }
        }
        for r in region.rects() {
            for y in r.y..r.bottom() {
                let row = y as usize * w;
                data[row + r.x as usize..row + r.right() as usize].fill(255);
            }
        }
        self.mask_region = region.clone();
    }

    /// Draw the pending changes into a free buffer and attach it.
    pub fn render(
        &mut self,
        surface: &WlSurface,
        scale: f32,
        draw: impl FnOnce(&mut Canvas<'_>),
    ) -> RenderOutcome {
        if self.pending.is_empty() {
            return RenderOutcome::Idle;
        }
        let mut chosen = None;
        for index in self.tracker.preference() {
            if !self.ensure_buffer(index) {
                continue;
            }
            let buffer = self.buffers[index].as_ref().expect("created");
            if buffer.canvas(&mut self.pool).is_some() {
                chosen = Some(index);
                break;
            }
        }
        let Some(index) = chosen else {
            return RenderOutcome::Busy;
        };
        let repair = self.tracker.repair(index, &self.pending);
        self.set_mask(&repair);
        let (width, height, order) = (self.width, self.height, self.order);
        {
            let buffer = self.buffers[index].as_ref().expect("created");
            let data = buffer.canvas(&mut self.pool).expect("free buffer");
            // The drawer clears every repaired pixel first (`Canvas::clear`), so
            // stale bytes are never read and need no conversion here.
            if let Some(pixmap) = PixmapMut::from_bytes(data, width, height) {
                let mut canvas = Canvas {
                    pixmap,
                    mask: &self.mask,
                    region: &repair,
                    scale,
                };
                draw(&mut canvas);
            }
            if order == PixelOrder::Bgra {
                for r in repair.rects() {
                    swizzle_rect(data, width, r);
                }
            }
        }
        let buffer = self.buffers[index].as_ref().expect("created");
        if buffer.attach_to(surface).is_err() {
            return RenderOutcome::Busy;
        }
        for r in self.pending.rects() {
            surface.damage_buffer(r.x, r.y, r.w, r.h);
        }
        let damage = std::mem::take(&mut self.pending);
        self.tracker.presented(index, &damage);
        RenderOutcome::Attached(damage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_choice() {
        let (f, o) = choose_format(&[wl_shm::Format::Argb8888, wl_shm::Format::Xrgb8888]);
        assert_eq!((f, o), (wl_shm::Format::Argb8888, PixelOrder::Bgra));
        if cfg!(target_endian = "little") {
            let (f, o) = choose_format(&[wl_shm::Format::Argb8888, wl_shm::Format::Abgr8888]);
            assert_eq!((f, o), (wl_shm::Format::Abgr8888, PixelOrder::Rgba));
        }
    }

    #[test]
    fn swizzle_only_inside_rect() {
        let mut data: Vec<u8> = (0..4 * 4 * 2).map(|i| i as u8).collect();
        let original = data.clone();
        swizzle_rect(&mut data, 4, &Rect::new(1, 0, 2, 1));
        assert_eq!(&data[0..4], &original[0..4]);
        assert_eq!(&data[4..8], &[6, 5, 4, 7]);
        assert_eq!(&data[12..16], &original[12..16]);
        assert_eq!(&data[16..], &original[16..]);
    }

    #[test]
    fn double_buffer_repairs_what_the_other_buffer_missed() {
        let mut t = DamageTracker::new(100, 10);
        // First frame: everything, buffer 0.
        let first = t.preference()[0];
        assert_eq!(first, 0);
        assert_eq!(
            t.repair(0, &Region::new()).bounds(),
            Rect::new(0, 0, 100, 10)
        );
        t.presented(0, &Region::full(100, 10));
        // Second frame goes to buffer 1, which was never drawn: full repair,
        // but only the clock is sent as damage.
        let clock = {
            let mut r = Region::new();
            r.add(Rect::new(80, 0, 20, 10));
            r
        };
        assert_eq!(t.preference(), [1, 0]);
        assert_eq!(t.repair(1, &clock).bounds(), Rect::new(0, 0, 100, 10));
        t.presented(1, &clock);
        // Third frame: back to buffer 0, which missed the clock change.
        let tags = {
            let mut r = Region::new();
            r.add(Rect::new(0, 0, 30, 10));
            r
        };
        assert_eq!(t.preference(), [0, 1]);
        let repair = t.repair(0, &tags);
        assert!(
            repair.intersects(&Rect::new(80, 0, 20, 10)),
            "missed clock repaired"
        );
        assert!(
            repair.intersects(&Rect::new(0, 0, 30, 10)),
            "new change drawn"
        );
        assert!(
            !repair.intersects(&Rect::new(40, 0, 30, 10)),
            "untouched pixels left alone"
        );
        t.presented(0, &tags);
        // Buffer 1 now only misses the tags change.
        assert_eq!(t.stale(1).rects(), &[Rect::new(0, 0, 30, 10)]);
        assert!(t.stale(0).is_empty());
        assert!(t.generation[0] > t.generation[1]);
    }

    #[test]
    fn busy_buffer_keeps_both_stale_sets() {
        let mut t = DamageTracker::new(50, 10);
        t.presented(0, &Region::full(50, 10));
        t.presented(1, &Region::full(50, 10));
        let mut a = Region::new();
        a.add(Rect::new(0, 0, 5, 10));
        // Buffer 0 is preferred; if it were busy we would try buffer 1, whose
        // repair includes only the new change.
        assert_eq!(t.repair(1, &a).rects(), &[Rect::new(0, 0, 5, 10)]);
    }

    #[test]
    fn rounded_path() {
        assert!(rounded_rect(0.0, 0.0, 10.0, 10.0, 3.0).is_some());
        assert!(rounded_rect(0.0, 0.0, 0.0, 10.0, 3.0).is_none());
    }
}

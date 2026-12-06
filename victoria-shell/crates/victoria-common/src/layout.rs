//! Pure geometry of the bar: fractional scale arithmetic, rectangles and
//! regions, the diff that turns two chip layouts into damage, and the
//! three-zone layout with overflow handling.

/// Physical size of a logical dimension at `scale120` (wp_fractional_scale
/// units of 1/120): rounded to the nearest integer, ties up.
pub fn physical(logical: u32, scale120: u32) -> u32 {
    ((logical as u64 * scale120 as u64 + 60) / 120) as u32
}

/// An integer rectangle (physical pixels, or logical when stated).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn right(&self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }

    pub fn area(&self) -> i64 {
        if self.is_empty() {
            0
        } else {
            self.w as i64 * self.h as i64
        }
    }

    pub fn intersect(&self, o: &Rect) -> Option<Rect> {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        (r > x && b > y).then(|| Rect::new(x, y, r - x, b - y))
    }

    pub fn intersects(&self, o: &Rect) -> bool {
        self.intersect(o).is_some()
    }

    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x = self.x.min(o.x);
        let y = self.y.min(o.y);
        let r = self.right().max(o.right());
        let b = self.bottom().max(o.bottom());
        Rect::new(x, y, r - x, b - y)
    }

    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x as f64
            && py >= self.y as f64
            && px < self.right() as f64
            && py < self.bottom() as f64
    }

    pub fn clamp_to(&self, w: i32, h: i32) -> Option<Rect> {
        self.intersect(&Rect::new(0, 0, w, h))
    }
}

/// A logical rectangle with fractional edges.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl RectF {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> RectF {
        RectF { x, y, w, h }
    }

    /// Physical rectangle covering this logical one: floor of the start,
    /// ceil of the end, so antialiased edges are always inside the damage.
    pub fn to_physical(&self, scale120: u32) -> Rect {
        let s = scale120 as f64 / 120.0;
        let x0 = (self.x * s).floor() as i32;
        let y0 = (self.y * s).floor() as i32;
        let x1 = ((self.x + self.w) * s).ceil() as i32;
        let y1 = ((self.y + self.h) * s).ceil() as i32;
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }

    pub fn inflate(&self, d: f64) -> RectF {
        RectF::new(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }
}

/// A set of rectangles. Overlapping or touching rectangles are merged, and
/// the list is collapsed into the bounding box when it grows past `MAX`
/// (one big upload is cheaper than many tiny ones).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Region {
    rects: Vec<Rect>,
}

impl Region {
    const MAX: usize = 16;

    pub fn new() -> Region {
        Region::default()
    }

    pub fn full(w: i32, h: i32) -> Region {
        let mut r = Region::new();
        r.add(Rect::new(0, 0, w, h));
        r
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    pub fn clear(&mut self) {
        self.rects.clear();
    }

    pub fn add(&mut self, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        let mut merged = rect;
        loop {
            let before = self.rects.len();
            self.rects.retain(|r| {
                let touching = r.x <= merged.right()
                    && merged.x <= r.right()
                    && r.y <= merged.bottom()
                    && merged.y <= r.bottom();
                if touching
                    && (r.union(&merged).area() <= r.area() + merged.area()
                        || r.intersects(&merged))
                {
                    merged = merged.union(r);
                    false
                } else {
                    true
                }
            });
            if self.rects.len() == before {
                break;
            }
        }
        self.rects.push(merged);
        if self.rects.len() > Self::MAX {
            let bbox = self.bounds();
            self.rects.clear();
            self.rects.push(bbox);
        }
    }

    pub fn add_region(&mut self, other: &Region) {
        for r in &other.rects {
            self.add(*r);
        }
    }

    pub fn bounds(&self) -> Rect {
        self.rects
            .iter()
            .fold(Rect::default(), |acc, r| acc.union(r))
    }

    pub fn clip(&self, w: i32, h: i32) -> Region {
        let mut out = Region::new();
        for r in &self.rects {
            if let Some(c) = r.clamp_to(w, h) {
                out.add(c);
            }
        }
        out
    }

    pub fn intersects(&self, rect: &Rect) -> bool {
        self.rects.iter().any(|r| r.intersects(rect))
    }

    pub fn area(&self) -> i64 {
        self.rects.iter().map(Rect::area).sum()
    }
}

/// What the bar drew for one chip in the last frame.
#[derive(Debug, Clone, PartialEq)]
pub struct ChipBox {
    pub id: String,
    /// Logical horizontal span (the full bar height is assumed).
    pub x: f64,
    pub w: f64,
    /// Hash of everything that affects its pixels (text, colours, state).
    pub content: u64,
}

/// Damage between two frames, in physical pixels: for every chip that
/// changed content, moved, appeared or disappeared, the union of its old and
/// new boxes, widened by one logical pixel for antialiasing.
pub fn diff_chips(old: &[ChipBox], new: &[ChipBox], height: f64, scale120: u32) -> Region {
    let mut region = Region::new();
    let mut add = |x: f64, w: f64| {
        region.add(RectF::new(x - 1.0, 0.0, w + 2.0, height).to_physical(scale120));
    };
    for n in new {
        match old.iter().find(|o| o.id == n.id) {
            Some(o) => {
                if o.x != n.x || o.w != n.w {
                    add(o.x, o.w);
                    add(n.x, n.w);
                } else if o.content != n.content {
                    add(n.x, n.w);
                }
            }
            None => add(n.x, n.w),
        }
    }
    for o in old {
        if !new.iter().any(|n| n.id == o.id) {
            add(o.x, o.w);
        }
    }
    region
}

/// Input of the zone layout: one entry per visible chip.
#[derive(Debug, Clone, PartialEq)]
pub struct Measure {
    /// Natural content width (text + icon), logical.
    pub natural: f64,
    /// Width the chip may shrink to by eliding its text (0 = not elidable).
    pub min: f64,
    /// Fixed width requested by the configuration or a tabular module.
    pub fixed: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placed {
    pub x: f64,
    pub w: f64,
    /// The text must be elided to fit.
    pub elided: bool,
    /// No room even after eliding: the chip goes to the overflow menu.
    pub hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoneMetrics {
    pub width: f64,
    pub padding: f64,
    /// Chip spacing; reduced towards `min_spacing` before eliding.
    pub spacing: f64,
    pub min_spacing: f64,
    /// Horizontal padding inside each chip.
    pub chip_padding: f64,
}

fn chip_width(m: &Measure, pad: f64) -> f64 {
    m.fixed.unwrap_or(m.natural + 2.0 * pad)
}

/// Lay out the three zones without overlap. Order of measures: left, center,
/// right. Strategy when the bar is too narrow: reduce spacing, then elide the
/// widest elidable chips, then hide chips from the end of each side zone
/// (they are offered in the overflow menu). Zones never overlap.
pub fn layout_zones(zones: [&[Measure]; 3], m: ZoneMetrics) -> [Vec<Placed>; 3] {
    let avail = (m.width - 2.0 * m.padding).max(0.0);
    let mut spacing = m.spacing;
    let pad = m.chip_padding;
    let total = |sp: f64, widths: &[Vec<f64>; 3]| -> f64 {
        let mut t = 0.0;
        let mut zones_used = 0usize;
        for w in widths {
            if !w.is_empty() {
                zones_used += 1;
                t += w.iter().sum::<f64>() + sp * (w.len() - 1) as f64;
            }
        }
        t + sp * zones_used.saturating_sub(1) as f64
    };
    let mut widths: [Vec<f64>; 3] =
        [0, 1, 2].map(|z| zones[z].iter().map(|x| chip_width(x, pad)).collect());
    let mut elided: [Vec<bool>; 3] = [0, 1, 2].map(|z| vec![false; zones[z].len()]);
    let mut hidden: [Vec<bool>; 3] = [0, 1, 2].map(|z| vec![false; zones[z].len()]);

    if total(spacing, &widths) > avail {
        spacing = m.min_spacing;
    }
    // Elide the widest elidable chip, step by step.
    while total(spacing, &widths) > avail {
        let mut best: Option<(usize, usize, f64)> = None;
        for z in 0..3 {
            for (i, item) in zones[z].iter().enumerate() {
                if hidden[z][i] || item.fixed.is_some() || item.min <= 0.0 {
                    continue;
                }
                let floor = item.min + 2.0 * pad;
                let slack = widths[z][i] - floor;
                if slack > 0.5 && best.map_or(true, |(_, _, s)| slack > s) {
                    best = Some((z, i, slack));
                }
            }
        }
        let Some((z, i, slack)) = best else { break };
        let excess = total(spacing, &widths) - avail;
        widths[z][i] -= slack.min(excess);
        elided[z][i] = true;
    }
    // Hide from the inner end of the side zones, then the center.
    while total(spacing, &widths) > avail {
        let pick = [2usize, 0, 1].into_iter().find_map(|z| {
            let order: Vec<usize> = if z == 2 {
                (0..widths[z].len()).collect()
            } else {
                (0..widths[z].len()).rev().collect()
            };
            order.into_iter().find(|&i| !hidden[z][i]).map(|i| (z, i))
        });
        let Some((z, i)) = pick else { break };
        hidden[z][i] = true;
        widths[z][i] = 0.0;
        // Hidden chips take no space; remove them from the sum by zeroing and
        // not counting spacing for them.
        let compact: [Vec<f64>; 3] = [0, 1, 2].map(|z| {
            widths[z]
                .iter()
                .zip(&hidden[z])
                .filter(|(_, h)| !**h)
                .map(|(w, _)| *w)
                .collect()
        });
        if total(spacing, &compact) <= avail {
            break;
        }
    }

    let visible_width = |z: usize| -> f64 {
        let ws: Vec<f64> = widths[z]
            .iter()
            .zip(&hidden[z])
            .filter(|(_, h)| !**h)
            .map(|(w, _)| *w)
            .collect();
        if ws.is_empty() {
            0.0
        } else {
            ws.iter().sum::<f64>() + spacing * (ws.len() - 1) as f64
        }
    };
    let place = |z: usize, start: f64| -> Vec<Placed> {
        let mut x = start;
        let mut out = Vec::with_capacity(widths[z].len());
        for i in 0..widths[z].len() {
            if hidden[z][i] {
                out.push(Placed {
                    x,
                    w: 0.0,
                    elided: false,
                    hidden: true,
                });
                continue;
            }
            out.push(Placed {
                x,
                w: widths[z][i],
                elided: elided[z][i],
                hidden: false,
            });
            x += widths[z][i] + spacing;
        }
        out
    };
    let left_w = visible_width(0);
    let center_w = visible_width(1);
    let right_w = visible_width(2);
    let left_end = m.padding + left_w;
    let right_start = m.width - m.padding - right_w;
    // Centered when possible, otherwise pushed between the side zones.
    let mut cx = (m.width - center_w) / 2.0;
    if left_w > 0.0 && cx < left_end + spacing {
        cx = left_end + spacing;
    }
    if right_w > 0.0 && cx + center_w > right_start - spacing {
        cx = right_start - spacing - center_w;
    }
    [place(0, m.padding), place(1, cx), place(2, right_start)]
}

/// Truncate `text` with an ellipsis so that `measure(result) <= max`.
pub fn elide(text: &str, max: f64, mut measure: impl FnMut(&str) -> f64) -> String {
    if measure(text) <= max {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        if measure(&candidate) <= max {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        return "…".into();
    }
    chars[..lo].iter().collect::<String>().trim_end().to_owned() + "…"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_scale_rounding() {
        // DP-1 at 160/120 (1.333…): 1920×30 → 2560×40.
        assert_eq!(physical(1920, 160), 2560);
        assert_eq!(physical(30, 160), 40);
        // DP-3 at 1.0.
        assert_eq!(physical(1920, 120), 1920);
        // 1.25: 29 * 1.25 = 36.25 → 36; 30 * 1.25 = 37.5 → 38 (tie up).
        assert_eq!(physical(29, 150), 36);
        assert_eq!(physical(30, 150), 38);
    }

    #[test]
    fn physical_rect_floor_ceil() {
        let r = RectF::new(10.2, 0.0, 5.0, 30.0).to_physical(160);
        assert_eq!(r, Rect::new(13, 0, 8, 40)); // 13.6 → 13, 20.26 → 21
    }

    #[test]
    fn region_merges_and_collapses() {
        let mut region = Region::new();
        region.add(Rect::new(0, 0, 10, 10));
        region.add(Rect::new(5, 0, 10, 10));
        assert_eq!(region.rects(), &[Rect::new(0, 0, 15, 10)]);
        region.add(Rect::new(100, 0, 10, 10));
        assert_eq!(region.rects().len(), 2);
        for i in 0..40 {
            region.add(Rect::new(200 + i * 20, 0, 5, 5));
        }
        assert!(region.rects().len() <= Region::MAX);
        assert!(region.bounds().contains(0.0, 0.0));
    }

    #[test]
    fn diff_only_changed_chips() {
        let a = vec![
            ChipBox {
                id: "tags".into(),
                x: 0.0,
                w: 100.0,
                content: 1,
            },
            ChipBox {
                id: "clock".into(),
                x: 900.0,
                w: 80.0,
                content: 7,
            },
        ];
        let mut b = a.clone();
        b[1].content = 8; // the clock ticked; tags untouched
        let d = diff_chips(&a, &b, 30.0, 120);
        assert_eq!(d.rects(), &[Rect::new(899, 0, 82, 30)]);
        assert!(!d.intersects(&Rect::new(0, 0, 98, 30)));
        // Identical frames: no damage.
        assert!(diff_chips(&a, &a, 30.0, 120).is_empty());
    }

    #[test]
    fn diff_moved_neighbour_and_removed_chip() {
        let a = vec![
            ChipBox {
                id: "mpris".into(),
                x: 500.0,
                w: 200.0,
                content: 1,
            },
            ChipBox {
                id: "cava".into(),
                x: 706.0,
                w: 60.0,
                content: 1,
            },
        ];
        let b = vec![
            ChipBox {
                id: "mpris".into(),
                x: 500.0,
                w: 150.0,
                content: 2,
            },
            ChipBox {
                id: "cava".into(),
                x: 656.0,
                w: 60.0,
                content: 1,
            },
        ];
        let d = diff_chips(&a, &b, 30.0, 160);
        let bounds = d.bounds();
        // Covers the old cava position and the new one at scale 4/3.
        assert!(bounds.x <= (499.0f64 * 4.0 / 3.0).floor() as i32);
        assert!(bounds.right() >= (767.0f64 * 4.0 / 3.0).ceil() as i32);
        let removed = diff_chips(&a, &b[..1], 30.0, 120);
        assert!(removed.intersects(&Rect::new(706, 0, 60, 30)));
    }

    fn m(natural: f64) -> Measure {
        Measure {
            natural,
            min: 0.0,
            fixed: None,
        }
    }

    #[test]
    fn zones_center_and_no_overlap() {
        let metrics = ZoneMetrics {
            width: 1000.0,
            padding: 8.0,
            spacing: 6.0,
            min_spacing: 2.0,
            chip_padding: 5.0,
        };
        let left = [m(40.0), m(40.0)];
        let center = [m(90.0)];
        let right = [m(60.0)];
        let [l, c, r] = layout_zones([&left, &center, &right], metrics);
        assert_eq!(l[0].x, 8.0);
        assert_eq!(l[1].x, 8.0 + 50.0 + 6.0);
        assert_eq!(c[0].x, (1000.0 - 100.0) / 2.0);
        assert_eq!(r[0].x + r[0].w, 1000.0 - 8.0);
    }

    #[test]
    fn zones_overflow_reduce_elide_hide() {
        let metrics = ZoneMetrics {
            width: 300.0,
            padding: 0.0,
            spacing: 10.0,
            min_spacing: 2.0,
            chip_padding: 0.0,
        };
        let left = [
            m(100.0),
            Measure {
                natural: 150.0,
                min: 30.0,
                fixed: None,
            },
        ];
        let center: [Measure; 0] = [];
        let right = [m(60.0)];
        let [l, _c, r] = layout_zones([&left, &center, &right], metrics);
        assert!(l[1].elided);
        let left_end = l[1].x + l[1].w;
        assert!(left_end <= r[0].x, "zones never overlap");
        // Far too narrow: chips are hidden, not overlapped.
        let tiny = ZoneMetrics {
            width: 120.0,
            ..metrics
        };
        let [l, _c, r] = layout_zones([&left, &center, &right], tiny);
        let visible_end = l
            .iter()
            .filter(|p| !p.hidden)
            .map(|p| p.x + p.w)
            .fold(0.0, f64::max);
        let right_start = r
            .iter()
            .filter(|p| !p.hidden)
            .map(|p| p.x)
            .fold(f64::MAX, f64::min);
        assert!(visible_end <= right_start || r.iter().all(|p| p.hidden));
        assert!(l.iter().chain(r.iter()).any(|p| p.hidden));
    }

    #[test]
    fn elide_text() {
        let measure = |s: &str| s.chars().count() as f64 * 10.0;
        assert_eq!(elide("hello", 100.0, measure), "hello");
        assert_eq!(elide("hello world", 60.0, measure), "hello…");
        assert_eq!(elide("hello", 5.0, measure), "…");
    }
}

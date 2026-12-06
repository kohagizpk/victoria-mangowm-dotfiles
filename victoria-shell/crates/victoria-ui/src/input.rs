//! Pointer input: hit regions, buttons and scroll accumulation.

use victoria_common::layout::RectF;

pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    Other(u32),
}

impl Button {
    pub fn from_linux(code: u32) -> Button {
        match code {
            BTN_LEFT => Button::Left,
            BTN_RIGHT => Button::Right,
            BTN_MIDDLE => Button::Middle,
            other => Button::Other(other),
        }
    }
}

/// Targets laid out in logical coordinates.
#[derive(Debug, Clone)]
pub struct HitMap<T> {
    items: Vec<(RectF, T)>,
}

impl<T> Default for HitMap<T> {
    fn default() -> Self {
        HitMap { items: Vec::new() }
    }
}

impl<T: Clone> HitMap<T> {
    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn push(&mut self, rect: RectF, target: T) {
        self.items.push((rect, target));
    }

    /// The topmost target under the pointer (last pushed wins).
    pub fn find(&self, x: f64, y: f64) -> Option<T> {
        self.items
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, t)| t.clone())
    }

    pub fn rect_of(&self, pred: impl Fn(&T) -> bool) -> Option<RectF> {
        self.items.iter().find(|(_, t)| pred(t)).map(|(r, _)| *r)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Turns wheel events into whole steps. Discrete events (`value120`, or the
/// legacy discrete count) map directly; touchpads accumulate until
/// `threshold` logical pixels.
#[derive(Debug, Clone)]
pub struct ScrollAccumulator {
    acc: f64,
    threshold: f64,
}

impl Default for ScrollAccumulator {
    fn default() -> Self {
        ScrollAccumulator {
            acc: 0.0,
            threshold: 12.0,
        }
    }
}

impl ScrollAccumulator {
    /// Positive steps = scroll down / away from the user.
    pub fn feed(&mut self, discrete: i32, absolute: f64, stop: bool) -> i32 {
        if stop {
            self.acc = 0.0;
            return 0;
        }
        if discrete != 0 {
            self.acc = 0.0;
            return discrete.signum() * discrete.abs().min(10);
        }
        self.acc += absolute;
        let steps = (self.acc / self.threshold).trunc();
        self.acc -= steps * self.threshold;
        steps as i32
    }
}

/// Last known pointer position on a surface.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PointerPos {
    pub x: f64,
    pub y: f64,
    pub inside: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_map_topmost() {
        let mut map = HitMap::default();
        map.push(RectF::new(0.0, 0.0, 100.0, 30.0), "zone");
        map.push(RectF::new(10.0, 0.0, 20.0, 30.0), "chip");
        assert_eq!(map.find(15.0, 5.0), Some("chip"));
        assert_eq!(map.find(50.0, 5.0), Some("zone"));
        assert_eq!(map.find(150.0, 5.0), None);
    }

    #[test]
    fn scroll_steps() {
        let mut s = ScrollAccumulator::default();
        assert_eq!(s.feed(1, 15.0, false), 1);
        assert_eq!(s.feed(-3, -45.0, false), -3);
        assert_eq!(s.feed(0, 5.0, false), 0);
        assert_eq!(s.feed(0, 8.0, false), 1);
        assert_eq!(s.feed(0, 0.0, true), 0);
        assert_eq!(s.feed(0, -11.0, false), 0);
    }

    #[test]
    fn buttons() {
        assert_eq!(Button::from_linux(0x110), Button::Left);
        assert_eq!(Button::from_linux(0x111), Button::Right);
        assert_eq!(Button::from_linux(0x115), Button::Other(0x115));
    }
}

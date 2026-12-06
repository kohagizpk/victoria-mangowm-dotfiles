//! The one Wallust palette of every Victoria binary (bar, panels, Settings).
//!
//! Source, first match wins: the current generation's
//! `local/current/waybar-colors.css`, then the installed
//! `waybar/colors.css`, then Wallust's `~/.cache/wallust/victoria-palette.json`.
//! The accent follows `color_mode` exactly as the Quickshell shell did:
//! `"fixed"` uses `settings.accent`, `"wallpaper"` uses
//! `Qt.lighter(color5, 1.6)`.

use std::path::PathBuf;

use tiny_skia::Color;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub fn color(self, alpha: f32) -> Color {
        Color::from_rgba8(
            self.0,
            self.1,
            self.2,
            (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
        )
    }

    /// Linear mix towards `other` (`t` = 0 → self, 1 → other).
    pub fn mix(self, other: Rgb, t: f32) -> Rgb {
        let m = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
        Rgb(m(self.0, other.0), m(self.1, other.1), m(self.2, other.2))
    }

    /// `self` at `alpha` composited over the opaque `base`.
    pub fn over(self, base: Rgb, alpha: f32) -> Rgb {
        base.mix(self, alpha.clamp(0.0, 1.0))
    }

    pub fn parse(hex: &str) -> Option<Rgb> {
        let h = hex.trim().trim_start_matches('#');
        if h.len() != 6 || !h.is_ascii() {
            return None;
        }
        let v = u32::from_str_radix(h, 16).ok()?;
        Some(Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
    }

    /// Relative luminance (sRGB, WCAG).
    pub fn luminance(self) -> f32 {
        let lin = |c: u8| {
            let c = c as f32 / 255.0;
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(self.0) + 0.7152 * lin(self.1) + 0.0722 * lin(self.2)
    }

    pub fn contrast(self, other: Rgb) -> f32 {
        let (a, b) = (self.luminance(), other.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn hsv(self) -> (f32, f32, f32) {
        let (r, g, b) = (
            self.0 as f32 / 255.0,
            self.1 as f32 / 255.0,
            self.2 as f32 / 255.0,
        );
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        let h = if d == 0.0 {
            0.0
        } else if max == r {
            60.0 * ((g - b) / d).rem_euclid(6.0)
        } else if max == g {
            60.0 * ((b - r) / d + 2.0)
        } else {
            60.0 * ((r - g) / d + 4.0)
        };
        let s = if max == 0.0 { 0.0 } else { d / max };
        (h, s, max)
    }

    fn from_hsv(h: f32, s: f32, v: f32) -> Rgb {
        let c = v * s;
        let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
        let m = v - c;
        let (r, g, b) = match (h / 60.0) as u32 % 6 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let to = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
        Rgb(to(r), to(g), to(b))
    }

    /// `QColor::lighter(factor * 100)`: value × factor; past full value the
    /// excess is taken from the saturation.
    pub fn lighter(self, factor: f32) -> Rgb {
        let (h, mut s, mut v) = self.hsv();
        v *= factor;
        if v > 1.0 {
            s = (s - (v - 1.0)).max(0.0);
            v = 1.0;
        }
        Rgb::from_hsv(h, s, v)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Palette {
    pub bg: Rgb,
    pub fg: Rgb,
    pub accent: Rgb,
    pub urgent: Rgb,
    pub colors: [Rgb; 16],
}

const URGENT: Rgb = Rgb(0xE5, 0x53, 0x4B);

impl Default for Palette {
    fn default() -> Self {
        let bg = Rgb(0x11, 0x10, 0x14);
        let fg = Rgb(0xde, 0xda, 0xde);
        let c5 = Rgb(0xb1, 0x8a, 0xa6);
        Palette {
            bg,
            fg,
            accent: c5.lighter(1.6),
            urgent: URGENT,
            colors: [fg; 16],
        }
    }
}

/// Where a palette may come from, in order.
pub fn sources() -> Vec<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        });
    vec![
        victoria_common::paths::current_file("waybar-colors.css"),
        victoria_common::paths::config_root().join("waybar/colors.css"),
        cache.join("wallust/victoria-palette.json"),
    ]
}

/// `name → #rrggbb` pairs from CSS `@define-color` lines or the Wallust
/// JSON (`"name": "#rrggbb"`).
fn pairs(text: &str) -> Vec<(String, Rgb)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_end_matches(',');
        if let Some(rest) = line.strip_prefix("@define-color") {
            let mut parts = rest.split_whitespace();
            if let (Some(name), Some(value)) = (parts.next(), parts.next()) {
                if let Some(rgb) = Rgb::parse(value.trim_end_matches(';')) {
                    out.push((name.to_owned(), rgb));
                }
            }
        } else if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().trim_matches('"');
            let v = v.trim().trim_matches('"');
            if let Some(rgb) = Rgb::parse(v) {
                out.push((k.to_owned(), rgb));
            }
        }
    }
    out
}

impl Palette {
    /// Parse a palette file (CSS or JSON); `accent` is used in fixed mode.
    pub fn parse(text: &str, color_mode: &str, accent: &str) -> Palette {
        let mut p = Palette::default();
        let mut c5 = None;
        let mut c1 = None;
        for (name, rgb) in pairs(text) {
            match name.as_str() {
                "background" => p.bg = rgb,
                "foreground" => p.fg = rgb,
                n => {
                    if let Some(i) = n
                        .strip_prefix("color")
                        .and_then(|i| i.parse::<usize>().ok())
                        .filter(|i| *i < 16)
                    {
                        p.colors[i] = rgb;
                        match i {
                            5 => c5 = Some(rgb),
                            1 => c1 = Some(rgb),
                            _ => {}
                        }
                    }
                }
            }
        }
        p.accent = match (color_mode, Rgb::parse(accent)) {
            ("fixed", Some(a)) => a,
            _ => c5.map(|c| c.lighter(1.6)).unwrap_or(p.accent),
        };
        // color1 is the urgent colour only when it reads as one: saturated
        // and visible on the background (greyscale themes get a red).
        p.urgent = c1
            .filter(|c| c.hsv().1 > 0.3 && c.contrast(p.bg) >= 2.0)
            .unwrap_or(URGENT);
        p
    }

    /// The first readable source, or the default palette.
    pub fn load(color_mode: &str, accent: &str) -> Palette {
        for path in sources() {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if pairs(&text).iter().any(|(n, _)| n == "background") {
                    return Palette::parse(&text, color_mode, accent);
                }
            }
        }
        let mut p = Palette::default();
        if let ("fixed", Some(a)) = (color_mode, Rgb::parse(accent)) {
            p.accent = a;
        }
        p
    }

    /// Readable ink on an accent fill.
    pub fn on_accent(&self) -> Rgb {
        if self.accent.contrast(self.bg) >= self.accent.contrast(self.fg) {
            self.bg
        } else {
            self.fg
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qt_lighter_matches_quickshell() {
        // Greyscale #A5A5A5 × 1.6 clips to white, as Qt.lighter does.
        assert_eq!(Rgb(0xA5, 0xA5, 0xA5).lighter(1.6), Rgb(255, 255, 255));
        // A saturated colour keeps its hue.
        let l = Rgb(0x80, 0x20, 0x40).lighter(1.6);
        assert!(l.0 > 0xC0 && l.0 > l.1 && l.2 > l.1, "{l:?}");
    }

    #[test]
    fn css_and_json_sources() {
        let css = "@define-color background #000000;\n@define-color foreground #E1E1E1;\n@define-color color1 #3A3A3A;\n@define-color color5  #A5A5A5;";
        let p = Palette::parse(css, "wallpaper", "#B9413E");
        assert_eq!((p.bg, p.fg), (Rgb(0, 0, 0), Rgb(0xE1, 0xE1, 0xE1)));
        assert_eq!(p.accent, Rgb(255, 255, 255));
        assert_eq!(p.urgent, URGENT, "grey color1 is not an urgent colour");
        let fixed = Palette::parse(css, "fixed", "#B9413E");
        assert_eq!(fixed.accent, Rgb(0xB9, 0x41, 0x3E));
        let json = "{\n  \"background\": \"#101010\",\n  \"foreground\": \"#fafafa\",\n  \"color5\": \"#336699\"\n}";
        let j = Palette::parse(json, "wallpaper", "");
        assert_eq!(j.bg, Rgb(0x10, 0x10, 0x10));
        assert_eq!(j.colors[5], Rgb(0x33, 0x66, 0x99));
        assert_eq!(j.on_accent(), j.bg);
    }
}

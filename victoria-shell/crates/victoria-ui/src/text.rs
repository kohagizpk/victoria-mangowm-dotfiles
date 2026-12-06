//! Text shaping and glyph rendering with a small memory footprint.
//!
//! The font database starts empty: never `FontSystem::new()` (which maps
//! every system font). JetBrainsMono Nerd Font (regular and bold) is located
//! with `fc-match` once; a fallback face is loaded only when a codepoint is
//! missing from every loaded face, at most `MAX_FALLBACKS` files. Rasterized
//! glyphs live in an LRU cache keyed by face, physical size and subpixel
//! phase (cosmic-text's `CacheKey`) with a 1 MiB budget.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use cosmic_text::{
    fontdb, Attrs, Buffer, CacheKey, Family, FontSystem, LayoutGlyph, Metrics, Shaping, SwashCache,
    SwashContent, Weight,
};
use tiny_skia::{Color, PixmapMut, PremultipliedColorU8};
use victoria_common::layout::{Rect, Region};

pub const GLYPH_BUDGET: usize = 1024 * 1024;
pub const MAX_FALLBACKS: usize = 4;
const SHAPE_CACHE: usize = 256;
const PRIMARY: &str = "JetBrainsMono Nerd Font";

/// Paths tried when `fc-match` is not installed.
const KNOWN_PATHS: &[&str] = &[
    "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
    "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Bold.ttf",
    "/usr/share/fonts/nerd-fonts/JetBrainsMonoNerdFont-Regular.ttf",
    "/usr/share/fonts/nerd-fonts/JetBrainsMonoNerdFont-Bold.ttf",
    "/usr/share/fonts/truetype/jetbrains-mono/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];

fn fc_match(pattern: &str) -> Option<PathBuf> {
    let out = Command::new("fc-match")
        .args(["-f", "%{file}", pattern])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    path.is_file().then_some(path)
}

/// A rasterized glyph.
struct Glyph {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    color: bool,
    data: Vec<u8>,
}

impl Glyph {
    fn bytes(&self) -> usize {
        self.data.len() + 32
    }
}

/// LRU of rasterized glyphs with a byte budget.
pub struct GlyphCache {
    map: HashMap<CacheKey, (Rc<Glyph>, u64)>,
    bytes: usize,
    budget: usize,
    tick: u64,
}

impl GlyphCache {
    pub fn new(budget: usize) -> GlyphCache {
        GlyphCache {
            map: HashMap::new(),
            bytes: 0,
            budget,
            tick: 0,
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn get(&mut self, key: &CacheKey) -> Option<Rc<Glyph>> {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(key).map(|(g, t)| {
            *t = tick;
            g.clone()
        })
    }

    fn insert(&mut self, key: CacheKey, glyph: Glyph) -> Rc<Glyph> {
        self.tick += 1;
        let size = glyph.bytes();
        let rc = Rc::new(glyph);
        self.bytes += size;
        if let Some((old, _)) = self.map.insert(key, (rc.clone(), self.tick)) {
            self.bytes -= old.bytes();
        }
        while self.bytes > self.budget && self.map.len() > 1 {
            let oldest = self
                .map
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| *k);
            match oldest {
                Some(k) => {
                    if let Some((g, _)) = self.map.remove(&k) {
                        self.bytes -= g.bytes();
                    }
                }
                None => break,
            }
        }
        rc
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.bytes = 0;
    }
}

/// Shaped text at one physical size.
pub struct Shaped {
    glyphs: Vec<(LayoutGlyph, f32)>,
    /// Advance width in physical pixels.
    pub width: f32,
    /// Line height in physical pixels.
    pub height: f32,
    /// Baseline from the top of the line.
    pub baseline: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ShapeKey {
    size_bits: u32,
    bold: bool,
}

pub struct TextRenderer {
    fonts: FontSystem,
    swash: SwashCache,
    family: String,
    glyphs: GlyphCache,
    shaped: HashMap<(String, ShapeKey), (Rc<Shaped>, u64)>,
    tick: u64,
    tried: HashSet<char>,
    fallbacks: Vec<PathBuf>,
    coverage: Vec<std::sync::Arc<cosmic_text::Font>>,
}

fn load(db: &mut fontdb::Database, path: &Path) -> bool {
    let before = db.len();
    let _ = db.load_font_file(path);
    db.len() > before
}

impl TextRenderer {
    /// Load the primary family only.
    pub fn new() -> TextRenderer {
        let mut db = fontdb::Database::new();
        let mut loaded = false;
        for style in ["Regular", "Bold"] {
            if let Some(path) = fc_match(&format!("{PRIMARY}:style={style}")) {
                loaded |= load(&mut db, &path);
            }
        }
        if !loaded {
            for path in KNOWN_PATHS {
                if Path::new(path).is_file() && load(&mut db, Path::new(path)) && db.len() >= 2 {
                    break;
                }
            }
        }
        Self::with_database(db)
    }

    /// Use an explicit set of font files (tests, custom installs).
    pub fn with_files(files: &[PathBuf]) -> TextRenderer {
        let mut db = fontdb::Database::new();
        for f in files {
            load(&mut db, f);
        }
        Self::with_database(db)
    }

    fn with_database(db: fontdb::Database) -> TextRenderer {
        let family = db
            .faces()
            .next()
            .and_then(|f| f.families.first().map(|(name, _)| name.clone()))
            .unwrap_or_else(|| PRIMARY.to_owned());
        // cosmic-text loads faces on rayon's global pool (one thread per CPU by
        // default). A single worker is plenty for two faces and keeps the
        // daemon's thread count fixed. Fails harmlessly if already built.
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .thread_name(|_| "victoria-fonts".into())
            .build_global();
        let mut fonts = FontSystem::new_with_locale_and_db("en-US".into(), db);
        let ids: Vec<fontdb::ID> = fonts.db().faces().map(|f| f.id).collect();
        let coverage = ids.iter().filter_map(|id| fonts.get_font(*id)).collect();
        TextRenderer {
            fonts,
            swash: SwashCache::new(),
            family,
            glyphs: GlyphCache::new(GLYPH_BUDGET),
            shaped: HashMap::new(),
            tick: 0,
            tried: HashSet::new(),
            fallbacks: Vec::new(),
            coverage,
        }
    }

    pub fn face_count(&self) -> usize {
        self.fonts.db().len()
    }

    pub fn glyph_cache_bytes(&self) -> usize {
        self.glyphs.bytes()
    }

    pub fn family(&self) -> &str {
        &self.family
    }

    fn covered(&self, c: char) -> bool {
        self.coverage
            .iter()
            .any(|font| font.rustybuzz().glyph_index(c).is_some())
    }

    /// Load a fallback face for codepoints no loaded face has.
    fn ensure_coverage(&mut self, text: &str) {
        let missing: Vec<char> = text
            .chars()
            .filter(|c| {
                !c.is_control()
                    && !c.is_whitespace()
                    && !self.tried.contains(c)
                    && !self.covered(*c)
            })
            .collect();
        for c in missing {
            if !self.tried.insert(c) {
                continue;
            }
            if self.fallbacks.len() >= MAX_FALLBACKS {
                return;
            }
            let Some(path) = fc_match(&format!(":charset={:x}", c as u32)) else {
                continue;
            };
            if self.fallbacks.contains(&path) {
                continue;
            }
            let before: HashSet<fontdb::ID> = self.fonts.db().faces().map(|f| f.id).collect();
            if load(self.fonts.db_mut(), &path) {
                self.fallbacks.push(path);
                let new: Vec<fontdb::ID> = self
                    .fonts
                    .db()
                    .faces()
                    .map(|f| f.id)
                    .filter(|id| !before.contains(id))
                    .collect();
                for id in new {
                    if let Some(font) = self.fonts.get_font(id) {
                        self.coverage.push(font);
                    }
                }
                // Font matches were cached without the new face.
                self.shaped.clear();
            }
        }
    }

    /// Shape `text` at `size_px` physical pixels.
    pub fn shape(&mut self, text: &str, size_px: f32, bold: bool) -> Rc<Shaped> {
        let key = (
            text.to_owned(),
            ShapeKey {
                size_bits: size_px.to_bits(),
                bold,
            },
        );
        self.tick += 1;
        let tick = self.tick;
        if let Some((s, t)) = self.shaped.get_mut(&key) {
            *t = tick;
            return s.clone();
        }
        self.ensure_coverage(text);
        let line_height = (size_px * 1.25).ceil();
        let mut buffer = Buffer::new(&mut self.fonts, Metrics::new(size_px, line_height));
        let family = self.family.clone();
        let attrs = Attrs::new().family(Family::Name(&family)).weight(if bold {
            Weight::BOLD
        } else {
            Weight::NORMAL
        });
        buffer.set_size(&mut self.fonts, None, None);
        let shaping = if text.is_ascii() {
            Shaping::Basic
        } else {
            Shaping::Advanced
        };
        buffer.set_text(&mut self.fonts, text, attrs, shaping);
        buffer.shape_until_scroll(&mut self.fonts, false);
        let mut glyphs = Vec::new();
        let mut width: f32 = 0.0;
        let mut baseline = size_px;
        // Single line: only the first run matters.
        if let Some(run) = buffer.layout_runs().next() {
            width = width.max(run.line_w);
            baseline = run.line_y - run.line_top;
            for g in run.glyphs {
                glyphs.push((g.clone(), run.line_y - run.line_top));
            }
        }
        let shaped = Rc::new(Shaped {
            glyphs,
            width,
            height: line_height,
            baseline,
        });
        if self.shaped.len() >= SHAPE_CACHE {
            if let Some(oldest) = self
                .shaped
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone())
            {
                self.shaped.remove(&oldest);
            }
        }
        self.shaped.insert(key, (shaped.clone(), tick));
        shaped
    }

    /// Width in physical pixels.
    pub fn measure(&mut self, text: &str, size_px: f32, bold: bool) -> f32 {
        self.shape(text, size_px, bold).width
    }

    /// Widest rendering of a numeric template: every ASCII digit replaced by
    /// each digit in turn. Gives clocks and counters a stable width.
    pub fn tabular_width(&mut self, template: &str, size_px: f32, bold: bool) -> f32 {
        let mut best: f32 = 0.0;
        for d in '0'..='9' {
            let s: String = template
                .chars()
                .map(|c| if c.is_ascii_digit() { d } else { c })
                .collect();
            best = best.max(self.measure(&s, size_px, bold));
        }
        best
    }

    fn glyph(&mut self, key: CacheKey) -> Option<Rc<Glyph>> {
        if let Some(g) = self.glyphs.get(&key) {
            return Some(g);
        }
        let image = self.swash.get_image_uncached(&mut self.fonts, key)?;
        let color = matches!(image.content, SwashContent::Color);
        let data = match image.content {
            SwashContent::Mask | SwashContent::Color => image.data,
            // Subpixel masks are reduced to coverage (the bar is grayscale AA).
            SwashContent::SubpixelMask => image
                .data
                .chunks_exact(4)
                .map(|p| ((p[0] as u16 + p[1] as u16 + p[2] as u16) / 3) as u8)
                .collect(),
        };
        Some(self.glyphs.insert(
            key,
            Glyph {
                left: image.placement.left,
                top: image.placement.top,
                width: image.placement.width,
                height: image.placement.height,
                color,
                data,
            },
        ))
    }

    /// Draw shaped text with its line top at (`x`, `y`) physical pixels,
    /// clipped to `region`. Returns the drawn width.
    pub fn draw(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        region: &Region,
        shaped: &Shaped,
        x: f32,
        y: f32,
        color: Color,
    ) -> f32 {
        let c = color.to_color_u8();
        let stride = pixmap.width() as i32;
        let height = pixmap.height() as i32;
        for (glyph, line_y) in &shaped.glyphs {
            let physical = glyph.physical((x, y + line_y), 1.0);
            let Some(image) = self.glyph(physical.cache_key) else {
                continue;
            };
            if image.width == 0 || image.height == 0 {
                continue;
            }
            let gx = physical.x + image.left;
            let gy = physical.y - image.top;
            let grect = Rect::new(gx, gy, image.width as i32, image.height as i32);
            for clip in region.rects() {
                let Some(area) = grect
                    .intersect(clip)
                    .and_then(|r| r.clamp_to(stride, height))
                else {
                    continue;
                };
                blend_glyph(pixmap.pixels_mut(), stride, &image, gx, gy, &area, c);
            }
        }
        shaped.width
    }
}

impl Default for TextRenderer {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn mul(a: u8, b: u8) -> u8 {
    let t = a as u16 * b as u16 + 128;
    ((t + (t >> 8)) >> 8) as u8
}

fn blend_glyph(
    pixels: &mut [PremultipliedColorU8],
    stride: i32,
    image: &Glyph,
    gx: i32,
    gy: i32,
    area: &Rect,
    color: tiny_skia::ColorU8,
) {
    for y in area.y..area.bottom() {
        let iy = (y - gy) as usize;
        for x in area.x..area.right() {
            let ix = (x - gx) as usize;
            let (sr, sg, sb, sa) = if image.color {
                let i = (iy * image.width as usize + ix) * 4;
                let a = image.data[i + 3];
                (
                    mul(image.data[i], a),
                    mul(image.data[i + 1], a),
                    mul(image.data[i + 2], a),
                    a,
                )
            } else {
                let coverage = image.data[iy * image.width as usize + ix];
                let a = mul(coverage, color.alpha());
                (
                    mul(color.red(), a),
                    mul(color.green(), a),
                    mul(color.blue(), a),
                    a,
                )
            };
            if sa == 0 {
                continue;
            }
            let p = &mut pixels[(y * stride + x) as usize];
            let inv = 255 - sa;
            let r = sr.saturating_add(mul(p.red(), inv));
            let g = sg.saturating_add(mul(p.green(), inv));
            let b = sb.saturating_add(mul(p.blue(), inv));
            let a = sa.saturating_add(mul(p.alpha(), inv));
            if let Some(out) = PremultipliedColorU8::from_rgba(r.min(a), g.min(a), b.min(a), a) {
                *p = out;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: u16) -> CacheKey {
        CacheKey::new(
            fontdb::ID::dummy(),
            id,
            12.0,
            (0.0, 0.0),
            cosmic_text::CacheKeyFlags::empty(),
        )
        .0
    }

    fn glyph(bytes: usize) -> Glyph {
        Glyph {
            left: 0,
            top: 0,
            width: 1,
            height: 1,
            color: false,
            data: vec![0; bytes],
        }
    }

    #[test]
    fn glyph_cache_respects_budget_lru() {
        let mut cache = GlyphCache::new(1000);
        cache.insert(key(1), glyph(400));
        cache.insert(key(2), glyph(400));
        assert!(cache.get(&key(1)).is_some()); // 1 is now most recent
        cache.insert(key(3), glyph(400));
        assert!(cache.bytes() <= 1000);
        assert!(cache.get(&key(2)).is_none(), "least recently used evicted");
        assert!(cache.get(&key(1)).is_some());
        assert!(cache.get(&key(3)).is_some());
    }

    #[test]
    fn premultiplied_mul() {
        assert_eq!(mul(255, 255), 255);
        assert_eq!(mul(255, 0), 0);
        assert_eq!(mul(128, 255), 128);
    }

    #[test]
    fn database_starts_small() {
        // Only the primary family (≤ 2 faces) or the known fallbacks: never
        // the whole system font directory.
        let renderer = TextRenderer::new();
        assert!(
            renderer.face_count() <= 4,
            "{} faces loaded",
            renderer.face_count()
        );
    }

    #[test]
    fn shaping_and_tabular_width() {
        let mut r = TextRenderer::new();
        if r.face_count() == 0 {
            return; // no fonts on this machine
        }
        let a = r.measure("12:00:00", 16.0, false);
        assert!(a > 0.0);
        let t = r.tabular_width("12:34:56", 16.0, false);
        assert!(t >= r.measure("12:34:56", 16.0, false));
        // Cached shaping returns the same object.
        let s1 = r.shape("abc", 16.0, false);
        let s2 = r.shape("abc", 16.0, false);
        assert!(Rc::ptr_eq(&s1, &s2));
    }
}

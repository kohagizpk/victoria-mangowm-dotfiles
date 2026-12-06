//! Freedesktop icon lookup for the panels (launcher, mixer, media).
//!
//! Names come from `Icon=` of `.desktop` files, PulseAudio's
//! `application.icon_name` and MPRIS `DesktopEntry`. They are resolved in
//! the user's GTK icon theme, its `Inherits=` chain, then Papirus, Adwaita,
//! breeze, hicolor and `/usr/share/pixmaps`. One worker thread decodes PNG or
//! renders SVG straight to the physical size the panel draws, so only the
//! visible icons are ever loaded and each costs a few KiB.
use crate::{Sender, Update};
use std::{
    collections::HashMap,
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{mpsc, Mutex, OnceLock},
    thread,
};

/// Image key of an icon name in `Model::images`.
pub fn key(name: &str) -> String {
    format!("icon:{name}")
}

/// Logical side of every list icon.
pub const SIDE: f64 = 32.;

fn home() -> PathBuf {
    PathBuf::from(env::var_os("HOME").unwrap_or_default())
}
fn data_dirs() -> Vec<PathBuf> {
    let user = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share"));
    let system = env::var_os("XDG_DATA_DIRS")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    std::iter::once(user)
        .chain(env::split_paths(&system))
        .filter(|p| p.is_absolute())
        .collect()
}
fn bases() -> Vec<PathBuf> {
    std::iter::once(home().join(".icons"))
        .chain(data_dirs().into_iter().map(|d| d.join("icons")))
        .collect()
}
/// `gtk-icon-theme-name` of the GTK 3 (then 4) settings.
pub fn gtk_theme(settings: &str) -> Option<String> {
    settings.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == "gtk-icon-theme-name")
            .then(|| v.trim().trim_matches('"').to_owned())
            .filter(|v| !v.is_empty())
    })
}
fn user_theme() -> Option<String> {
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    ["gtk-3.0", "gtk-4.0"]
        .iter()
        .find_map(|v| gtk_theme(&fs::read_to_string(config.join(v).join("settings.ini")).ok()?))
}

/// One theme: its directories, best first for `target` px, and parents.
#[derive(Debug, Default)]
struct Theme {
    dirs: Vec<String>,
    inherits: Vec<String>,
}
fn parse_theme(index: &str, target: u32) -> Theme {
    let mut dirs: Vec<String> = vec![];
    let mut inherits = vec![];
    let mut meta: HashMap<String, (u32, bool)> = HashMap::new();
    let mut section = String::new();
    for line in index.lines() {
        let line = line.trim();
        if let Some(s) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = s.to_owned();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if section == "Icon Theme" {
            match k {
                "Directories" | "ScaledDirectories" => dirs.extend(
                    v.split(',')
                        .map(str::trim)
                        .filter(|d| !d.is_empty() && !d.contains(".."))
                        .map(str::to_owned),
                ),
                "Inherits" => inherits = v.split(',').map(|s| s.trim().to_owned()).collect(),
                _ => {}
            }
        } else {
            let e = meta.entry(section.clone()).or_insert((0, false));
            match k {
                "Size" => e.0 = v.parse().unwrap_or(0),
                "Type" => e.1 = v == "Scalable",
                _ => {}
            }
        }
    }
    dirs.dedup();
    let score = |d: &String| {
        let (size, scalable) = meta.get(d).copied().unwrap_or((0, false));
        // Colour icons first: symbolic ones are monochrome glyphs.
        let symbolic = if d.contains("symbolic") { 10_000 } else { 0 };
        // `@2x` folders are for HiDPI; the plain one is enough.
        let scaled = if d.contains('@') { 50 } else { 0 };
        let distance = if scalable || d.contains("scalable") {
            12
        } else if size == 0 {
            500
        } else {
            (size as i64 - target as i64).unsigned_abs() as u32 + if size < target { 20 } else { 0 }
        };
        symbolic + scaled + distance
    };
    dirs.sort_by_key(score);
    Theme { dirs, inherits }
}

struct Finder {
    bases: Vec<PathBuf>,
    themes: HashMap<String, Option<Theme>>,
    found: HashMap<String, Option<PathBuf>>,
    order: Vec<String>,
}
impl Finder {
    fn new() -> Self {
        let mut order: Vec<String> = user_theme().into_iter().collect();
        for t in ["Papirus", "Adwaita", "breeze", "hicolor"] {
            if !order.iter().any(|o| o == t) {
                order.push(t.into());
            }
        }
        Self {
            bases: bases(),
            themes: HashMap::new(),
            found: HashMap::new(),
            order,
        }
    }
    fn theme(&mut self, name: &str) -> Option<&Theme> {
        if !self.themes.contains_key(name) {
            let theme = self.bases.iter().find_map(|b| {
                let src = fs::read_to_string(b.join(name).join("index.theme")).ok()?;
                Some(parse_theme(&src, 48))
            });
            self.themes.insert(name.to_owned(), theme);
        }
        self.themes.get(name).and_then(Option::as_ref)
    }
    fn in_theme(&mut self, theme: &str, icon: &str) -> Option<PathBuf> {
        let dirs = self.theme(theme)?.dirs.clone();
        for dir in dirs {
            for base in &self.bases {
                let d = base.join(theme).join(&dir);
                for ext in ["png", "svg"] {
                    let p = d.join(format!("{icon}.{ext}"));
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
        None
    }
    fn lookup(&mut self, icon: &str) -> Option<PathBuf> {
        let mut queue: Vec<String> = self.order.clone();
        let mut seen = std::collections::HashSet::new();
        let mut i = 0;
        while i < queue.len() {
            let theme = queue[i].clone();
            i += 1;
            if !seen.insert(theme.clone()) {
                continue;
            }
            if let Some(p) = self.in_theme(&theme, icon) {
                return Some(p);
            }
            // Parents right after their child, before the next fallback.
            if let Some(t) = self.theme(&theme) {
                let parents = t.inherits.clone();
                for (k, p) in parents.into_iter().enumerate() {
                    queue.insert(i + k, p);
                }
            }
        }
        let pixmaps: Vec<PathBuf> = data_dirs().iter().map(|d| d.join("pixmaps")).collect();
        for dir in pixmaps {
            for ext in ["png", "svg"] {
                let p = dir.join(format!("{icon}.{ext}"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }
    fn find(&mut self, name: &str) -> Option<PathBuf> {
        if let Some(hit) = self.found.get(name) {
            return hit.clone();
        }
        let hit = clean(name).and_then(|n| {
            if Path::new(&n).is_absolute() {
                Path::new(&n).is_file().then(|| PathBuf::from(&n))
            } else {
                // `Icon=foo.png` names a file in the theme without extension.
                let stem = n
                    .strip_suffix(".png")
                    .or_else(|| n.strip_suffix(".svg"))
                    .or_else(|| n.strip_suffix(".xpm"))
                    .unwrap_or(&n);
                self.lookup(stem)
                    .or_else(|| self.lookup(&stem.to_lowercase()))
                    // Reverse-DNS ids without their own icon: org.foo.Bar → bar.
                    .or_else(|| {
                        let last = stem.rsplit('.').next()?;
                        (last != stem).then(|| self.lookup(&last.to_lowercase()))?
                    })
            }
        });
        self.found.insert(name.to_owned(), hit.clone());
        hit
    }
}
/// Icon names are file names: reject anything that could walk directories.
pub fn clean(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 255 || name.contains('\0') {
        return None;
    }
    if Path::new(name).is_absolute() {
        return (!name.split('/').any(|c| c == "..")).then(|| name.to_owned());
    }
    (!name.contains('/')).then(|| name.to_owned())
}

/// Resolve an icon name to a file (cached for the panel's lifetime).
pub fn find(name: &str) -> Option<PathBuf> {
    static FINDER: OnceLock<Mutex<Finder>> = OnceLock::new();
    FINDER
        .get_or_init(|| Mutex::new(Finder::new()))
        .lock()
        .ok()?
        .find(name)
}

const ICON_LIMIT: u64 = 2 << 20;
/// Decode a PNG or render an SVG into a `px`×`px` premultiplied pixmap.
pub fn render(path: &Path, px: u32) -> Option<tiny_skia::Pixmap> {
    let px = px.clamp(8, 256);
    let mut bytes = vec![];
    fs::File::open(path)
        .ok()?
        .take(ICON_LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > ICON_LIMIT {
        return None;
    }
    let svg = path.extension().is_some_and(|e| e == "svg" || e == "svgz");
    if svg {
        let tree = resvg::usvg::Tree::from_data(&bytes, &resvg::usvg::Options::default()).ok()?;
        let size = tree.size();
        let scale = (px as f32 / size.width()).min(px as f32 / size.height());
        let mut pixmap = tiny_skia::Pixmap::new(px, px)?;
        let (dx, dy) = (
            (px as f32 - size.width() * scale) / 2.,
            (px as f32 - size.height() * scale) / 2.,
        );
        resvg::render(
            &tree,
            tiny_skia::Transform::from_row(scale, 0., 0., scale, dx, dy),
            &mut pixmap.as_mut(),
        );
        return Some(pixmap);
    }
    let img = crate::clipboard::image_bytes(&bytes, px).ok()?;
    let rgba = img.to_rgba8();
    let mut p = tiny_skia::Pixmap::new(rgba.width(), rgba.height())?;
    for (pixel, c) in p.pixels_mut().iter_mut().zip(rgba.pixels()) {
        *pixel = tiny_skia::ColorU8::from_rgba(c[0], c[1], c[2], c[3]).premultiply();
    }
    Some(p)
}

/// The single icon worker of a panel.
pub struct Loader(mpsc::Sender<(String, String, u32)>);
impl Loader {
    pub fn new(tx: Sender) -> Self {
        let (jobs, rx) = mpsc::channel::<(String, String, u32)>();
        thread::spawn(move || {
            while let Ok((key, name, px)) = rx.recv() {
                let img = find(&name).and_then(|p| render(&p, px));
                if tx.send(Update::Image(key, img)).is_err() {
                    return;
                }
            }
        });
        Self(jobs)
    }
    pub fn request(&self, key: String, name: String, px: u32) {
        let _ = self.0.send((key, name, px));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_dirs_prefer_colour_icons_near_48px() {
        let index = "[Icon Theme]\nInherits=hicolor\nDirectories=16x16/apps,48x48/apps,scalable/apps,symbolic/apps,256x256/apps\n\
            [16x16/apps]\nSize=16\n[48x48/apps]\nSize=48\n[scalable/apps]\nSize=128\nType=Scalable\n\
            [symbolic/apps]\nSize=16\nType=Scalable\n[256x256/apps]\nSize=256\n";
        let t = parse_theme(index, 48);
        assert_eq!(t.dirs[0], "48x48/apps");
        assert_eq!(t.dirs[1], "scalable/apps");
        assert_eq!(t.dirs.last().unwrap(), "symbolic/apps");
        assert_eq!(t.inherits, vec!["hicolor"]);
    }

    #[test]
    fn names_cannot_escape_icon_dirs() {
        assert_eq!(clean("firefox").as_deref(), Some("firefox"));
        assert!(clean("../../etc/passwd").is_none());
        assert!(clean("a/b").is_none());
        assert!(clean("/usr/../etc/x.png").is_none());
        assert_eq!(
            clean(" /usr/share/pixmaps/x.png ").as_deref(),
            Some("/usr/share/pixmaps/x.png")
        );
        assert_eq!(
            gtk_theme("[Settings]\ngtk-icon-theme-name = Papirus-Dark\n").as_deref(),
            Some("Papirus-Dark")
        );
    }

    #[test]
    fn resolves_and_renders_png_and_svg() {
        let dir = env::temp_dir().join(format!("victoria-icons-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let theme = dir.join("icons/hicolor");
        fs::create_dir_all(theme.join("48x48/apps")).unwrap();
        fs::create_dir_all(theme.join("scalable/apps")).unwrap();
        fs::write(
            theme.join("index.theme"),
            "[Icon Theme]\nDirectories=48x48/apps,scalable/apps\n[48x48/apps]\nSize=48\n[scalable/apps]\nSize=64\nType=Scalable\n",
        )
        .unwrap();
        image::RgbaImage::from_pixel(48, 48, image::Rgba([200, 10, 10, 255]))
            .save(theme.join("48x48/apps/demo.png"))
            .unwrap();
        fs::write(
            theme.join("scalable/apps/vector.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#00f"/></svg>"##,
        )
        .unwrap();
        let mut f = Finder {
            bases: vec![dir.join("icons")],
            themes: HashMap::new(),
            found: HashMap::new(),
            order: vec!["hicolor".into()],
        };
        let png = f.find("demo").unwrap();
        assert!(png.ends_with("48x48/apps/demo.png"));
        assert_eq!(render(&png, 43).unwrap().width(), 43);
        let svg = f.find("org.example.Vector").unwrap();
        assert!(svg.ends_with("vector.svg"));
        let p = render(&svg, 40).unwrap();
        assert_eq!((p.width(), p.height()), (40, 40));
        assert_eq!(p.pixel(20, 20).unwrap().blue(), 255);
        assert!(f.find("missing-icon").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}

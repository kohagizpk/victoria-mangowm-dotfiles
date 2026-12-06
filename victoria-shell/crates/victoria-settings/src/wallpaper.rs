//! Wallpaper picker (`Super+F`, `--wallpaper`): a small SHM surface in place
//! of hyprquickpaper (Qt5Compat + a GPU Quickshell, 150–250 MB).
//!
//! Images in ~/Pictures/Wallpapers are listed at once; thumbnails come from
//! a private cache ($XDG_CACHE_HOME/victoria/wallpaper-thumbs, 0700) or are
//! decoded with limits on a background thread, so the first frame never waits
//! for a decoder. Applying runs `awww img` with an argv (never a shell), then
//! the Wallust palette hook, then asks the daemon to reload colours.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use victoria_common::paths;

pub const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp"];
pub const THUMB_W: u32 = 320;
pub const THUMB_H: u32 = 200;
/// Decoder limits: no single image may allocate more than this.
const MAX_ALLOC: u64 = 512 * 1024 * 1024;
const MAX_SIDE: u32 = 16_384;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    /// File name for display (lossy UTF-8; the path itself stays exact).
    pub name: String,
    pub key: String,
}

pub fn folder() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Pictures/Wallpapers")
}

pub fn thumb_dir() -> PathBuf {
    paths::cache_dir().join("wallpaper-thumbs")
}

fn fnv(bytes: &[u8], mut h: u64) -> u64 {
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Cache key: path bytes, size and mtime (a replaced file gets a new key).
pub fn cache_key(path: &Path, meta: &fs::Metadata) -> String {
    let mut h = fnv(path.as_os_str().as_bytes(), 0xcbf2_9ce4_8422_2325);
    h = fnv(&meta.len().to_le_bytes(), h);
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    h = fnv(&mtime.to_le_bytes(), h);
    format!("{h:016x}")
}

/// Images of `dir` (not recursive), names with spaces and accents included,
/// sorted case-insensitively. Hidden files and other types are skipped.
pub fn list(dir: &Path) -> Vec<Entry> {
    let Ok(read) = fs::read_dir(dir) else {
        return vec![];
    };
    let mut out: Vec<Entry> = read
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let ext = path.extension()?.to_string_lossy().to_lowercase();
            if !EXTENSIONS.contains(&ext.as_str()) {
                return None;
            }
            let meta = fs::metadata(&path).ok().filter(|m| m.is_file())?;
            let key = cache_key(&path, &meta);
            Some(Entry { path, name, key })
        })
        .collect();
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.name.cmp(&b.name))
    });
    out
}

fn limits() -> image::Limits {
    let mut l = image::Limits::default();
    l.max_alloc = Some(MAX_ALLOC);
    l.max_image_width = Some(MAX_SIDE);
    l.max_image_height = Some(MAX_SIDE);
    l
}

fn private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::getuid() } {
        return Err(io::Error::other(
            "thumbnail cache is not a private directory",
        ));
    }
    Ok(())
}

/// Load a cached thumbnail or decode the image, write the cache, and return
/// premultiplied pixels ready to blit.
pub fn thumbnail(entry: &Entry) -> io::Result<tiny_skia::Pixmap> {
    let dir = thumb_dir();
    let cached = dir.join(format!("{}.png", entry.key));
    let img = match open_limited(&cached) {
        Ok(img) => img,
        Err(_) => {
            let img = open_limited(&entry.path)?.thumbnail(THUMB_W, THUMB_H);
            if private_dir(&dir).is_ok() {
                let tmp = dir.join(format!(".{}.{}.tmp", entry.key, std::process::id()));
                let saved = img
                    .to_rgba8()
                    .save_with_format(&tmp, image::ImageFormat::Png)
                    .map_err(io::Error::other)
                    .and_then(|_| fs::rename(&tmp, &cached));
                if saved.is_err() {
                    let _ = fs::remove_file(&tmp);
                }
            }
            img
        }
    };
    to_pixmap(&img).ok_or_else(|| io::Error::other("empty image"))
}

fn open_limited(path: &Path) -> io::Result<image::DynamicImage> {
    let mut r = image::ImageReader::open(path)?.with_guessed_format()?;
    r.limits(limits());
    r.decode().map_err(io::Error::other)
}

pub fn to_pixmap(img: &image::DynamicImage) -> Option<tiny_skia::Pixmap> {
    let rgba = img.to_rgba8();
    let mut p = tiny_skia::Pixmap::new(rgba.width(), rgba.height())?;
    for (px, s) in p.pixels_mut().iter_mut().zip(rgba.pixels()) {
        *px = tiny_skia::ColorU8::from_rgba(s[0], s[1], s[2], s[3]).premultiply();
    }
    Some(p)
}

/// A queue drained by a small pool; visible entries are pushed to the front.
#[derive(Clone, Default)]
pub struct Queue(Arc<Mutex<VecDeque<Entry>>>);

impl Queue {
    pub fn push_front(&self, e: Entry) {
        let mut q = self.0.lock().unwrap_or_else(|p| p.into_inner());
        q.retain(|x| x.key != e.key);
        q.push_front(e);
    }
    pub fn push_back(&self, e: Entry) {
        let mut q = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if !q.iter().any(|x| x.key == e.key) {
            q.push_back(e);
        }
    }
    pub fn pop(&self) -> Option<Entry> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).pop_front()
    }
}

/// Start `workers` decoder threads; each result goes to `done`.
pub fn spawn_workers(
    queue: Queue,
    workers: usize,
    done: impl Fn(String, Option<tiny_skia::Pixmap>) -> bool + Send + Sync + Clone + 'static,
) {
    for _ in 0..workers {
        let q = queue.clone();
        let done = done.clone();
        let _ = std::thread::Builder::new()
            .name("victoria-thumbs".into())
            .spawn(move || {
                while let Some(e) = q.pop() {
                    let key = e.key.clone();
                    if !done(key, thumbnail(&e).ok()) {
                        return;
                    }
                }
            });
    }
}

/// `awww img` argv: the path is one argument, never interpreted.
pub fn awww_argv(path: &Path, output: Option<&str>) -> Vec<std::ffi::OsString> {
    let mut argv: Vec<std::ffi::OsString> = vec!["img".into()];
    if let Some(o) = output {
        argv.push("--outputs".into());
        argv.push(o.into());
    }
    argv.push(path.as_os_str().to_owned());
    for a in [
        "--transition-type",
        "grow",
        "--transition-duration",
        "1",
        "--transition-fps",
        "60",
    ] {
        argv.push(a.into());
    }
    argv
}

fn run(cmd: &mut Command, what: &str) -> Result<(), String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{what}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if msg.is_empty() {
            msg = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        }
        Err(format!(
            "{what} failed: {}",
            msg.chars().take(300).collect::<String>()
        ))
    }
}

/// Apply the wallpaper, generate the palette and tell the daemon.
pub fn apply(path: &Path, output: Option<&str>) -> Result<String, String> {
    if !path.is_file() {
        return Err("That image no longer exists".into());
    }
    run(
        Command::new("awww").args(awww_argv(path, output)),
        "awww img",
    )?;
    // Persists the choice and writes one new generation with the palette.
    let hook = paths::scripts_dir().join("wallust-reload.sh");
    let palette = if hook.is_file() {
        run(Command::new(&hook).arg(path), "Wallust palette").map(|_| true)
    } else {
        Ok(false)
    };
    if let Ok(mut c) = victoria_common::ipc::Client::connect(
        &paths::socket_path(),
        "settings-wallpaper",
        victoria_common::ipc::DEFAULT_DEADLINE,
    ) {
        let _ = c.call("config.reload", serde_json::json!({}));
    }
    let where_ = output.map(|o| format!(" on {o}")).unwrap_or_default();
    match palette {
        Ok(true) => Ok(format!("Wallpaper and colours applied{where_}")),
        Ok(false) => Ok(format!("Wallpaper applied{where_}")),
        Err(e) => Err(format!(
            "Wallpaper applied{where_}, colours not updated: {e}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("victoria-wall-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn lists_images_with_spaces_and_accents() {
        let d = tmp("list");
        image::RgbImage::from_pixel(64, 40, image::Rgb([200, 80, 90]))
            .save(d.join("Pôr do sol na praia.png"))
            .unwrap();
        image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
            .save(d.join("abc.JPG"))
            .unwrap();
        fs::write(d.join(".hidden.png"), b"x").unwrap();
        fs::write(d.join("notes.txt"), b"x").unwrap();
        let l = list(&d);
        let names: Vec<&str> = l.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["abc.JPG", "Pôr do sol na praia.png"]);
        let argv = awww_argv(&l[1].path, Some("DP-1"));
        assert_eq!(argv[1], "--outputs");
        assert_eq!(Path::new(&argv[3]), d.join("Pôr do sol na praia.png"));
        assert_eq!(argv.len(), 10);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn thumbnail_is_cached_privately() {
        let d = tmp("thumb");
        std::env::set_var("XDG_CACHE_HOME", d.join("cache"));
        image::RgbImage::from_pixel(1600, 900, image::Rgb([20, 40, 60]))
            .save(d.join("big image.png"))
            .unwrap();
        let e = list(&d).remove(0);
        let p = thumbnail(&e).unwrap();
        assert!(p.width() <= THUMB_W && p.height() <= THUMB_H && p.width() == THUMB_W);
        let cached = thumb_dir().join(format!("{}.png", e.key));
        assert!(cached.is_file());
        assert_eq!(fs::metadata(thumb_dir()).unwrap().mode() & 0o777, 0o700);
        fs::remove_file(&e.path).unwrap();
        assert!(thumbnail(&e).is_ok(), "served from the cache");
        fs::write(d.join("broken.png"), b"\x89PNG not really").unwrap();
        let broken = list(&d).remove(0);
        assert!(thumbnail(&broken).is_err());
        fs::remove_dir_all(d).unwrap();
    }
}

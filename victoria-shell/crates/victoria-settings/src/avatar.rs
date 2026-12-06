//! Profile picture: `~/.face` (square, also read by display managers and
//! hyprlock) and `~/.cache/victoria/face-round.png` (the circle the Control
//! Center shows without any work at open time).
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use victoria_common::{atomic::write_atomic, paths};

/// Side of the stored pictures.
pub const SIZE: u32 = 256;
const LIMIT: u64 = 32 << 20;

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}
pub fn face_path() -> PathBuf {
    home().join(".face")
}
pub fn round_path() -> PathBuf {
    paths::cache_dir().join("face-round.png")
}

fn decode(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    limits.max_alloc = Some(256 << 20);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|e| format!("not a supported image ({e})"))
}
fn read(path: &Path) -> Result<Vec<u8>, String> {
    let mut bytes = vec![];
    fs::File::open(path)
        .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > LIMIT {
        return Err("the picture is larger than 32 MiB".into());
    }
    Ok(bytes)
}

/// Centre square, resized to `side`.
pub fn square(img: &image::DynamicImage, side: u32) -> image::RgbaImage {
    let (w, h) = (img.width(), img.height());
    let s = w.min(h).max(1);
    img.crop_imm((w - s) / 2, (h - s) / 2, s, s)
        .resize_exact(side, side, image::imageops::FilterType::Lanczos3)
        .to_rgba8()
}

/// Antialiased circular alpha mask.
pub fn round(mut img: image::RgbaImage) -> image::RgbaImage {
    let side = img.width().min(img.height()) as f32;
    let (c, r) = (side / 2., side / 2.);
    for (x, y, px) in img.enumerate_pixels_mut() {
        let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt();
        let cover = (r - d + 0.5).clamp(0., 1.);
        px[3] = (px[3] as f32 * cover).round() as u8;
    }
    img
}

fn png(img: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

/// Store `src` as the profile picture in both places.
pub fn set(src: &Path) -> Result<(), String> {
    set_into(&read(src)?, &face_path(), &round_path())
}
fn set_into(bytes: &[u8], face: &Path, round_to: &Path) -> Result<(), String> {
    let sq = square(&decode(bytes)?, SIZE);
    let flat = png(&sq)?;
    let circle = png(&round(sq))?;
    if let Some(dir) = round_to.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    write_atomic(face, &flat, 0o644).map_err(|e| format!("~/.face: {e}"))?;
    write_atomic(round_to, &circle, 0o644).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn remove() -> Result<(), String> {
    for p in [face_path(), round_path()] {
        match fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("{}: {e}", p.display()))
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn exists() -> bool {
    face_path().is_file()
}

fn to_pixmap(img: &image::RgbaImage) -> Option<tiny_skia::Pixmap> {
    let mut p = tiny_skia::Pixmap::new(img.width(), img.height())?;
    for (d, s) in p.pixels_mut().iter_mut().zip(img.pixels()) {
        *d = tiny_skia::ColorU8::from_rgba(s[0], s[1], s[2], s[3]).premultiply();
    }
    Some(p)
}

/// The round preview at `px`: the cached circle, else made from `~/.face`
/// (and cached for the Control Center).
pub fn preview(px: u32) -> Option<tiny_skia::Pixmap> {
    let circle = match read(&round_path()).and_then(|b| decode(&b)) {
        Ok(img) => square(&img, px),
        Err(_) => {
            let face = decode(&read(&face_path()).ok()?).ok()?;
            let full = round(square(&face, SIZE));
            if let Ok(bytes) = png(&full) {
                let _ = fs::create_dir_all(paths::cache_dir());
                let _ = write_atomic(&round_path(), &bytes, 0o644);
            }
            image::imageops::resize(&full, px, px, image::imageops::FilterType::Lanczos3)
        }
    };
    to_pixmap(&circle)
}

/// A gallery thumbnail (square, `px`).
pub fn thumb(path: &Path, px: u32) -> Option<tiny_skia::Pixmap> {
    let img = decode(&read(path).ok()?).ok()?;
    to_pixmap(&round(square(&img, px)))
}

const EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp"];
/// Up to 12 pictures of `~/Pictures/Avatars`, by name.
pub fn gallery() -> Vec<PathBuf> {
    let Ok(dir) = fs::read_dir(home().join("Pictures/Avatars")) else {
        return vec![];
    };
    let mut list: Vec<PathBuf> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| EXTS.contains(&x.to_lowercase().as_str()))
        })
        .collect();
    list.sort();
    list.truncate(12);
    list
}

/// Ask for a picture with the desktop's file chooser (zenity, else kdialog).
/// `Ok(None)`: cancelled.
pub fn pick() -> Result<Option<PathBuf>, String> {
    let start = {
        let p = home().join("Pictures");
        if p.is_dir() {
            p
        } else {
            home()
        }
    };
    let tries: [(&str, Vec<String>); 2] = [
        (
            "zenity",
            vec![
                "--file-selection".into(),
                "--title=Choose a profile picture".into(),
                format!("--filename={}/", start.display()),
                "--file-filter=Images | *.png *.jpg *.jpeg *.webp *.bmp *.PNG *.JPG *.JPEG".into(),
            ],
        ),
        (
            "kdialog",
            vec![
                "--getopenfilename".into(),
                start.display().to_string(),
                "image/png image/jpeg image/webp image/bmp".into(),
            ],
        ),
    ];
    for (tool, args) in tries {
        let out = match Command::new(tool)
            .args(&args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            Ok(o) => o,
            Err(_) => continue,
        };
        if !out.status.success() {
            return Ok(None);
        }
        let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        return Ok((!path.is_empty()).then(|| PathBuf::from(path)));
    }
    Err("Install zenity (or kdialog) to choose a picture.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn square_crop_round_mask_and_store() {
        let mut img = image::RgbaImage::from_pixel(300, 200, image::Rgba([0, 0, 255, 255]));
        for y in 0..200 {
            for x in 50..250 {
                img.put_pixel(x, y, image::Rgba([255, 0, 0, 255]));
            }
        }
        let sq = square(&image::DynamicImage::ImageRgba8(img.clone()), 64);
        assert_eq!(sq.dimensions(), (64, 64));
        // The centre crop drops the blue side bands.
        assert!(sq.pixels().all(|p| p[0] > 200 && p[2] < 50));
        let r = round(sq);
        assert_eq!(r.get_pixel(0, 0)[3], 0);
        assert_eq!(r.get_pixel(32, 32)[3], 255);
        let dir = std::env::temp_dir().join(format!("victoria-avatar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut bytes = std::io::Cursor::new(vec![]);
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let (face, circle) = (dir.join(".face"), dir.join("cache/face-round.png"));
        set_into(bytes.get_ref(), &face, &circle).unwrap();
        let f = decode(&fs::read(&face).unwrap()).unwrap();
        assert_eq!((f.width(), f.height()), (SIZE, SIZE));
        assert_eq!(
            image::open(&circle).unwrap().to_rgba8().get_pixel(0, 0)[3],
            0
        );
        assert!(set_into(b"not an image", &face, &circle).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}

use crate::{Action, Cell, Model, Rows};
use std::{
    fs,
    io::{self, BufRead, BufReader, Cursor, Read, Write},
    os::fd::AsRawFd,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
};
use victoria_common::{atomic::write_atomic, paths};
const IMAGE_LIMIT: u64 = 24 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Item {
    pub id: u64,
    raw: Vec<u8>,
    pub label: String,
    /// The entry holds binary data: show a neutral label and try a thumbnail.
    pub binary: bool,
}
/// Image formats cliphist does not summarise itself, recognised by signature.
fn image_signature(preview: &[u8]) -> Option<&'static str> {
    match preview {
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("webp"),
        [0x89, b'P', b'N', b'G', ..] => Some("png"),
        [0xff, 0xd8, 0xff, ..] => Some("jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("gif"),
        _ => None,
    }
}
fn parse(line: Vec<u8>) -> Option<Item> {
    let tab = line.iter().position(|&b| b == b'\t')?;
    let number = &line[..tab];
    if number.is_empty() || !number.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let id = std::str::from_utf8(number).ok()?.parse().ok()?;
    let mut preview = &line[tab + 1..];
    while let [rest @ .., b'\r' | b'\n'] = preview {
        preview = rest;
    }
    // cliphist truncates the preview at a byte limit, so a multi-byte
    // character may be cut at the very end: tolerate that, nothing else.
    let text = match std::str::from_utf8(preview) {
        Ok(t) => Some(t),
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&preview[..e.valid_up_to()]).ok(),
        Err(_) => None,
    };
    let control = |t: &str| {
        t.chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    };
    let (label, binary) = match (image_signature(preview), text) {
        (Some(kind), _) => (format!("[[ binary data {kind} ]]"), true),
        (None, Some(t)) if !control(t) => (
            t.replace(|c: char| c.is_control(), " "),
            t.starts_with("[[ binary data"),
        ),
        _ => ("[[ binary data ]]".to_owned(), true),
    };
    Some(Item {
        id,
        raw: line,
        label,
        binary,
    })
}
pub fn list() -> io::Result<Vec<Item>> {
    let mut child = crate::ephemeral(&mut Command::new("cliphist"))
        .arg("list")
        .stdout(Stdio::piped())
        .spawn()?;
    let mut reader = BufReader::new(child.stdout.take().unwrap()).take(8 << 20);
    let mut items = Vec::new();
    loop {
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if let Some(item) = parse(line) {
            items.push(item);
        }
    }
    drop(reader);
    let status = child.wait()?;
    if !status.success() && items.is_empty() {
        return Err(io::Error::other("cliphist list failed"));
    }
    Ok(items)
}
fn feed(cmd: &mut Command, raw: &[u8], stdout: Stdio) -> io::Result<Child> {
    let mut child = crate::ephemeral(cmd)
        .stdin(Stdio::piped())
        .stdout(stdout)
        .spawn()?;
    if let Err(e) = child.stdin.take().unwrap().write_all(raw) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok(child)
}
fn pipe(item: &Item, decoder: &mut Command, copy: &mut Command) -> io::Result<()> {
    let mut decode = feed(decoder, &item.raw, Stdio::piped())?;
    let stream = decode.stdout.take().unwrap();
    // A deleted ID yields EOF. Wait for actual bytes before replacing the selection.
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let result = loop {
        let n = unsafe { libc::poll(&mut fd, 1, -1) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if n < 0 || fd.revents & libc::POLLIN == 0 {
            break Err(io::Error::other("clipboard item is no longer available"));
        }
        break copy.stdin(stream).status().and_then(|s| {
            if s.success() {
                Ok(())
            } else {
                Err(io::Error::other("wl-copy failed"))
            }
        });
    };
    if result.is_err() {
        let _ = decode.kill();
    }
    let status = decode.wait()?;
    result?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("cliphist decode failed"))
    }
}
pub fn copy(item: &Item) -> io::Result<()> {
    pipe(
        item,
        Command::new("cliphist").arg("decode"),
        &mut Command::new("wl-copy"),
    )
}
pub fn delete(item: &Item) -> io::Result<()> {
    let status = feed(
        Command::new("cliphist").arg("delete"),
        &item.raw,
        Stdio::null(),
    )?
    .wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("cliphist delete failed"))
    }
}
pub fn image_bytes(bytes: &[u8], size: u32) -> io::Result<image::DynamicImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(48 << 20);
    reader.limits(limits);
    let img = reader.decode().map_err(io::Error::other)?;
    Ok(img.thumbnail(size, size))
}
pub fn load_image(path: &std::path::Path, size: u32) -> io::Result<image::DynamicImage> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(IMAGE_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > IMAGE_LIMIT {
        return Err(io::Error::other("image exceeds limit"));
    }
    image_bytes(&bytes, size)
}
pub fn thumbnail(item: &Item) -> io::Result<PathBuf> {
    let cache = paths::cache_dir().join("thumbnails");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&cache)?;
    let db = std::env::var_os("CLIPHIST_DB_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            cache
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("cliphist/db")
        });
    let m = fs::metadata(db)?;
    let path = cache.join(format!(
        "{}-{}-{}-{}-{}-{}.png",
        item.id,
        m.dev(),
        m.ino(),
        m.size(),
        m.mtime(),
        m.mtime_nsec()
    ));
    if path.is_file() {
        return Ok(path);
    }
    let mut child = feed(
        Command::new("cliphist").arg("decode"),
        &item.raw,
        Stdio::piped(),
    )?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(IMAGE_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > IMAGE_LIMIT {
        let _ = child.kill();
    }
    if !child.wait()?.success() || bytes.len() as u64 > IMAGE_LIMIT {
        return Err(io::Error::other("preview unavailable"));
    }
    let img = image_bytes(&bytes, 64)?;
    let mut png = Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png)
        .map_err(io::Error::other)?;
    write_atomic(&path, png.get_ref(), 0o600)?;
    Ok(path)
}
pub fn rows(m: &Model, rows: &mut Rows) {
    for item in &m.clips {
        if !item.label.to_lowercase().contains(&m.query.to_lowercase()) {
            continue;
        }
        let mut cell = Cell::button(&item.label, Action::Copy(item.id)).kind(crate::Kind::Item {
            icon: if item.binary {
                "\u{f02e9}"
            } else {
                "\u{f0219}"
            }
            .into(),
            sub: String::new(),
        });
        cell.image = m.thumbs.get(&item.id).cloned();
        rows.push(vec![cell]);
    }
    if rows.is_empty() {
        rows.info("No clipboard entries");
    }
    if !m.clips.is_empty() {
        rows.push(vec![Cell::button(
            m.confirm_label("Clear all"),
            Action::Wipe,
        )
        .kind(crate::Kind::Chip("\u{f0b89}".into()))
        .fixed(110.)]);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    #[test]
    fn labels_separate_text_from_binary_previews() {
        let webp = parse(b"7\tRIFF\x1a\0\0\0WEBPVP8L\x0d\0\0\0/\xff\n".to_vec()).unwrap();
        assert_eq!(
            (webp.label.as_str(), webp.binary),
            ("[[ binary data webp ]]", true)
        );
        let png = parse(b"8\t[[ binary data 919 B png 180x180 ]]\n".to_vec()).unwrap();
        assert!(png.binary);
        let text = parse("9\tVitória\tsegunda linha\n".as_bytes().to_vec()).unwrap();
        assert_eq!(
            (text.label.as_str(), text.binary),
            ("Vitória segunda linha", false)
        );
        // A preview cut inside a multi-byte character is still text.
        let cut = parse(b"11\tol\xc3\xa1 mundo \xc3".to_vec()).unwrap();
        assert_eq!((cut.label.as_str(), cut.binary), ("olá mundo ", false));
        // The original line is kept byte for byte for cliphist decode.
        assert_eq!(cut.raw, b"11\tol\xc3\xa1 mundo \xc3");
    }
    #[test]
    fn exact_id_line_and_payload_through_os_pipe() {
        let dir = std::env::temp_dir().join(format!("victoria-clip-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let raw = b"10\t\xff\0 preview \r\n";
        let item = parse(raw.to_vec()).unwrap();
        assert_eq!(item.id, 10);
        assert!(item.binary && item.label == "[[ binary data ]]");
        assert!(parse(b"1x\tentry".to_vec()).is_none());
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(3, 3)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        for payload in [
            png.into_inner(),
            "olá\nlinha dois\n".as_bytes().to_vec(),
            vec![0, 255, 0, 128],
        ] {
            fs::write(dir.join("data"), &payload).unwrap();
            let mut decoder = Command::new("sh");
            decoder
                .current_dir(&dir)
                .args(["-c", "cat > input && cat data"]);
            let mut copy = Command::new("sh");
            copy.current_dir(&dir).args(["-c", "cat > selection"]);
            pipe(&item, &mut decoder, &mut copy).unwrap();
            assert_eq!(fs::read(dir.join("input")).unwrap(), raw);
            assert_eq!(
                Sha256::digest(fs::read(dir.join("selection")).unwrap()),
                Sha256::digest(payload)
            );
        }
        let old = fs::read(dir.join("selection")).unwrap();
        assert!(pipe(
            &item,
            Command::new("sh").args(["-c", "cat >/dev/null; exit 1"]),
            Command::new("sh")
                .current_dir(&dir)
                .args(["-c", "cat > selection"])
        )
        .is_err());
        assert_eq!(fs::read(dir.join("selection")).unwrap(), old);
        fs::remove_dir_all(dir).unwrap();
    }
}

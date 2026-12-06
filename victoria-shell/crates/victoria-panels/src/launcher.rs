use crate::{Action, Cell, Model, Rows};
use bincode::Options;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs, io,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};
use victoria_common::{
    atomic::{write_atomic, FileLock},
    paths,
};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Entry {
    pub id: String,
    pub name: String,
    /// `Icon=`: a theme name or an absolute path.
    #[serde(default)]
    pub icon: String,
    path: PathBuf,
    search: String,
}
fn fold(s: &str) -> String {
    s.nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .collect()
}
fn roots() -> Vec<PathBuf> {
    let user = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".local/share")
        });
    let system = env::var_os("XDG_DATA_DIRS")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    std::iter::once(user)
        .chain(env::split_paths(&system))
        .filter(|p| p.is_absolute())
        .map(|p| p.join("applications"))
        .collect()
}
fn parse(id: String, path: PathBuf, src: &str, desktops: &[&str], locale: &str) -> Option<Entry> {
    let mut group = false;
    let mut fields = HashMap::new();
    for line in src.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            group = line == "[Desktop Entry]";
            continue;
        }
        if group {
            if let Some((k, v)) = line.split_once('=') {
                fields.insert(k, v.trim());
            }
        }
    }
    let field = |k: &str| fields.get(k).copied().unwrap_or("");
    let matches = |list: &str| {
        list.split(';')
            .any(|s| !s.is_empty() && desktops.contains(&s))
    };
    if field("Type") != "Application"
        || field("Hidden") == "true"
        || field("NoDisplay") == "true"
        || (!field("OnlyShowIn").is_empty() && !matches(field("OnlyShowIn")))
        || matches(field("NotShowIn"))
        || (field("Exec").is_empty() && field("DBusActivatable") != "true")
    {
        return None;
    }
    let lang = locale.split('.').next().unwrap_or(locale);
    let name = fields
        .get(format!("Name[{lang}]").as_str())
        .or_else(|| fields.get(format!("Name[{}]", lang.split('_').next()?).as_str()))
        .copied()
        .unwrap_or(field("Name"))
        .replace("\\s", " ");
    if name.is_empty() {
        return None;
    }
    let search = fold(&format!(
        "{} {} {} {}",
        name,
        field("GenericName"),
        field("Keywords"),
        id
    ));
    Some(Entry {
        id,
        name,
        icon: crate::icons::clean(field("Icon")).unwrap_or_default(),
        path,
        search,
    })
}
fn files(
    root: &Path,
    dir: &Path,
    seen: &mut HashSet<String>,
    entries: &mut Vec<Entry>,
    desktops: &[&str],
    locale: &str,
) {
    let Ok(list) = fs::read_dir(dir) else { return };
    let mut list: Vec<_> = list.flatten().collect();
    list.sort_by_key(|f| f.file_name());
    for file in list {
        let path = file.path();
        if file.file_type().is_ok_and(|t| t.is_dir()) {
            files(root, &path, seen, entries, desktops, locale);
            continue;
        }
        if path.extension().and_then(|x| x.to_str()) != Some("desktop") {
            continue;
        }
        let id = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('/', "-");
        if !seen.insert(id.clone())
            || !fs::metadata(&path).is_ok_and(|s| s.is_file() && s.len() <= 256 * 1024)
        {
            continue;
        }
        if let Ok(src) = fs::read_to_string(&path) {
            if let Some(entry) = parse(id, path, &src, desktops, locale) {
                entries.push(entry)
            }
        }
    }
}
fn context() -> (Vec<PathBuf>, String, String) {
    (
        roots(),
        env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|k| env::var(k).ok().filter(|s| !s.is_empty()))
            .unwrap_or_default(),
    )
}
type Index = ((Vec<PathBuf>, String, String), Vec<Entry>);
fn codec() -> impl Options {
    bincode::DefaultOptions::new().with_limit(4 << 20)
}
pub fn cached() -> Vec<Entry> {
    let path = paths::cache_dir().join("applications-v2.bin");
    if !fs::metadata(&path).is_ok_and(|m| m.len() <= 4 << 20) {
        return vec![];
    }
    fs::read(path)
        .ok()
        .and_then(|b| codec().deserialize::<Index>(&b).ok())
        .filter(|(key, _)| *key == context())
        .map(|(_, v)| v)
        .unwrap_or_default()
}
pub fn index() -> Vec<Entry> {
    let ctx = context();
    let desktops: Vec<_> = ctx.1.split(':').collect();
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for root in &ctx.0 {
        files(root, root, &mut seen, &mut entries, &desktops, &ctx.2);
    }
    if let Ok(bytes) = codec().serialize(&(&ctx, &entries)) {
        let dir = paths::cache_dir();
        if fs::create_dir_all(&dir).is_ok() {
            let _ = write_atomic(&dir.join("applications-v2.bin"), &bytes, 0o600);
        }
    }
    entries
}
pub type History = BTreeMap<String, u32>;
pub fn history() -> History {
    fs::read(paths::state_dir().join("launcher.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
pub fn launch(e: &Entry) -> io::Result<()> {
    // GDesktopAppInfo implements the Exec quoting/field-code grammar, Terminal,
    // Path and D-Bus activation. No application command passes through a shell.
    if !Command::new("gio")
        .arg("launch")
        .arg(&e.path)
        .status()?
        .success()
    {
        return Err(io::Error::other("application could not be launched"));
    }
    let dir = paths::state_dir();
    fs::create_dir_all(&dir)?;
    let _lock = FileLock::exclusive(&dir.join("launcher.lock"))?;
    let mut h = history();
    let count = h.entry(e.id.clone()).or_default();
    *count = count.saturating_add(1);
    write_atomic(&dir.join("launcher.json"), &serde_json::to_vec(&h)?, 0o600)
}
fn score(key: &str, q: &str, frequency: u32) -> Option<i64> {
    let mut s = 0;
    let mut chars = key.chars().enumerate();
    let mut prev = None;
    for c in q.chars() {
        let (pos, _) = chars.find(|(_, k)| *k == c)?;
        s += if prev == Some(pos) { 12 } else { 1 };
        prev = Some(pos + 1);
    }
    if key.starts_with(q) {
        s += 40
    }
    if key.contains(q) {
        s += 25
    }
    Some(s + i64::from(frequency.min(30)))
}
pub fn calculate(q: &str) -> Option<String> {
    let q = q.trim().trim_start_matches('=').trim();
    if q.is_empty()
        || q.len() > 128
        || !q.bytes().any(|c| c.is_ascii_digit())
        || !q
            .bytes()
            .all(|c| c.is_ascii_digit() || b".eE+-*/^()% \t".contains(&c))
    {
        return None;
    }
    let mut depth = 0i8;
    for c in q.bytes() {
        match c {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        if !(0..=12).contains(&depth) {
            return None;
        }
    }
    if depth != 0 {
        return None;
    }
    let n = meval::eval_str(q).ok()?;
    n.is_finite().then(|| n.to_string())
}
pub fn copy_result(value: &str) -> io::Result<()> {
    let mut c = Command::new("wl-copy")
        .args(["--type", "text/plain;charset=utf-8"])
        .stdin(Stdio::piped())
        .spawn()?;
    c.stdin.take().unwrap().write_all(value.as_bytes())?;
    if c.wait()?.success() {
        Ok(())
    } else {
        Err(io::Error::other("wl-copy failed"))
    }
}
pub fn rows(m: &Model, r: &mut Rows) {
    if let Some(n) = calculate(&m.query) {
        r.push(vec![Cell::button(format!("= {n}"), Action::Result(n))
            .kind(crate::Kind::Item {
                icon: "\u{f00ec}".into(),
                sub: "Copy result".into(),
            })]);
    }
    let q = fold(&m.query);
    let mut ranks: Vec<_> = m
        .apps
        .iter()
        .filter_map(|e| {
            Some((
                score(&e.search, &q, *m.history.get(&e.id).unwrap_or(&0))?,
                e,
            ))
        })
        .collect();
    ranks.sort_by(|(a, x), (b, y)| {
        b.cmp(a)
            .then_with(|| x.name.cmp(&y.name))
            .then_with(|| x.id.cmp(&y.id))
    });
    for (_, e) in ranks {
        let mut cell =
            Cell::button(&e.name, Action::Launch(e.id.clone())).kind(crate::Kind::Item {
                icon: "\u{f08c6}".into(),
                sub: String::new(),
            });
        // The real icon replaces the glyph once the worker has it.
        if !e.icon.is_empty() {
            cell.image = Some(crate::icons::key(&e.icon));
        }
        r.push(vec![cell]);
    }
    if r.is_empty() {
        r.info("No matching applications");
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visibility_and_localization() {
        let src="[Desktop Entry]\nType=Application\nName=Files\nName[pt]=Arquivos\nOnlyShowIn=Mango;\nExec=app %U";
        let parse =
            |s: &str| super::parse("files.desktop".into(), "a".into(), s, &["Mango"], "pt_BR");
        assert_eq!(parse(src).unwrap().name, "Arquivos");
        assert_eq!(parse(src).unwrap().icon, "");
        let with_icon = format!("{src}\nIcon=org.mozilla.firefox");
        assert_eq!(parse(&with_icon).unwrap().icon, "org.mozilla.firefox");
        let hostile = format!("{src}\nIcon=../../etc/passwd");
        assert_eq!(parse(&hostile).unwrap().icon, "");
        for flag in [
            "Hidden=true",
            "NoDisplay=true",
            "NotShowIn=Mango;",
            "OnlyShowIn=KDE;",
        ] {
            assert!(parse(&format!("{src}\n{flag}")).is_none());
        }
    }
    #[test]
    fn ranking_and_math_limits() {
        assert!(score(&fold("Música"), "msc", 5) > score("mosaic", "msc", 0));
        assert_eq!(calculate("= (2+3)^2").as_deref(), Some("25"));
        for s in ["1/0", "1e999", "x=1", "(((((((((((((2)))))))))))))", "1;ls"] {
            assert!(calculate(s).is_none());
        }
    }
}

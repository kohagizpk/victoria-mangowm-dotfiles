//! Settings and quick settings: load, watch, validate, apply.
//!
//! `revision` grows on every change the daemon sees, its own or an external
//! one (detected by content), so `config.apply(base_revision, …)` detects a
//! concurrent edit. Writes take the 3A generation lock and go through the
//! journal when both files change. The daemon only writes the keys it owns
//! (bar, clock, notifications, MPRIS); a change to appearance or input keys
//! needs the generation compose of the legacy tools and answers
//! `unsupported`, so the caller falls back to them.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use victoria_common::atomic::{write_atomic, FileLock, Journal};
use victoria_common::config::{
    validate_quick, validate_settings, Diagnostic, LoadError, Origin, Quick, Settings,
};
use victoria_common::ipc::{ErrorBody, ErrorCode, Topic};
use victoria_common::paths;

use crate::App;

/// Settings keys the daemon may change on its own.
pub const DAEMON_KEYS: &[&str] = &[
    "schema_version",
    "show_stats",
    "show_media",
    "show_visualizer",
    "show_tray",
    "clock_seconds",
    "clock_24h",
    "notification_position",
    "notification_timeout",
    "notification_width",
    "notification_images",
    "date_format",
    "enable_mpris",
    "bar_layout",
];

fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[derive(Debug, Default)]
pub struct ConfigState {
    pub revision: u64,
    settings_hash: u64,
    quick_hash: u64,
    pub settings_origin: Option<Origin>,
    pub quick_origin: Option<Origin>,
    pub last_error: Option<Value>,
}

pub struct Files {
    pub settings: PathBuf,
    pub quick: PathBuf,
    pub lock: PathBuf,
    pub journal: PathBuf,
    pub revision: PathBuf,
    pub backup_v1: PathBuf,
}

impl Files {
    pub fn locate() -> Files {
        let state = paths::state_dir();
        Files {
            settings: paths::settings_path(),
            quick: paths::quick_path(),
            lock: paths::local_dir().join(".generation.lock"),
            journal: state.join("config.journal"),
            revision: state.join("config.revision"),
            backup_v1: state.join("settings-v1.json"),
        }
    }
}

fn diagnostics_error(prefix: &str, list: &[Diagnostic]) -> ErrorBody {
    let items: Vec<Value> = list
        .iter()
        .map(|d| json!({"pointer": format!("{prefix}{}", d.pointer), "message": d.message}))
        .collect();
    ErrorBody::invalid("the configuration is not valid").with("diagnostics", Value::Array(items))
}

fn load_error(prefix: &str, e: LoadError) -> ErrorBody {
    match e {
        LoadError::Invalid(list) => diagnostics_error(prefix, &list),
        other => ErrorBody::invalid(format!("{prefix}: {other}")),
    }
}

fn read_opt(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Startup: finish an interrupted journal, then read both files. A broken
/// file falls back to the defaults (and is reported); it is never rewritten.
pub fn load(app: &mut App) {
    let files = Files::locate();
    if let Ok(Some(rev)) = Journal::recover(&files.journal) {
        app.config.revision = app.config.revision.max(rev);
    }
    let stored = fs::read_to_string(&files.revision)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    app.config.revision = app.config.revision.max(stored).max(1);
    let _ = reread(app, &files);
}

/// Read the files; returns whether anything changed.
fn reread(app: &mut App, files: &Files) -> Result<bool, ErrorBody> {
    let s_bytes = read_opt(&files.settings)
        .map_err(|e| ErrorBody::new(ErrorCode::Unavailable, e.to_string()))?;
    let q_bytes = read_opt(&files.quick)
        .map_err(|e| ErrorBody::new(ErrorCode::Unavailable, e.to_string()))?;
    let sh = s_bytes.as_deref().map(fnv).unwrap_or(0);
    let qh = q_bytes.as_deref().map(fnv).unwrap_or(0);
    if sh == app.config.settings_hash
        && qh == app.config.quick_hash
        && app.config.settings_origin.is_some()
    {
        return Ok(false);
    }
    let mut errors = Vec::new();
    let settings = match s_bytes.as_deref().map(Settings::from_slice) {
        None => Some((
            Settings::from_value(&json!({}))
                .map(|l| l.value)
                .unwrap_or_else(|_| app.settings.clone()),
            Origin::Legacy,
        )),
        Some(Ok(l)) => Some((l.value, l.origin)),
        Some(Err(e)) => {
            errors.push(load_error("/settings", e));
            None
        }
    };
    let quick = match q_bytes.as_deref().map(Quick::from_slice) {
        None => Quick::from_value(&json!({}))
            .ok()
            .map(|l| (l.value, Origin::Legacy)),
        Some(Ok(l)) => Some((l.value, l.origin)),
        Some(Err(e)) => {
            errors.push(load_error("/quick", e));
            None
        }
    };
    // Keep the previous version of a file that does not parse.
    if let Some((s, origin)) = settings {
        app.settings = s;
        app.config.settings_origin = Some(origin);
        app.config.settings_hash = sh;
    }
    if let Some((q, origin)) = quick {
        app.quick = q;
        app.config.quick_origin = Some(origin);
        app.config.quick_hash = qh;
    }
    app.config.last_error = errors
        .first()
        .map(|e| serde_json::to_value(e).unwrap_or(Value::Null));
    app.config.revision += 1;
    match errors.into_iter().next() {
        Some(e) => Err(e),
        None => Ok(true),
    }
}

/// Things that follow a settings change.
fn applied(app: &mut App) {
    app.settings_changed();
    let snap = snapshot(app);
    app.publish(Topic::Config, snap.clone());
    app.publish(Topic::Quick, app.quick.to_value());
}

pub fn snapshot(app: &App) -> Value {
    json!({
        "revision": app.config.revision,
        "settings": app.settings.to_value(),
        "quick": app.quick.to_value(),
        "read_only": matches!(app.config.settings_origin, Some(Origin::Future(_))),
        "error": app.config.last_error,
    })
}

/// External change seen by the watcher.
pub fn on_disk_change(app: &mut App) {
    let files = Files::locate();
    if let Ok(true) | Err(_) = reread(app, &files) {
        applied(app);
    }
}

pub fn reload(app: &mut App) -> Result<Value, ErrorBody> {
    let files = Files::locate();
    // Forget the hashes so the files are reparsed even when unchanged.
    app.config.settings_hash = 0;
    app.config.quick_hash = 0;
    app.config.settings_origin = None;
    let result = reread(app, &files);
    applied(app);
    result.map(|_| json!({"revision": app.config.revision}))
}

fn candidate(
    app: &App,
    settings: Option<&Value>,
    quick: Option<&Value>,
) -> Result<(Option<Settings>, Option<Quick>), ErrorBody> {
    let mut diags = Vec::new();
    let mut s_out = None;
    let mut q_out = None;
    if let Some(v) = settings {
        let list = validate_settings(v);
        if list.is_empty() {
            match Settings::from_value(v) {
                Ok(l) => s_out = Some(l.value),
                Err(list) => diags.extend(
                    list.into_iter()
                        .map(|d| Diagnostic::new(format!("/settings{}", d.pointer), d.message)),
                ),
            }
        } else {
            diags.extend(
                list.into_iter()
                    .map(|d| Diagnostic::new(format!("/settings{}", d.pointer), d.message)),
            );
        }
    }
    if let Some(v) = quick {
        let list = validate_quick(v, true);
        if list.is_empty() {
            match Quick::from_value(v) {
                Ok(l) => q_out = Some(l.value),
                Err(list) => diags.extend(
                    list.into_iter()
                        .map(|d| Diagnostic::new(format!("/quick{}", d.pointer), d.message)),
                ),
            }
        } else {
            diags.extend(
                list.into_iter()
                    .map(|d| Diagnostic::new(format!("/quick{}", d.pointer), d.message)),
            );
        }
    }
    if !diags.is_empty() {
        return Err(diagnostics_error("", &diags));
    }
    let _ = app;
    Ok((s_out, q_out))
}

/// Keys whose value differs and that the daemon does not own.
pub fn foreign_changes(old: &Settings, new: &Settings) -> Vec<String> {
    let (Value::Object(a), Value::Object(b)) = (old.to_value(), new.to_value()) else {
        return Vec::new();
    };
    let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    keys.into_iter()
        .filter(|k| !DAEMON_KEYS.contains(&k.as_str()) && a.get(*k) != b.get(*k))
        .cloned()
        .collect()
}

pub fn validate(
    app: &mut App,
    settings: Option<Value>,
    quick: Option<Value>,
) -> Result<Value, ErrorBody> {
    let (s, _) = candidate(app, settings.as_ref(), quick.as_ref())?;
    let foreign = s
        .as_ref()
        .map(|s| foreign_changes(&app.settings, s))
        .unwrap_or_default();
    Ok(json!({"valid": true, "revision": app.config.revision, "needs_legacy": foreign}))
}

fn conflict(app: &App) -> ErrorBody {
    ErrorBody::new(ErrorCode::Conflict, "the configuration changed")
        .with("revision", json!(app.config.revision))
}

/// Whether `local/current` points at `generations/<name>`: the caller
/// committed (and Mango validated) the files of the keys the daemon does not
/// write itself.
pub fn generation_is_current(name: &str) -> bool {
    victoria_common::ipc::valid_generation(name)
        && fs::read_link(paths::local_dir().join("current"))
            .is_ok_and(|t| t == Path::new("generations").join(name))
}

pub fn apply(
    app: &mut App,
    base_revision: u64,
    settings: Option<Value>,
    quick: Option<Value>,
    generation: Option<&str>,
) -> Result<Value, ErrorBody> {
    let files = Files::locate();
    let lock = FileLock::try_exclusive(&files.lock)
        .map_err(|e| ErrorBody::new(ErrorCode::Unavailable, e.to_string()))?
        .ok_or_else(|| {
            ErrorBody::new(
                ErrorCode::Busy,
                "another configuration change is in progress",
            )
        })?;
    // An external edit since the caller's snapshot is a conflict.
    let _ = reread(app, &files);
    if base_revision != app.config.revision {
        drop(lock);
        applied(app);
        return Err(conflict(app));
    }
    let (s, q) = candidate(app, settings.as_ref(), quick.as_ref())?;
    if s.is_none() && q.is_none() {
        return Ok(json!({"revision": app.config.revision, "changed": false}));
    }
    if let Some(new) = &s {
        if matches!(app.config.settings_origin, Some(Origin::Future(_))) {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                "settings.json was written by a newer Victoria (read-only)",
            ));
        }
        let foreign = foreign_changes(&app.settings, new);
        if !foreign.is_empty() && !generation.is_some_and(generation_is_current) {
            return Err(ErrorBody::new(
                ErrorCode::Unsupported,
                "these settings are applied by the legacy tools",
            )
            .with("keys", json!(foreign)));
        }
        if fs::symlink_metadata(&files.settings)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(ErrorBody::new(
                ErrorCode::Unsupported,
                "settings.json is a managed generation link",
            ));
        }
    }
    if q.is_some() && matches!(app.config.quick_origin, Some(Origin::Future(_))) {
        return Err(ErrorBody::new(
            ErrorCode::Denied,
            "quick.json was written by a newer Victoria (read-only)",
        ));
    }
    write(app, &files, s.as_ref(), q.as_ref())?;
    drop(lock);
    applied(app);
    Ok(json!({"revision": app.config.revision, "changed": true}))
}

fn io_err(e: io::Error) -> ErrorBody {
    ErrorBody::new(ErrorCode::Unavailable, e.to_string())
}

/// Persist under the lock; both files together go through the journal.
fn write(
    app: &mut App,
    files: &Files,
    s: Option<&Settings>,
    q: Option<&Quick>,
) -> Result<(), ErrorBody> {
    let old = app.config.revision;
    let new = old + 1;
    if s.is_some()
        && app.config.settings_origin == Some(Origin::Legacy)
        && !files.backup_v1.exists()
    {
        if let Ok(bytes) = fs::read(&files.settings) {
            write_atomic(&files.backup_v1, &bytes, 0o600).map_err(io_err)?;
        }
    }
    match (s, q) {
        (Some(s), Some(q)) => {
            let mut j = Journal::new(&files.journal, old, new);
            j.stage(&files.settings, &s.to_bytes(), 0o644)
                .map_err(io_err)?;
            j.stage(&files.quick, &q.to_bytes(), 0o644)
                .map_err(io_err)?;
            j.commit().map_err(io_err)?;
        }
        (Some(s), None) => write_atomic(&files.settings, &s.to_bytes(), 0o644).map_err(io_err)?,
        (None, Some(q)) => write_atomic(&files.quick, &q.to_bytes(), 0o644).map_err(io_err)?,
        (None, None) => return Ok(()),
    }
    if let Some(s) = s {
        app.config.settings_hash = fnv(&s.to_bytes());
        app.config.settings_origin = Some(Origin::Current);
        app.settings = s.clone();
    }
    if let Some(q) = q {
        app.config.quick_hash = fnv(&q.to_bytes());
        app.config.quick_origin = Some(Origin::Current);
        app.quick = q.clone();
    }
    app.config.revision = new;
    app.config.last_error = None;
    let _ = fs::create_dir_all(files.revision.parent().unwrap_or(Path::new(".")));
    let _ = write_atomic(&files.revision, format!("{new}\n").as_bytes(), 0o600);
    Ok(())
}

/// `quick.set(key, value)`.
pub fn quick_set(app: &mut App, key: &str, value: Value) -> Result<Value, ErrorBody> {
    // A toggle applies on top of the latest file, never as a conflict.
    let _ = reread(app, &Files::locate());
    let mut q = app.quick.clone();
    q.set(key, &value)
        .map_err(|list| diagnostics_error("", &list))?;
    let rev = app.config.revision;
    apply(app, rev, None, Some(q.to_value()), None).map(|mut v| {
        v["key"] = json!(key);
        v
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: &str = include_str!("../../../fixtures/settings-v1.json");

    #[test]
    fn daemon_owned_keys_only() {
        let base = Settings::from_slice(V1.as_bytes()).unwrap().value;
        let mut bar = base.clone();
        bar.clock_seconds = !bar.clock_seconds;
        bar.enable_mpris = !bar.enable_mpris;
        assert!(foreign_changes(&base, &bar).is_empty());
        let mut look = base.clone();
        look.gaps += 2;
        look.accent = "#123456".into();
        assert_eq!(
            foreign_changes(&base, &look),
            vec!["accent".to_string(), "gaps".to_string()]
        );
    }

    #[test]
    fn fnv_differs() {
        assert_ne!(fnv(b"a"), fnv(b"b"));
        assert_eq!(fnv(b""), 0xcbf2_9ce4_8422_2325);
    }
}

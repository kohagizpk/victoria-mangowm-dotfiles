//! Transactional file writes.
//!
//! * `write_atomic`: temporary file in the same directory, fsync, rename,
//!   fsync of the parent.
//! * `FileLock`: `flock(2)` held for the lifetime of the value.
//! * `Journal`: several files (possibly on different filesystems) replaced as
//!   one change. Each staged file sits beside its target; once the journal is
//!   durable the change is rolled forward, also by the next opener after a
//!   crash.
//! * Mango validation: `mango -c <candidate> -p` exits 0 even when a sourced
//!   file has an invalid key and only prints `[ERROR]` lines, so the output is
//!   parsed and only *new* errors (absent from the live configuration) reject
//!   the candidate — exactly as package 3A does.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use rustix::fs::{flock, FlockOperation};
use serde::{Deserialize, Serialize};

fn tmp_name(target: &Path, tag: &str) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(format!(".{tag}.{}", std::process::id()));
    target.with_file_name(name)
}

/// fsync a directory so a rename inside it is durable.
pub fn fsync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Write a staged copy beside `target` (same filesystem), fsynced.
fn stage(target: &Path, bytes: &[u8], mode: u32, tag: &str) -> io::Result<PathBuf> {
    let tmp = tmp_name(target, tag);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .custom_flags(libc_o_nofollow())
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.sync_all()?;
    Ok(tmp)
}

const fn libc_o_nofollow() -> i32 {
    rustix::fs::OFlags::NOFOLLOW.bits() as i32
}

/// Replace `target` atomically with `bytes`.
pub fn write_atomic(target: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let dir = parent(target);
    fs::create_dir_all(dir)?;
    let tmp = stage(target, bytes, mode, "tmp")?;
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fsync_dir(dir)
}

/// Point the symlink `dir/name` at `target` atomically.
pub fn swap_symlink(dir: &Path, name: &str, target: &Path) -> io::Result<()> {
    let link = dir.join(name);
    let tmp = tmp_name(&link, "link");
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp)?;
    if let Err(e) = fs::rename(&tmp, &link) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fsync_dir(dir)
}

/// An exclusive advisory lock, released on drop.
#[derive(Debug)]
pub struct FileLock {
    file: File,
}

impl FileLock {
    fn open(path: &Path) -> io::Result<File> {
        fs::create_dir_all(parent(path))?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
    }

    /// Block until the lock is ours.
    pub fn exclusive(path: &Path) -> io::Result<FileLock> {
        let file = Self::open(path)?;
        flock(&file, FlockOperation::LockExclusive)?;
        Ok(FileLock { file })
    }

    /// `None` when another process holds it.
    pub fn try_exclusive(path: &Path) -> io::Result<Option<FileLock>> {
        let file = Self::open(path)?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(FileLock { file })),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn file(&self) -> &File {
        &self.file
    }
}

// ---------------------------------------------------------------------------
// Multi-file journal
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct JournalEntry {
    target: PathBuf,
    staged: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct JournalDoc {
    revision_old: u64,
    revision_new: u64,
    entries: Vec<JournalEntry>,
}

/// One change to several files. Usage: `Journal::new(path)`, `stage()` each
/// file, then `commit()`. Call `recover()` (under the same lock) before
/// reading the files after a possible crash.
pub struct Journal {
    path: PathBuf,
    revision_old: u64,
    revision_new: u64,
    entries: Vec<JournalEntry>,
}

impl Journal {
    pub fn new(path: &Path, revision_old: u64, revision_new: u64) -> Journal {
        Journal {
            path: path.to_owned(),
            revision_old,
            revision_new,
            entries: Vec::new(),
        }
    }

    pub fn stage(&mut self, target: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
        fs::create_dir_all(parent(target))?;
        let staged = stage(target, bytes, mode, "journal")?;
        self.entries.push(JournalEntry {
            target: target.to_owned(),
            staged,
        });
        Ok(())
    }

    /// Make the journal durable, then roll every staged file into place.
    pub fn commit(self) -> io::Result<()> {
        let doc = JournalDoc {
            revision_old: self.revision_old,
            revision_new: self.revision_new,
            entries: self.entries,
        };
        let bytes = serde_json::to_vec(&doc).map_err(io::Error::other)?;
        write_atomic(&self.path, &bytes, 0o600)?;
        roll_forward(&self.path, &doc)
    }

    /// Discard the staged files (nothing was committed).
    pub fn abort(self) {
        for e in self.entries {
            let _ = fs::remove_file(e.staged);
        }
    }

    /// Finish an interrupted commit. Returns the new revision when one was
    /// completed.
    pub fn recover(path: &Path) -> io::Result<Option<u64>> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let doc: JournalDoc = match serde_json::from_slice(&bytes) {
            Ok(d) => d,
            Err(_) => {
                // A torn journal was never durable: the change did not start.
                fs::remove_file(path)?;
                return Ok(None);
            }
        };
        roll_forward(path, &doc)?;
        Ok(Some(doc.revision_new))
    }
}

fn roll_forward(path: &Path, doc: &JournalDoc) -> io::Result<()> {
    for e in &doc.entries {
        if e.staged.exists() {
            fs::rename(&e.staged, &e.target)?;
        }
        fsync_dir(parent(&e.target))?;
    }
    fs::remove_file(path)?;
    fsync_dir(parent(path))
}

// ---------------------------------------------------------------------------
// Mango validation
// ---------------------------------------------------------------------------

/// One Mango error: the message and the offending line, without file paths,
/// so the same mistake compares equal in a candidate and in the live config.
pub type MangoError = (String, String);

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parse `mango -p` output into error keys.
pub fn parse_mango_errors(output: &str) -> Vec<MangoError> {
    let clean = strip_ansi(output);
    let mut keys = Vec::new();
    let mut message: Option<String> = None;
    for line in clean.lines() {
        let stripped = line.trim();
        if stripped.starts_with("[ERROR]") {
            if let Some(m) = message.take() {
                keys.push((m, String::new()));
            }
            message = Some(stripped.to_owned());
        } else if let Some(m) = &message {
            if let Some(rest) = stripped.strip_prefix("╰─") {
                if !stripped.contains("[Index]") {
                    keys.push((m.clone(), rest.trim().to_owned()));
                    message = None;
                }
            }
        }
    }
    if let Some(m) = message {
        keys.push((m, String::new()));
    }
    keys
}

#[derive(Debug, Clone)]
pub struct MangoCheck {
    pub code: i32,
    pub errors: Vec<MangoError>,
    pub output: String,
}

/// Run `mango -c <config> -p` and collect its errors.
pub fn mango_errors(config: &Path) -> io::Result<MangoCheck> {
    let out = Command::new("mango")
        .arg("-c")
        .arg(config)
        .arg("-p")
        .output()?;
    let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stdout));
    let output = strip_ansi(&text);
    Ok(MangoCheck {
        code: out.status.code().unwrap_or(1),
        errors: parse_mango_errors(&output),
        output,
    })
}

/// Decide from two checks whether the candidate introduces a new error.
pub fn new_errors(
    candidate: &MangoCheck,
    baseline: Option<&MangoCheck>,
    known: &[MangoError],
) -> Result<(), String> {
    let mut accepted: HashSet<&MangoError> = known.iter().collect();
    let mut known_code = 0;
    if let Some(base) = baseline {
        known_code = base.code;
        accepted.extend(base.errors.iter());
    }
    let fresh: Vec<&MangoError> = candidate
        .errors
        .iter()
        .filter(|e| !accepted.contains(e))
        .collect();
    if !fresh.is_empty() || (candidate.code != 0 && candidate.errors.is_empty() && known_code == 0)
    {
        let first = fresh.first().map(|e| e.0.as_str()).unwrap_or("");
        let start = if first.is_empty() {
            0
        } else {
            candidate.output.find(first).unwrap_or(0)
        };
        let message: String = candidate.output[start..]
            .trim()
            .chars()
            .take(2000)
            .collect();
        return Err(if message.is_empty() {
            "Mango rejected the new configuration.".into()
        } else {
            message
        });
    }
    Ok(())
}

/// Validate a candidate configuration against the live one. Without the
/// `mango` binary there is nothing to check.
pub fn check_with_mango(
    candidate: &Path,
    baseline: Option<&Path>,
    known: &[MangoError],
) -> Result<(), String> {
    let cand = match mango_errors(candidate) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("could not run mango: {e}")),
    };
    let base = match baseline {
        Some(b) if b.is_file() => mango_errors(b).ok(),
        _ => None,
    };
    new_errors(&cand, base.as_ref(), known)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("victoria-atomic-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_replaces_and_sets_mode() {
        let dir = tempdir("write");
        let target = dir.join("a.json");
        write_atomic(&target, b"one", 0o600).unwrap();
        write_atomic(&target, b"two", 0o600).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"two");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "no temporary file left behind");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn journal_commit_and_recovery() {
        let dir = tempdir("journal");
        let a = dir.join("settings.json");
        let b = dir.join("other/quick.json");
        fs::write(&a, b"old-a").unwrap();
        let jpath = dir.join("config.journal");

        let mut j = Journal::new(&jpath, 1, 2);
        j.stage(&a, b"new-a", 0o644).unwrap();
        j.stage(&b, b"new-b", 0o600).unwrap();
        j.commit().unwrap();
        assert_eq!(fs::read(&a).unwrap(), b"new-a");
        assert_eq!(fs::read(&b).unwrap(), b"new-b");
        assert!(!jpath.exists());

        // Crash after the journal became durable but before the renames.
        let mut j = Journal::new(&jpath, 2, 3);
        j.stage(&a, b"newer-a", 0o644).unwrap();
        j.stage(&b, b"newer-b", 0o600).unwrap();
        let doc = JournalDoc {
            revision_old: 2,
            revision_new: 3,
            entries: j.entries.clone(),
        };
        write_atomic(&jpath, &serde_json::to_vec(&doc).unwrap(), 0o600).unwrap();
        // first rename happened, then the crash
        fs::rename(&doc.entries[0].staged, &a).unwrap();
        assert_eq!(Journal::recover(&jpath).unwrap(), Some(3));
        assert_eq!(fs::read(&a).unwrap(), b"newer-a");
        assert_eq!(fs::read(&b).unwrap(), b"newer-b");
        assert_eq!(Journal::recover(&jpath).unwrap(), None);

        // Aborted journal leaves the targets untouched.
        let mut j = Journal::new(&jpath, 3, 4);
        j.stage(&a, b"never", 0o644).unwrap();
        j.abort();
        assert_eq!(fs::read(&a).unwrap(), b"newer-a");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lock_is_exclusive() {
        let dir = tempdir("lock");
        let path = dir.join("x.lock");
        let held = FileLock::exclusive(&path).unwrap();
        assert!(FileLock::try_exclusive(&path).unwrap().is_none());
        drop(held);
        assert!(FileLock::try_exclusive(&path).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn symlink_swap() {
        let dir = tempdir("link");
        fs::create_dir_all(dir.join("generations/r1")).unwrap();
        fs::create_dir_all(dir.join("generations/r2")).unwrap();
        swap_symlink(&dir, "current", Path::new("generations/r1")).unwrap();
        swap_symlink(&dir, "current", Path::new("generations/r2")).unwrap();
        assert_eq!(
            fs::read_link(dir.join("current")).unwrap(),
            Path::new("generations/r2")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    const OUTPUT: &str = "\x1b[31m[ERROR]\x1b[0m: unknown key 'blurr'\n  ╭─ /home/j/.config/mango/local/current/appearance.conf:3\n  │ [Index] 3\n  ╰─ blurr=1\n[ERROR]: file not found\n";

    #[test]
    fn mango_output_parsing() {
        let errors = parse_mango_errors(OUTPUT);
        assert_eq!(
            errors,
            vec![
                (
                    "[ERROR]: unknown key 'blurr'".to_string(),
                    "blurr=1".to_string()
                ),
                ("[ERROR]: file not found".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn exit_zero_with_error_lines_is_rejected_only_when_new() {
        let candidate = MangoCheck {
            code: 0,
            errors: parse_mango_errors(OUTPUT),
            output: strip_ansi(OUTPUT),
        };
        // No baseline: both errors are new, despite exit code 0.
        let err = new_errors(&candidate, None, &[]).unwrap_err();
        assert!(err.starts_with("[ERROR]: unknown key 'blurr'"));
        // The live configuration already has the same errors: accepted.
        let baseline = candidate.clone();
        assert!(new_errors(&candidate, Some(&baseline), &[]).is_ok());
        // Known errors recorded before an in-place change: accepted.
        assert!(new_errors(&candidate, None, &candidate.errors).is_ok());
        // Top-level failure without parsable lines.
        let fatal = MangoCheck {
            code: 1,
            errors: vec![],
            output: "cannot open config".into(),
        };
        assert_eq!(
            new_errors(&fatal, None, &[]).unwrap_err(),
            "cannot open config"
        );
    }
}

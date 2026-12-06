//! Session paths, kept identical to `scripts/victoria_paths.py` (package 3A).

use std::env;
use std::path::PathBuf;

fn home() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match env::var_os(var) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => home().join(fallback),
    }
}

/// `~/.config/mango` (overridable with `VICTORIA_CONFIG_ROOT` for tests).
pub fn config_root() -> PathBuf {
    if let Some(root) = env::var_os("VICTORIA_CONFIG_ROOT") {
        return PathBuf::from(root);
    }
    xdg("XDG_CONFIG_HOME", ".config").join("mango")
}

pub fn local_dir() -> PathBuf {
    config_root().join("local")
}

pub fn settings_path() -> PathBuf {
    local_dir().join("settings.json")
}

pub fn current_file(name: &str) -> PathBuf {
    local_dir().join("current").join(name)
}

pub fn scripts_dir() -> PathBuf {
    config_root().join("scripts")
}

/// `$XDG_STATE_HOME/victoria`.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = env::var_os("VICTORIA_STATE_DIR") {
        return PathBuf::from(dir);
    }
    xdg("XDG_STATE_HOME", ".local/state").join("victoria")
}

pub fn quick_path() -> PathBuf {
    state_dir().join("quick.json")
}

pub fn cache_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("victoria")
}

/// The Wayland display name reduced to a safe path component.
pub fn display_component(display: &str) -> String {
    let cleaned: String = display
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "no-display".to_owned()
    } else {
        cleaned
    }
}

pub fn wayland_display() -> String {
    env::var("WAYLAND_DISPLAY").unwrap_or_default()
}

/// Per-session runtime directory: two compositors of one user never share it.
pub fn runtime_dir() -> PathBuf {
    let base = env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| xdg("XDG_CACHE_HOME", ".cache"));
    base.join("victoria")
        .join(display_component(&wayland_display()))
}

/// The daemon socket (`VICTORIA_SOCKET` overrides it for tests).
pub fn socket_path() -> PathBuf {
    if let Some(path) = env::var_os("VICTORIA_SOCKET") {
        return PathBuf::from(path);
    }
    runtime_dir().join("daemon.sock")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_component_is_safe() {
        assert_eq!(display_component("wayland-1"), "wayland-1");
        assert_eq!(display_component("../x y"), ".._x_y");
        assert_eq!(display_component(""), "no-display");
    }
}

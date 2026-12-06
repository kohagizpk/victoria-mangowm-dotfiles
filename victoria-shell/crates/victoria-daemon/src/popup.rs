//! Picture-in-Picture and browser popup watcher (parity with
//! `scripts/popup-pip-watcher.py`, BUG-17).
//!
//! Pure state machine: feed it the `all-monitors` and `all-clients`
//! snapshots of the shared Mango cache, it returns `mmsg dispatch` actions.
//!
//! * The first snapshot marks pre-existing windows; OAuth/extension popups
//!   need a new ID no older than 12 s, a browser app_id, at least two clients
//!   of that app_id (case-insensitive) and no floating/fullscreen/maximized
//!   state. Extension precedes OAuth: 420×600, else 520×680, centred.
//! * PiP takes precedence, also for pre-existing windows, and ignores the
//!   12 s window. Floating, overlay and global are toggled individually only
//!   when absent. When it was tiled or larger than 900×600, it becomes
//!   560×315 in the bottom-right corner with 16 px margins; a small floating
//!   PiP keeps its position and size.
//! * Monitor by name, else the active one, else the first; without geometry
//!   the resize happens now and the move when geometry arrives.
//! * Closed IDs leave every set.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::{Regex, RegexBuilder};

use crate::mango::{Client, Monitor};

pub const POPUP_MAX_AGE: f64 = 12.0;
pub const PIP_W: i32 = 560;
pub const PIP_H: i32 = 315;
pub const PIP_MARGIN_X: i32 = 16;
pub const PIP_MARGIN_Y: i32 = 16;
pub const POPUP_W: i32 = 520;
pub const POPUP_H: i32 = 680;
pub const EXT_POPUP_W: i32 = 420;
pub const EXT_POPUP_H: i32 = 600;

fn build(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .unicode(true)
        .build()
        .expect("static regex")
}

pub fn pip_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| build(r"^(?:picture[- ]in[- ]picture|imagem (?:em|na) imagem)$"))
}

pub fn browser_appid_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        build(r"(?:helium|chromium|chrome|brave|firefox|zen|vivaldi|librewolf|floorp|waterfox|edge|opera)")
    })
}

pub fn extension_popup_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| build(r"^(?:extension:|bitwarden|1password|keepass|metamask|rabby|phantom)"))
}

pub fn oauth_popup_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        build(concat!(
            r"(?:",
            r"google accounts|contas do google|accounts\.google\.com|",
            r"sign in(?:\s*[-–—|]|$)|fazer login(?:\s*[-–—|]|$)|",
            r"log in(?:\s*[-–—|]|$)|entrar(?:\s*[-–—|]|$)|",
            r"\boauth\b|openid|single sign[- ]on|\bsso\b|",
            r"authorize(?:\s+application)?|autorizar|autenticar|authenticate|",
            r"sign in with|continue with|continuar com|",
            r"choose an account|escolha uma conta|",
            r"paypal|gov\.br",
            r")"
        ))
    })
}

/// One `mmsg dispatch <action> client,<id>` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dispatch {
    pub action: String,
    pub client: u64,
}

impl Dispatch {
    fn new(action: impl Into<String>, client: u64) -> Dispatch {
        Dispatch {
            action: action.into(),
            client,
        }
    }

    /// argv as the Python watcher runs it.
    pub fn argv(&self) -> [String; 4] {
        [
            "mmsg".into(),
            "dispatch".into(),
            self.action.clone(),
            format!("client,{}", self.client),
        ]
    }
}

#[derive(Debug, Default)]
pub struct PopupWatcher {
    monitors: Vec<Monitor>,
    initialized: bool,
    initial_ids: HashSet<u64>,
    first_seen: HashMap<u64, f64>,
    handled_pip: HashSet<u64>,
    handled_popup: HashSet<u64>,
    /// PiP windows waiting for monitor geometry: id → monitor name.
    pending_move: HashMap<u64, String>,
}

impl PopupWatcher {
    pub fn new() -> PopupWatcher {
        PopupWatcher::default()
    }

    /// After a stream reconnect everything starts again from a new snapshot.
    pub fn reset(&mut self) {
        *self = PopupWatcher::default();
    }

    pub fn tracked(&self) -> usize {
        self.first_seen.len()
    }

    pub fn update_monitors(&mut self, monitors: &[Monitor]) -> Vec<Dispatch> {
        self.monitors = monitors.to_vec();
        let mut out = Vec::new();
        let pending: Vec<(u64, String)> = self
            .pending_move
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        for (cid, name) in pending {
            if let Some(mon) = self.get_monitor(&name).cloned() {
                self.pending_move.remove(&cid);
                out.push(Self::move_pip(cid, &mon));
            }
        }
        out
    }

    fn get_monitor(&self, name: &str) -> Option<&Monitor> {
        self.monitors
            .iter()
            .find(|m| m.name == name)
            .or_else(|| self.monitors.iter().find(|m| m.active))
            .or_else(|| self.monitors.first())
    }

    /// `now`: monotonic seconds.
    pub fn process_snapshot(&mut self, clients: &[Client], now: f64) -> Vec<Dispatch> {
        let mut out = Vec::new();
        let mut active_ids = HashSet::new();
        let mut appid_counts: HashMap<String, usize> = HashMap::new();
        for c in clients {
            active_ids.insert(c.id);
            let appid = c.appid.to_lowercase();
            if !appid.is_empty() {
                *appid_counts.entry(appid).or_insert(0) += 1;
            }
        }
        if !self.initialized {
            self.initialized = true;
            self.initial_ids = active_ids.clone();
            for cid in &active_ids {
                self.first_seen.insert(*cid, now);
            }
        }
        // Prune closed clients from every set.
        let closed: Vec<u64> = self
            .first_seen
            .keys()
            .filter(|id| !active_ids.contains(id))
            .copied()
            .collect();
        for cid in closed {
            self.first_seen.remove(&cid);
            self.initial_ids.remove(&cid);
            self.handled_pip.remove(&cid);
            self.handled_popup.remove(&cid);
            self.pending_move.remove(&cid);
        }
        for c in clients {
            let cid = c.id;
            let first = *self.first_seen.entry(cid).or_insert(now);
            let title = c.title.trim();
            let appid = c.appid.trim();
            if title.is_empty() {
                continue;
            }
            if pip_re().is_match(title) {
                self.handle_pip(c, &mut out);
                continue;
            }
            if !self.handled_popup.contains(&cid)
                && !self.initial_ids.contains(&cid)
                && (now - first) <= POPUP_MAX_AGE
                && browser_appid_re().is_match(appid)
                && appid_counts
                    .get(&appid.to_lowercase())
                    .copied()
                    .unwrap_or(0)
                    >= 2
                && !c.is_floating
                && !c.is_fullscreen
                && !c.is_maximized
            {
                if extension_popup_re().is_match(title) {
                    self.handle_popup(cid, EXT_POPUP_W, EXT_POPUP_H, &mut out);
                } else if oauth_popup_re().is_match(title) {
                    self.handle_popup(cid, POPUP_W, POPUP_H, &mut out);
                }
            }
        }
        out
    }

    fn handle_pip(&mut self, c: &Client, out: &mut Vec<Dispatch>) {
        let cid = c.id;
        if !self.handled_pip.insert(cid) {
            return;
        }
        let was_tiled = !c.is_floating;
        if was_tiled {
            out.push(Dispatch::new("togglefloating", cid));
        }
        if !c.is_overlay {
            out.push(Dispatch::new("toggleoverlay", cid));
        }
        if !c.is_global {
            out.push(Dispatch::new("toggleglobal", cid));
        }
        if was_tiled || c.width > 900 || c.height > 600 {
            out.push(Dispatch::new(format!("resizewin,{PIP_W},{PIP_H}"), cid));
            match self.get_monitor(&c.monitor).cloned() {
                Some(mon) => out.push(Self::move_pip(cid, &mon)),
                None => {
                    self.pending_move.insert(cid, c.monitor.clone());
                }
            }
        }
    }

    fn move_pip(cid: u64, mon: &Monitor) -> Dispatch {
        let width = if mon.width > 0 { mon.width } else { 1920 };
        let height = if mon.height > 0 { mon.height } else { 1080 };
        let x = mon.x + width - PIP_W - PIP_MARGIN_X;
        let y = mon.y + height - PIP_H - PIP_MARGIN_Y;
        Dispatch::new(format!("movewin,{x},{y}"), cid)
    }

    fn handle_popup(&mut self, cid: u64, w: i32, h: i32, out: &mut Vec<Dispatch>) {
        self.handled_popup.insert(cid);
        out.push(Dispatch::new("togglefloating", cid));
        out.push(Dispatch::new(format!("resizewin,{w},{h}"), cid));
        out.push(Dispatch::new("centerwin", cid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(id: u64, appid: &str, title: &str) -> Client {
        Client {
            id,
            appid: appid.into(),
            title: title.into(),
            monitor: "DP-3".into(),
            width: 1904,
            height: 1036,
            ..Client::default()
        }
    }

    fn monitors() -> Vec<Monitor> {
        vec![
            Monitor {
                name: "DP-1".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                ..Monitor::default()
            },
            Monitor {
                name: "DP-3".into(),
                active: true,
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                ..Monitor::default()
            },
        ]
    }

    fn actions(d: &[Dispatch]) -> Vec<String> {
        d.iter()
            .map(|x| format!("{} {}", x.action, x.client))
            .collect()
    }

    #[test]
    fn regexes_match_the_python_contract() {
        for t in [
            "Picture-in-Picture",
            "picture in picture",
            "Imagem em imagem",
            "IMAGEM NA IMAGEM",
        ] {
            assert!(pip_re().is_match(t), "{t}");
        }
        assert!(!pip_re().is_match("Picture-in-Picture - YouTube"));
        for t in [
            "Sign in - Google Accounts",
            "Fazer login",
            "Entrar | Conta",
            "Continue with Apple",
            "gov.br",
            "Single Sign-On",
            "OAuth consent",
        ] {
            assert!(oauth_popup_re().is_match(t), "{t}");
        }
        assert!(!oauth_popup_re().is_match("Signing instructions"));
        assert!(!oauth_popup_re().is_match("ssology"));
        assert!(extension_popup_re().is_match("Bitwarden"));
        assert!(extension_popup_re().is_match("Extension: (uBlock)"));
        assert!(browser_appid_re().is_match("Helium"));
        assert!(browser_appid_re().is_match("org.mozilla.firefox"));
        assert!(!browser_appid_re().is_match("discord"));
    }

    #[test]
    fn oauth_popup_within_window() {
        let mut w = PopupWatcher::new();
        w.update_monitors(&monitors());
        let main = client(1, "helium", "WhatsApp - Helium");
        assert!(w
            .process_snapshot(std::slice::from_ref(&main), 0.0)
            .is_empty());
        // A new window maps with an empty title …
        let popup = client(2, "helium", "");
        assert!(w.process_snapshot(&[main.clone(), popup], 1.0).is_empty());
        // … and becomes a login popup exactly 12.000 s after it was first seen.
        let popup = client(2, "helium", "Sign in - Google Accounts");
        let out = w.process_snapshot(&[main.clone(), popup.clone()], 13.0);
        assert_eq!(
            actions(&out),
            vec!["togglefloating 2", "resizewin,520,680 2", "centerwin 2"]
        );
        // Already handled: nothing more.
        assert!(w.process_snapshot(&[main, popup], 13.5).is_empty());
    }

    #[test]
    fn boundary_12_000_vs_12_001() {
        let mut w = PopupWatcher::new();
        let main = client(1, "helium", "Helium");
        w.process_snapshot(std::slice::from_ref(&main), 0.0);
        w.process_snapshot(&[main.clone(), client(2, "helium", "")], 100.0);
        let at = w.process_snapshot(&[main.clone(), client(2, "helium", "Fazer login")], 112.000);
        assert_eq!(at.len(), 3, "12.000 s is still inside the window");

        let mut w = PopupWatcher::new();
        w.process_snapshot(std::slice::from_ref(&main), 0.0);
        w.process_snapshot(&[main.clone(), client(2, "helium", "")], 100.0);
        let late = w.process_snapshot(&[main, client(2, "helium", "Fazer login")], 112.001);
        assert!(late.is_empty(), "12.001 s is too late");
    }

    #[test]
    fn old_main_tab_navigating_to_login_never_floats() {
        let mut w = PopupWatcher::new();
        let a = client(1, "helium", "News");
        let b = client(2, "helium", "Mail");
        w.process_snapshot(&[a.clone(), b.clone()], 0.0);
        let out = w.process_snapshot(&[client(1, "helium", "Sign in - Google Accounts"), b], 1.0);
        assert!(out.is_empty());
    }

    #[test]
    fn needs_two_clients_of_same_appid_case_insensitive_and_tiled() {
        let mut w = PopupWatcher::new();
        w.process_snapshot(&[], 0.0);
        // Single browser window: no.
        assert!(w
            .process_snapshot(&[client(5, "Firefox", "Sign in")], 1.0)
            .is_empty());
        let mut w = PopupWatcher::new();
        w.process_snapshot(&[], 0.0);
        let out = w.process_snapshot(
            &[
                client(4, "firefox", "Main"),
                client(5, "Firefox", "Sign in"),
            ],
            1.0,
        );
        assert_eq!(out.len(), 3);
        // Floating popup is left alone.
        let mut w = PopupWatcher::new();
        w.process_snapshot(&[], 0.0);
        let mut floating = client(5, "firefox", "Sign in");
        floating.is_floating = true;
        assert!(w
            .process_snapshot(&[client(4, "firefox", "Main"), floating], 1.0)
            .is_empty());
    }

    #[test]
    fn extension_precedes_oauth() {
        let mut w = PopupWatcher::new();
        w.process_snapshot(&[], 0.0);
        let out = w.process_snapshot(
            &[
                client(1, "brave", "Main"),
                client(2, "brave", "Bitwarden - Sign in"),
            ],
            0.5,
        );
        assert_eq!(
            actions(&out),
            vec!["togglefloating 2", "resizewin,420,600 2", "centerwin 2"]
        );
    }

    #[test]
    fn pip_tiled_moves_to_bottom_right_even_preexisting() {
        let mut w = PopupWatcher::new();
        w.update_monitors(&monitors());
        let out = w.process_snapshot(&[client(9, "firefox", "Picture-in-Picture")], 0.0);
        assert_eq!(
            actions(&out),
            vec![
                "togglefloating 9",
                "toggleoverlay 9",
                "toggleglobal 9",
                "resizewin,560,315 9",
                "movewin,3264,749 9"
            ]
        );
        // Handled once.
        assert!(w
            .process_snapshot(&[client(9, "firefox", "Picture-in-Picture")], 50.0)
            .is_empty());
    }

    #[test]
    fn pip_small_floating_keeps_position_and_flags_checked() {
        let mut w = PopupWatcher::new();
        w.update_monitors(&monitors());
        let mut c = client(3, "helium", "Imagem em imagem");
        c.is_floating = true;
        c.is_overlay = true;
        c.width = 400;
        c.height = 225;
        let out = w.process_snapshot(&[c], 0.0);
        assert_eq!(actions(&out), vec!["toggleglobal 3"]);
    }

    #[test]
    fn pip_large_floating_is_resized() {
        let mut w = PopupWatcher::new();
        w.update_monitors(&monitors());
        let mut c = client(3, "helium", "Picture in picture");
        c.is_floating = true;
        c.is_overlay = true;
        c.is_global = true;
        c.width = 1000;
        c.height = 500;
        let out = w.process_snapshot(&[c], 0.0);
        assert_eq!(
            actions(&out),
            vec!["resizewin,560,315 3", "movewin,3264,749 3"]
        );
    }

    #[test]
    fn pip_waits_for_geometry_and_negative_origin() {
        let mut w = PopupWatcher::new();
        let mut c = client(7, "zen", "Picture-in-Picture");
        c.monitor = "HDMI-A-1".into();
        let out = w.process_snapshot(&[c], 0.0);
        assert_eq!(actions(&out).last().unwrap(), "resizewin,560,315 7");
        let left = Monitor {
            name: "HDMI-A-1".into(),
            x: -1280,
            y: -200,
            width: 1280,
            height: 1024,
            ..Monitor::default()
        };
        let out = w.update_monitors(&[left]);
        // x = -1280 + 1280 - 560 - 16, y = -200 + 1024 - 315 - 16
        assert_eq!(actions(&out), vec!["movewin,-576,493 7"]);
        assert!(w.update_monitors(&monitors()).is_empty(), "moved only once");
    }

    #[test]
    fn monitor_fallback_active_then_first() {
        let mut w = PopupWatcher::new();
        w.update_monitors(&monitors());
        let mut c = client(8, "firefox", "Picture-in-Picture");
        c.monitor = "unknown".into();
        let out = w.process_snapshot(&[c], 0.0);
        assert_eq!(
            actions(&out).last().unwrap(),
            "movewin,3264,749 8",
            "active monitor DP-3"
        );
    }

    #[test]
    fn reused_id_is_a_new_window() {
        let mut w = PopupWatcher::new();
        let main = client(1, "helium", "Main");
        w.process_snapshot(&[main.clone(), client(2, "helium", "Docs")], 0.0);
        // Window 2 closes; later the compositor reuses ID 2 for a popup.
        w.process_snapshot(std::slice::from_ref(&main), 30.0);
        assert_eq!(w.tracked(), 1);
        let out = w.process_snapshot(
            &[main, client(2, "helium", "Sign in - Google Accounts")],
            31.0,
        );
        assert_eq!(out.len(), 3, "the reused ID is not a pre-existing window");
    }

    #[test]
    fn closed_pip_forgotten_and_dispatch_argv() {
        let mut w = PopupWatcher::new();
        w.update_monitors(&monitors());
        let pip = client(4, "firefox", "Picture-in-Picture");
        assert!(!w
            .process_snapshot(std::slice::from_ref(&pip), 0.0)
            .is_empty());
        w.process_snapshot(&[], 1.0);
        assert!(
            !w.process_snapshot(&[pip], 2.0).is_empty(),
            "reopened PiP handled again"
        );
        let d = Dispatch::new("togglefloating", 4);
        assert_eq!(
            d.argv(),
            ["mmsg", "dispatch", "togglefloating", "client,4"].map(String::from)
        );
    }
}

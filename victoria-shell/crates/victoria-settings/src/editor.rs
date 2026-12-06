//! The typed draft shared by every tab, its fields and the 3-way merge used
//! when the configuration changed elsewhere ([BUG-06]: one dirty state, one
//! Apply/Discard bar for all tabs).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use victoria_common::config::{Module, Quick, Settings};
use victoria_common::paths;

/// Display name → (xkb layout, xkb variant); identical to the 3A table in
/// `scripts/victoria_settings.py` (every pair exists in evdev.lst).
pub const KEYBOARDS: &[(&str, &str, &str)] = &[
    ("English (US)", "us", ""),
    ("English (US, international)", "us", "intl"),
    ("English (US, AltGr international)", "us", "altgr-intl"),
    ("English (UK)", "gb", ""),
    ("English (Dvorak)", "us", "dvorak"),
    ("English (Colemak)", "us", "colemak"),
    ("English (Colemak-DH)", "us", "colemak_dh"),
    ("Portuguese (Brazil, ABNT2)", "br", ""),
    ("Portuguese (Brazil, ThinkPad)", "br", "thinkpad"),
    ("Portuguese (Portugal)", "pt", ""),
    ("Spanish (Spain)", "es", ""),
    ("Spanish (Latin America)", "latam", ""),
    ("French (AZERTY)", "fr", ""),
    ("French (Canada)", "ca", ""),
    ("French (Belgium)", "be", ""),
    ("German", "de", ""),
    ("German (Switzerland)", "ch", ""),
    ("Italian", "it", ""),
    ("Dutch", "nl", ""),
    ("Polish", "pl", ""),
    ("Czech", "cz", ""),
    ("Hungarian", "hu", ""),
    ("Romanian", "ro", ""),
    ("Swedish", "se", ""),
    ("Norwegian", "no", ""),
    ("Danish", "dk", ""),
    ("Finnish", "fi", ""),
    ("Turkish", "tr", ""),
    ("Greek", "gr", ""),
    ("Russian", "ru", ""),
    ("Ukrainian", "ua", ""),
    ("Hebrew", "il", ""),
    ("Arabic", "ara", ""),
    ("Japanese", "jp", ""),
    ("Korean", "kr", ""),
];

pub const LAYOUT_SWITCH: &[(&str, &str)] = &[
    ("Alt + Shift", "grp:alt_shift_toggle"),
    ("Super + Space", "grp:win_space_toggle"),
    ("Ctrl + Shift", "grp:ctrl_shift_toggle"),
    ("Caps Lock", "grp:caps_toggle"),
];
pub const TERMINALS: &[&str] = &[
    "Keep current",
    "kitty",
    "foot",
    "alacritty",
    "wezterm",
    "ghostty",
];
pub const BROWSERS: &[&str] = &[
    "Keep current",
    "firefox",
    "helium-browser",
    "brave",
    "chromium",
    "zen-browser",
    "librewolf",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tab {
    Profile,
    Appearance,
    Bar,
    Notifications,
    Input,
    Idle,
    Setup,
    Shortcuts,
    Health,
}

impl Tab {
    pub const ALL: [Tab; 9] = [
        Tab::Profile,
        Tab::Appearance,
        Tab::Bar,
        Tab::Notifications,
        Tab::Input,
        Tab::Idle,
        Tab::Setup,
        Tab::Shortcuts,
        Tab::Health,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Profile => "Profile",
            Tab::Appearance => "Appearance",
            Tab::Bar => "Bar & Clock",
            Tab::Notifications => "Notifications",
            Tab::Input => "Keyboard & Mouse",
            Tab::Idle => "Lock & Idle",
            Tab::Setup => "Setup",
            Tab::Shortcuts => "Shortcuts",
            Tab::Health => "Health",
        }
    }

    /// `--view` names (also the legacy page names of victoria-action.sh).
    pub fn parse(name: &str) -> Option<Tab> {
        Some(match name {
            "profile" => Tab::Profile,
            "appearance" | "" => Tab::Appearance,
            "bar" | "clock" | "bar-clock" => Tab::Bar,
            "notifications" => Tab::Notifications,
            "input" | "keyboard" | "mouse" => Tab::Input,
            "idle" | "lock" => Tab::Idle,
            "setup" => Tab::Setup,
            "shortcuts" => Tab::Shortcuts,
            "health" | "doctor" => Tab::Health,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keyboard {
    pub primary: String,
    pub secondary: String,
    pub switch: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Apps {
    pub terminal: String,
    pub browser: String,
}

/// Everything Settings edits. One value for every tab.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub settings: Settings,
    pub quick: Quick,
    pub keyboard: Keyboard,
    pub apps: Apps,
    pub profile: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Int { min: i64, max: i64, step: i64 },
    Opacity,
    Bool,
    Choice(&'static [&'static str]),
    Keyboard { optional: bool },
    Text { max: usize },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Int(i64),
    Num(f64),
    Bool(bool),
    Text(String),
}

impl Val {
    pub fn display(&self) -> String {
        match self {
            Val::Int(n) => n.to_string(),
            Val::Num(f) => format!("{f:.2}"),
            Val::Bool(true) => "On".into(),
            Val::Bool(false) => "Off".into(),
            Val::Text(s) => s.clone(),
        }
    }
}

macro_rules! fields {
    ($($name:ident: $tab:ident, $key:literal, $label:literal, $kind:expr;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum F { $($name),* }
        impl F {
            pub const ALL: &'static [F] = &[$(F::$name),*];
            pub fn tab(self) -> Tab { match self { $(F::$name => Tab::$tab),* } }
            /// settings.json / quick.json key, or a local name for files
            /// Settings writes outside them.
            pub fn key(self) -> &'static str { match self { $(F::$name => $key),* } }
            pub fn label(self) -> &'static str { match self { $(F::$name => $label),* } }
            pub fn kind(self) -> Kind { match self { $(F::$name => $kind),* } }
        }
    };
}

const INT: fn(i64, i64, i64) -> Kind = |min, max, step| Kind::Int { min, max, step };

fields! {
    ProfileName: Profile, "profile.name", "Display name", Kind::Text { max: 40 };
    WeatherOn: Profile, "weatherOn", "Weather (calendar and bar)", Kind::Bool;
    WeatherCity: Profile, "weatherCity", "Weather city", Kind::Text { max: 60 };
    FontSize: Appearance, "font_size", "Font size", INT(10, 20, 1);
    Gaps: Appearance, "gaps", "Window gaps", INT(0, 30, 1);
    Border: Appearance, "border", "Border width", INT(0, 8, 1);
    Radius: Appearance, "radius", "Corner radius", INT(0, 30, 1);
    Opacity: Appearance, "opacity", "Inactive window opacity", Kind::Opacity;
    Animations: Appearance, "animations", "Animations", Kind::Bool;
    AnimationSpeed: Appearance, "animation_speed", "Animation speed", Kind::Choice(&["fast", "normal", "relaxed"]);
    Shadows: Appearance, "shadows", "Shadows", Kind::Bool;
    ColorMode: Appearance, "color_mode", "Colours", Kind::Choice(&["wallpaper", "fixed"]);
    Accent: Appearance, "accent", "Fixed accent colour", Kind::Text { max: 7 };
    CursorSize: Appearance, "cursor_size", "Cursor size", INT(16, 64, 2);
    BarPosition: Bar, "bar_position", "Bar position", Kind::Choice(&["top", "bottom"]);
    BarMargin: Bar, "bar_margin", "Bar margin", INT(0, 16, 1);
    EnableMpris: Bar, "enable_mpris", "Media (MPRIS) support", Kind::Bool;
    Clock24h: Bar, "clock_24h", "24-hour clock", Kind::Bool;
    ClockSeconds: Bar, "clock_seconds", "Show seconds", Kind::Bool;
    DateFormat: Bar, "date_format", "Date format", Kind::Choice(&["dmy", "mdy", "ymd"]);
    NotificationPosition: Notifications, "notification_position", "Position", Kind::Choice(&["top-right", "top-left", "bottom-left", "bottom-right"]);
    NotificationTimeout: Notifications, "notification_timeout", "Timeout (s, 0 = keep)", INT(0, 60, 1);
    NotificationWidth: Notifications, "notification_width", "Width", INT(300, 600, 10);
    NotificationImages: Notifications, "notification_images", "Show images", Kind::Bool;
    Dnd: Notifications, "dnd", "Do not disturb", Kind::Bool;
    KbPrimary: Input, "keyboard.primary", "Keyboard layout", Kind::Keyboard { optional: false };
    KbSecondary: Input, "keyboard.secondary", "Second layout", Kind::Keyboard { optional: true };
    KbSwitch: Input, "keyboard.switch", "Switch layouts with", Kind::Choice(&["Alt + Shift", "Super + Space", "Ctrl + Shift", "Caps Lock"]);
    RepeatRate: Input, "repeat_rate", "Key repeat rate", INT(10, 80, 1);
    RepeatDelay: Input, "repeat_delay", "Key repeat delay (ms)", INT(150, 1000, 25);
    FocusFollowsMouse: Input, "focus_follows_mouse", "Focus follows mouse", Kind::Bool;
    NaturalScroll: Input, "natural_scroll", "Natural scrolling", Kind::Bool;
    TapToClick: Input, "tap_to_click", "Tap to click", Kind::Bool;
    IdleEnabled: Idle, "idle_enabled", "Lock when idle", Kind::Bool;
    IdleLock: Idle, "idle_lock_minutes", "Lock after (min)", INT(1, 120, 1);
    IdleScreen: Idle, "idle_screen_minutes", "Screen off after (min)", INT(1, 180, 1);
    IdleSuspend: Idle, "idle_suspend_minutes", "Suspend after (min, 0 = never)", INT(0, 240, 5);
    Terminal: Setup, "apps.terminal", "Terminal", Kind::Choice(TERMINALS);
    Browser: Setup, "apps.browser", "Browser", Kind::Choice(BROWSERS);
}

fn keyboard_names(optional: bool) -> Vec<&'static str> {
    let mut v: Vec<&'static str> = if optional { vec!["None"] } else { vec![] };
    v.extend(KEYBOARDS.iter().map(|k| k.0));
    v
}

impl F {
    pub fn get(self, d: &Draft) -> Val {
        let s = &d.settings;
        let int = |n: u32| Val::Int(n as i64);
        match self {
            F::ProfileName => Val::Text(d.profile.clone()),
            F::WeatherOn => Val::Bool(d.quick.weather_on),
            F::WeatherCity => Val::Text(d.quick.weather_city.clone()),
            F::FontSize => int(s.font_size),
            F::Gaps => int(s.gaps),
            F::Border => int(s.border),
            F::Radius => int(s.radius),
            F::Opacity => Val::Num(s.opacity),
            F::Animations => Val::Bool(s.animations),
            F::AnimationSpeed => Val::Text(s.animation_speed.clone()),
            F::Shadows => Val::Bool(s.shadows),
            F::ColorMode => Val::Text(s.color_mode.clone()),
            F::Accent => Val::Text(s.accent.clone()),
            F::CursorSize => int(s.cursor_size),
            F::BarPosition => Val::Text(s.bar_position.clone()),
            F::BarMargin => int(s.bar_margin),
            F::EnableMpris => Val::Bool(s.enable_mpris),
            F::Clock24h => Val::Bool(s.clock_24h),
            F::ClockSeconds => Val::Bool(s.clock_seconds),
            F::DateFormat => Val::Text(s.date_format.clone()),
            F::NotificationPosition => Val::Text(s.notification_position.clone()),
            F::NotificationTimeout => int(s.notification_timeout),
            F::NotificationWidth => int(s.notification_width),
            F::NotificationImages => Val::Bool(s.notification_images),
            F::Dnd => Val::Bool(d.quick.dnd),
            F::KbPrimary => Val::Text(d.keyboard.primary.clone()),
            F::KbSecondary => Val::Text(d.keyboard.secondary.clone()),
            F::KbSwitch => Val::Text(d.keyboard.switch.clone()),
            F::RepeatRate => int(s.repeat_rate),
            F::RepeatDelay => int(s.repeat_delay),
            F::FocusFollowsMouse => Val::Bool(s.focus_follows_mouse),
            F::NaturalScroll => Val::Bool(s.natural_scroll),
            F::TapToClick => Val::Bool(s.tap_to_click),
            F::IdleEnabled => Val::Bool(s.idle_enabled),
            F::IdleLock => int(s.idle_lock_minutes),
            F::IdleScreen => int(s.idle_screen_minutes),
            F::IdleSuspend => int(s.idle_suspend_minutes),
            F::Terminal => Val::Text(d.apps.terminal.clone()),
            F::Browser => Val::Text(d.apps.browser.clone()),
        }
    }

    /// Set a value; integers are clamped to the field range.
    pub fn set(self, d: &mut Draft, v: Val) {
        let (lo, hi) = match self.kind() {
            Kind::Int { min, max, .. } => (min, max),
            _ => (0, i64::MAX),
        };
        let n = match &v {
            Val::Int(n) => (*n).clamp(lo, hi) as u32,
            _ => 0,
        };
        let b = matches!(v, Val::Bool(true));
        let text = match &v {
            Val::Text(t) => t.clone(),
            _ => String::new(),
        };
        let s = &mut d.settings;
        match self {
            F::ProfileName => d.profile = text.chars().take(40).collect(),
            F::WeatherOn => d.quick.weather_on = b,
            F::WeatherCity => {
                let city: String = text.chars().take(60).collect();
                // Typing the first city is asking for weather: switch it on
                // instead of keeping a city that silently does nothing.
                if d.quick.weather_city.trim().is_empty() && !city.trim().is_empty() {
                    d.quick.weather_on = true;
                }
                d.quick.weather_city = city;
            }
            F::FontSize => s.font_size = n,
            F::Gaps => s.gaps = n,
            F::Border => s.border = n,
            F::Radius => s.radius = n,
            F::Opacity => {
                if let Val::Num(f) = v {
                    s.opacity = ((f.clamp(0.70, 1.0)) * 100.0).round() / 100.0;
                }
            }
            F::Animations => s.animations = b,
            F::AnimationSpeed => s.animation_speed = text,
            F::Shadows => s.shadows = b,
            F::ColorMode => s.color_mode = text,
            F::Accent => s.accent = text.chars().take(7).collect(),
            F::CursorSize => s.cursor_size = n,
            F::BarPosition => s.bar_position = text,
            F::BarMargin => s.bar_margin = n,
            F::EnableMpris => set_mpris(d, b),
            F::Clock24h => s.clock_24h = b,
            F::ClockSeconds => s.clock_seconds = b,
            F::DateFormat => s.date_format = text,
            F::NotificationPosition => s.notification_position = text,
            F::NotificationTimeout => s.notification_timeout = n,
            F::NotificationWidth => s.notification_width = n,
            F::NotificationImages => s.notification_images = b,
            F::Dnd => d.quick.dnd = b,
            F::KbPrimary => d.keyboard.primary = text,
            F::KbSecondary => d.keyboard.secondary = text,
            F::KbSwitch => d.keyboard.switch = text,
            F::RepeatRate => s.repeat_rate = n,
            F::RepeatDelay => s.repeat_delay = n,
            F::FocusFollowsMouse => s.focus_follows_mouse = b,
            F::NaturalScroll => s.natural_scroll = b,
            F::TapToClick => s.tap_to_click = b,
            F::IdleEnabled => s.idle_enabled = b,
            F::IdleLock => s.idle_lock_minutes = n,
            F::IdleScreen => s.idle_screen_minutes = n,
            F::IdleSuspend => s.idle_suspend_minutes = n,
            F::Terminal => d.apps.terminal = text,
            F::Browser => d.apps.browser = text,
        }
    }

    pub fn choices(self) -> Vec<&'static str> {
        match self.kind() {
            Kind::Choice(c) => c.to_vec(),
            Kind::Keyboard { optional } => keyboard_names(optional),
            _ => vec![],
        }
    }

    /// Step an integer, opacity or choice by `dir` (±1); toggle a boolean.
    pub fn step(self, d: &mut Draft, dir: i64) {
        match (self.kind(), self.get(d)) {
            (Kind::Int { step, .. }, Val::Int(n)) => self.set(d, Val::Int(n + dir * step)),
            (Kind::Opacity, Val::Num(f)) => self.set(d, Val::Num(f + dir as f64 * 0.02)),
            (Kind::Bool, Val::Bool(b)) => self.set(d, Val::Bool(!b)),
            (Kind::Choice(_) | Kind::Keyboard { .. }, Val::Text(t)) => {
                let list = self.choices();
                let i = list.iter().position(|c| *c == t).unwrap_or(0) as i64;
                let next = (i + dir).rem_euclid(list.len().max(1) as i64) as usize;
                if let Some(v) = list.get(next) {
                    self.set(d, Val::Text((*v).to_owned()));
                }
            }
            _ => {}
        }
    }

    /// Mango keys of the generated appearance/input files that a manual line
    /// in local/custom.conf would override.
    pub fn mango_keys(self) -> &'static [&'static str] {
        match self {
            F::Gaps => &[
                "gap_inner_horizontal",
                "gap_inner_vertical",
                "gap_outer_horizontal",
                "gap_outer_vertical",
            ],
            F::Border => &["border_px"],
            F::Radius => &["border_radius"],
            F::Opacity => &["unfocused_opacity"],
            F::Animations => &["animations", "layer_animations"],
            F::AnimationSpeed => &[
                "animation_duration_move",
                "animation_duration_open",
                "animation_duration_tag",
                "animation_duration_close",
                "animation_duration_focus",
            ],
            F::Shadows => &["shadows", "layer_shadows"],
            F::CursorSize => &["cursor_size", "cursor_theme"],
            F::FocusFollowsMouse => &["sloppy_focus"],
            F::NaturalScroll => &["trackpad_natural_scrolling"],
            F::TapToClick => &["tap_to_click"],
            F::RepeatRate => &["repeat_rate"],
            F::RepeatDelay => &["repeat_delay"],
            F::KbPrimary | F::KbSecondary => &["xkb_rules_layout", "xkb_rules_variant"],
            F::KbSwitch => &["xkb_rules_options"],
            _ => &[],
        }
    }

    pub fn is_quick(self) -> bool {
        matches!(self, F::Dnd | F::WeatherOn | F::WeatherCity)
    }

    /// Stored in settings.json.
    pub fn is_settings(self) -> bool {
        !self.key().contains('.') && !self.is_quick()
    }
}

/// `enable_mpris` follows the chips both ways: off disables every MPRIS chip
/// (position and options are kept), on re-enables them.
pub fn set_mpris(d: &mut Draft, on: bool) {
    d.settings.enable_mpris = on;
    for zone in victoria_common::config::Zone::ALL {
        for chip in d.settings.bar_layout.zone_mut(zone) {
            if chip.module == Module::Mpris {
                chip.enabled = on;
            }
        }
    }
}

/// Legacy `show_*` switches mirror the layout so Waybar/Quickshell keep the
/// same choice after a switch back.
pub fn sync_legacy(s: &mut Settings) {
    let uses = |m: Module| s.bar_layout.uses(m);
    let stats = uses(Module::Cpu) || uses(Module::Memory) || uses(Module::Temperature);
    let media = s.enable_mpris && uses(Module::Mpris);
    let cava = uses(Module::Cava);
    let tray = uses(Module::Tray);
    s.show_stats = stats;
    s.show_media = media;
    s.show_visualizer = cava;
    s.show_tray = tray;
    // SceneFX #198: Settings never re-enables blur.
    s.blur = false;
}

/// Field-level problems the schema cannot express.
pub fn check(d: &Draft) -> Vec<(String, String)> {
    let s = &d.settings;
    let mut out = Vec::new();
    let hex = s.accent.len() == 7
        && s.accent.starts_with('#')
        && s.accent[1..].chars().all(|c| c.is_ascii_hexdigit());
    if !hex {
        out.push(("accent".into(), "use a colour such as #B9413E".into()));
    }
    if s.idle_enabled
        && (s.idle_screen_minutes < s.idle_lock_minutes
            || (s.idle_suspend_minutes != 0 && s.idle_suspend_minutes < s.idle_screen_minutes))
    {
        out.push((
            "idle_screen_minutes".into(),
            "idle times must follow lock ≤ screen off ≤ suspend (0 = never suspend)".into(),
        ));
    }
    if d.profile.trim().is_empty() {
        out.push(("profile.name".into(), "the display name is empty".into()));
    }
    // Never turn weather off behind the user's back: say what is missing.
    if d.quick.weather_on && d.quick.weather_city.trim().is_empty() {
        out.push((
            "weatherCity".into(),
            "type a city (e.g. Curitiba) or turn weather off".into(),
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Reading the active generation
// ---------------------------------------------------------------------------

fn read_text(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default()
}

/// Effective `xkb_rules_*` (config.conf, then local/current/input.conf, then
/// local/custom.conf; the last value wins as in Mango).
pub fn current_keyboard(root: &Path) -> Keyboard {
    let mut layout = "us".to_owned();
    let mut variant = String::new();
    let mut options = String::new();
    for p in [
        root.join("config.conf"),
        root.join("local/current/input.conf"),
        root.join("local/custom.conf"),
    ] {
        for line in read_text(&p).lines() {
            let line = line.trim();
            if let Some((k, v)) = line.split_once('=') {
                let v = v.split('#').next().unwrap_or("").trim().to_owned();
                match k.trim() {
                    "xkb_rules_layout" => layout = v,
                    "xkb_rules_variant" => variant = v,
                    "xkb_rules_options" => options = v,
                    _ => {}
                }
            }
        }
    }
    let layouts: Vec<&str> = layout.split(',').collect();
    let mut variants: Vec<&str> = variant.split(',').collect();
    variants.resize(layouts.len().max(variants.len()), "");
    let name = |l: &str, v: &str| -> String {
        KEYBOARDS
            .iter()
            .find(|k| k.1 == l && k.2 == v)
            .map(|k| k.0.to_owned())
            .unwrap_or_else(|| "English (US)".to_owned())
    };
    let primary = name(layouts[0], variants[0]);
    let secondary = if layouts.len() > 1 {
        name(layouts[1], variants[1])
    } else {
        "None".to_owned()
    };
    let switch = LAYOUT_SWITCH
        .iter()
        .find(|(_, o)| options.contains(o))
        .map(|(n, _)| (*n).to_owned())
        .unwrap_or_else(|| "Alt + Shift".to_owned());
    Keyboard {
        primary,
        secondary,
        switch,
    }
}

pub fn current_apps(root: &Path) -> Apps {
    let text = read_text(&root.join("local/current/apps.env"));
    let get = |key: &str, list: &[&str]| -> String {
        text.lines()
            .filter_map(|l| l.strip_prefix(key))
            .filter_map(|l| l.strip_prefix('='))
            .next_back()
            .filter(|v| list.contains(v))
            .unwrap_or("Keep current")
            .to_owned()
    };
    Apps {
        terminal: get("TERMINAL", TERMINALS),
        browser: get("BROWSER", BROWSERS),
    }
}

pub fn profile_path() -> PathBuf {
    paths::state_dir().join("profile.json")
}

pub fn current_profile() -> String {
    let stored = fs::read(profile_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["name"].as_str().map(str::to_owned))
        .filter(|s| !s.trim().is_empty());
    stored.unwrap_or_else(account_name)
}

/// The GECOS name, else the login name.
pub fn account_name() -> String {
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() {
            let gecos = std::ffi::CStr::from_ptr((*pw).pw_gecos).to_string_lossy();
            let first = gecos.split(',').next().unwrap_or("").trim().to_owned();
            if !first.is_empty() {
                return first;
            }
            let name = std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy();
            if !name.is_empty() {
                return name.into_owned();
            }
        }
    }
    std::env::var("USER").unwrap_or_else(|_| "Victoria".into())
}

pub fn draft_from(settings: Settings, quick: Quick, root: &Path) -> Draft {
    Draft {
        settings,
        quick,
        keyboard: current_keyboard(root),
        apps: current_apps(root),
        profile: current_profile(),
    }
}

/// Mango keys written by `local/custom.conf` outside the legacy managed block.
pub fn manual_overrides(custom: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut managed = false;
    for line in custom.lines() {
        let t = line.trim();
        if t == "# BEGIN VICTORIA SETTINGS" {
            managed = true;
            continue;
        }
        if t == "# END VICTORIA SETTINGS" {
            managed = false;
            continue;
        }
        if managed || t.starts_with('#') {
            continue;
        }
        if let Some((k, _)) = t.split_once('=') {
            let k = k.trim();
            if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                out.insert(k.to_owned());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// The editor: base generation + draft
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub field: String,
    pub mine: String,
    pub theirs: String,
}

pub struct Editor {
    pub root: PathBuf,
    pub base: Draft,
    pub draft: Draft,
    pub revision: u64,
    pub read_only: bool,
    /// Revision announced by the daemon after an external change.
    pub remote: Option<u64>,
    pub conflicts: Vec<Conflict>,
    pub diagnostics: Vec<(String, String)>,
    pub overrides: BTreeSet<String>,
}

impl Editor {
    pub fn new(root: PathBuf, config: &Value) -> Editor {
        let (settings, quick) = parse_config(config);
        let base = draft_from(settings, quick, &root);
        let overrides = manual_overrides(&read_text(&root.join("local/custom.conf")));
        Editor {
            draft: base.clone(),
            base,
            revision: config["revision"].as_u64().unwrap_or(0),
            read_only: config["read_only"] == true,
            remote: None,
            conflicts: vec![],
            diagnostics: vec![],
            overrides,
            root,
        }
    }

    pub fn dirty(&self) -> bool {
        self.draft != self.base
    }

    pub fn tab_dirty(&self, tab: Tab) -> bool {
        let fields = F::ALL
            .iter()
            .filter(|f| f.tab() == tab)
            .any(|f| f.get(&self.base) != f.get(&self.draft));
        fields
            || (tab == Tab::Bar && self.base.settings.bar_layout != self.draft.settings.bar_layout)
    }

    pub fn dirty_tabs(&self) -> Vec<Tab> {
        Tab::ALL
            .into_iter()
            .filter(|t| self.tab_dirty(*t))
            .collect()
    }

    pub fn discard(&mut self) {
        self.draft = self.base.clone();
        self.conflicts.clear();
        self.diagnostics.clear();
    }

    /// A field edited in the draft that a manual line overrides.
    pub fn shadowed(&self, f: F) -> Option<&'static str> {
        f.mango_keys()
            .iter()
            .find(|k| self.overrides.contains(**k))
            .copied()
    }

    pub fn shadowed_edits(&self) -> Vec<(F, &'static str)> {
        F::ALL
            .iter()
            .filter(|f| f.get(&self.base) != f.get(&self.draft))
            .filter_map(|f| self.shadowed(*f).map(|k| (*f, k)))
            .collect()
    }

    /// After a successful Apply: the draft is the new base.
    pub fn committed(&mut self, revision: u64) {
        self.base = self.draft.clone();
        self.revision = revision;
        self.remote = None;
        self.conflicts.clear();
        self.diagnostics.clear();
        self.overrides = manual_overrides(&read_text(&self.root.join("local/custom.conf")));
    }

    /// A newer configuration arrived (daemon event or conflict answer).
    /// Without local edits it simply becomes the draft. With edits, fields
    /// only changed elsewhere are taken, fields changed on both sides with
    /// different values are reported and keep the draft's value.
    pub fn rebase(&mut self, config: &Value) {
        let (settings, quick) = parse_config(config);
        let theirs = draft_from(settings, quick, &self.root);
        let revision = config["revision"].as_u64().unwrap_or(self.revision);
        self.read_only = config["read_only"] == true;
        if !self.dirty() {
            self.base = theirs.clone();
            self.draft = theirs;
            self.revision = revision;
            self.remote = None;
            return;
        }
        let mut conflicts = Vec::new();
        for f in F::ALL {
            let (b, t, m) = (f.get(&self.base), f.get(&theirs), f.get(&self.draft));
            if t != b {
                if m == b {
                    f.set(&mut self.draft, t);
                } else if m != t {
                    conflicts.push(Conflict {
                        field: f.label().into(),
                        mine: m.display(),
                        theirs: t.display(),
                    });
                }
            }
        }
        let (b, t) = (&self.base.settings.bar_layout, &theirs.settings.bar_layout);
        if t != b {
            if self.draft.settings.bar_layout == *b {
                self.draft.settings.bar_layout = t.clone();
            } else if self.draft.settings.bar_layout != *t {
                conflicts.push(Conflict {
                    field: "Bar layout".into(),
                    mine: layout_summary(&self.draft.settings),
                    theirs: layout_summary(&theirs.settings),
                });
            }
        }
        // Keys outside the editor (unknown fields, other quick toggles) come
        // from the newer file so Apply never reverts them.
        self.draft.settings.extra = theirs.settings.extra.clone();
        let dnd = self.draft.quick.dnd;
        self.draft.quick = Quick {
            dnd,
            ..theirs.quick.clone()
        };
        self.base = theirs;
        self.revision = revision;
        self.remote = None;
        self.conflicts = conflicts;
    }

    /// The documents to validate and apply.
    pub fn payload(&self) -> (Value, Value) {
        let mut s = self.draft.settings.clone();
        sync_legacy(&mut s);
        let mut q = self.draft.quick.clone();
        q.normalize_weather();
        (s.to_value(), q.to_value())
    }
}

fn layout_summary(s: &Settings) -> String {
    victoria_common::config::Zone::ALL
        .iter()
        .map(|z| {
            s.bar_layout
                .zone(*z)
                .iter()
                .filter(|c| c.enabled)
                .count()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("/")
        + " chips"
}

/// `config` topic snapshot → typed documents (defaults for missing parts).
pub fn parse_config(config: &Value) -> (Settings, Quick) {
    let settings = Settings::from_value(&config["settings"])
        .map(|l| l.value)
        .unwrap_or_default();
    let quick = Quick::from_value(&config["quick"])
        .map(|l| l.value)
        .unwrap_or_default();
    (settings, quick)
}

/// A config snapshot read from the files directly (no daemon running).
pub fn snapshot_from_disk() -> Value {
    let read = |p: PathBuf| -> Value {
        fs::read(p)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| json!({}))
    };
    let settings = Settings::from_value(&read(paths::settings_path()))
        .map(|l| l.value)
        .unwrap_or_default();
    let quick = Quick::from_value(&read(paths::quick_path()))
        .map(|l| l.value)
        .unwrap_or_default();
    json!({"revision": 0, "settings": settings.to_value(), "quick": quick.to_value(), "read_only": false})
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: &str = include_str!("../../../fixtures/settings-v1.json");
    const Q1: &str = include_str!("../../../fixtures/quick-v1.json");

    fn config(rev: u64) -> Value {
        let s: Value = serde_json::from_str(V1).unwrap();
        let q: Value = serde_json::from_str(Q1).unwrap();
        let s = Settings::from_value(&s).unwrap().value.to_value();
        let mut q = Quick::from_value(&q).unwrap().value;
        q.normalize_weather();
        json!({"revision": rev, "settings": s, "quick": q.to_value()})
    }

    fn editor() -> Editor {
        let dir = std::env::temp_dir().join(format!("victoria-editor-{}", std::process::id()));
        Editor::new(dir, &config(7))
    }

    #[test]
    fn weather_lives_on_the_profile_tab() {
        let mut e = editor();
        assert_eq!(F::WeatherOn.tab(), Tab::Profile);
        assert_eq!(F::WeatherCity.tab(), Tab::Profile);
        assert!(F::WeatherOn.is_quick() && !F::WeatherCity.is_settings());
        e.draft.quick.weather_on = false;
        e.draft.quick.weather_city.clear();
        F::WeatherCity.set(&mut e.draft, Val::Text("São Paulo".into()));
        assert_eq!(F::WeatherCity.get(&e.draft), Val::Text("São Paulo".into()));
        assert_eq!(F::WeatherOn.get(&e.draft), Val::Bool(true));
        assert!(check(&e.draft).iter().all(|(k, _)| k != "weatherCity"));
        F::WeatherOn.step(&mut e.draft, 1);
        assert_eq!(F::WeatherOn.get(&e.draft), Val::Bool(false));
        assert_eq!(e.draft.quick.weather_city, "São Paulo");
        // On without a city is reported, not silently switched off.
        F::WeatherCity.set(&mut e.draft, Val::Text(String::new()));
        F::WeatherOn.set(&mut e.draft, Val::Bool(true));
        assert!(check(&e.draft).iter().any(|(k, _)| k == "weatherCity"));
        assert!(e.dirty_tabs().contains(&Tab::Profile));
    }

    #[test]
    fn one_dirty_state_for_every_tab() {
        let mut e = editor();
        assert!(!e.dirty());
        F::Gaps.step(&mut e.draft, 1);
        F::NotificationTimeout.step(&mut e.draft, 1);
        assert!(e.dirty());
        assert_eq!(e.dirty_tabs(), vec![Tab::Appearance, Tab::Notifications]);
        e.discard();
        assert!(!e.dirty() && e.dirty_tabs().is_empty());
    }

    #[test]
    fn ranges_and_choices() {
        let mut e = editor();
        for _ in 0..100 {
            F::Gaps.step(&mut e.draft, 1);
        }
        assert_eq!(e.draft.settings.gaps, 30);
        F::Opacity.set(&mut e.draft, Val::Num(0.1));
        assert_eq!(e.draft.settings.opacity, 0.7);
        F::DateFormat.step(&mut e.draft, -1);
        assert_eq!(e.draft.settings.date_format, "ymd");
        F::KbSecondary.step(&mut e.draft, 1);
        assert_eq!(e.draft.keyboard.secondary, "English (US)");
        F::KbSecondary.step(&mut e.draft, -1);
        assert_eq!(e.draft.keyboard.secondary, "None");
    }

    #[test]
    fn mpris_switch_follows_chips() {
        let mut e = editor();
        assert!(e.draft.settings.enable_mpris);
        F::EnableMpris.step(&mut e.draft, 1);
        assert!(!e.draft.settings.enable_mpris);
        assert!(!e.draft.settings.bar_layout.uses(Module::Mpris));
        let (s, _) = e.payload();
        assert_eq!(s["show_media"], false);
        F::EnableMpris.step(&mut e.draft, 1);
        assert!(e.draft.settings.bar_layout.uses(Module::Mpris));
    }

    #[test]
    fn rebase_merges_and_reports_conflicts() {
        let mut e = editor();
        F::Gaps.set(&mut e.draft, Val::Int(12));
        F::Border.set(&mut e.draft, Val::Int(4));
        let mut theirs = config(8);
        theirs["settings"]["gaps"] = json!(10);
        theirs["settings"]["radius"] = json!(4);
        theirs["settings"]["border"] = json!(4);
        e.rebase(&theirs);
        assert_eq!(e.revision, 8);
        assert_eq!(e.draft.settings.gaps, 12, "draft preserved");
        assert_eq!(e.draft.settings.radius, 4, "external edit taken");
        assert_eq!(e.conflicts.len(), 1);
        assert_eq!(e.conflicts[0].field, "Window gaps");
        assert_eq!(
            (e.conflicts[0].mine.as_str(), e.conflicts[0].theirs.as_str()),
            ("12", "10")
        );
        assert!(e.dirty());
    }

    #[test]
    fn overrides_outside_the_managed_block() {
        let text = "# personal\nborder_px=3\n# BEGIN VICTORIA SETTINGS\ngaps=1\n# END VICTORIA SETTINGS\nblur=0\n";
        let o = manual_overrides(text);
        assert!(o.contains("border_px") && o.contains("blur") && !o.contains("gaps"));
        let mut e = editor();
        e.overrides = o;
        assert!(e.shadowed_edits().is_empty(), "nothing edited yet");
        F::Border.step(&mut e.draft, 1);
        assert_eq!(e.shadowed_edits(), vec![(F::Border, "border_px")]);
    }

    #[test]
    fn checks() {
        let mut e = editor();
        assert!(check(&e.draft).is_empty());
        F::Accent.set(&mut e.draft, Val::Text("#12345".into()));
        F::IdleEnabled.set(&mut e.draft, Val::Bool(true));
        F::IdleLock.set(&mut e.draft, Val::Int(30));
        F::IdleScreen.set(&mut e.draft, Val::Int(5));
        let keys: Vec<String> = check(&e.draft).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, vec!["accent", "idle_screen_minutes"]);
    }

    #[test]
    fn keyboard_from_files() {
        let dir = std::env::temp_dir().join(format!("victoria-kb-{}", std::process::id()));
        fs::create_dir_all(dir.join("local/current")).unwrap();
        fs::write(dir.join("config.conf"), "xkb_rules_layout=us\n").unwrap();
        fs::write(
            dir.join("local/current/input.conf"),
            "xkb_rules_layout=br,us\nxkb_rules_variant=,intl\nxkb_rules_options=grp:caps_toggle\n",
        )
        .unwrap();
        let k = current_keyboard(&dir);
        assert_eq!(k.primary, "Portuguese (Brazil, ABNT2)");
        assert_eq!(k.secondary, "English (US, international)");
        assert_eq!(k.switch, "Caps Lock");
        fs::remove_dir_all(dir).unwrap();
    }
}

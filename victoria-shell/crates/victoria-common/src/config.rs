//! Persisted configuration: `local/settings.json` and `quick.json`.
//!
//! * Writing is always schema v2. Reading accepts v1 (no `schema_version`),
//!   applies the defaults in this layer and keeps unknown fields for the
//!   round-trip. A future schema opens read-only.
//! * Validation reports every problem with a JSON Pointer; a malformed file is
//!   rejected with its line and column and the caller keeps the last valid
//!   generation.
//! * The v1 → v2 migration is deterministic: migrating its own output yields
//!   the same bytes.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const SCHEMA_VERSION: u64 = 2;
pub const MAX_JSON_BYTES: usize = 256 * 1024;
pub const MAX_CHIPS_PER_ZONE: usize = 64;

/// One validation problem, located by a JSON Pointer (RFC 6901).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub pointer: String,
    pub message: String,
}

impl Diagnostic {
    pub fn new(pointer: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            pointer: pointer.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = if self.pointer.is_empty() {
            "/"
        } else {
            &self.pointer
        };
        write!(f, "{at}: {}", self.message)
    }
}

/// Escape one reference token of a JSON Pointer.
pub fn pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// Why a document could not be loaded.
#[derive(Debug, Clone, PartialEq)]
pub enum LoadError {
    TooLarge(usize),
    /// Not JSON at all: line and column of the first syntax error.
    Syntax {
        line: usize,
        column: usize,
        message: String,
    },
    Invalid(Vec<Diagnostic>),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::TooLarge(n) => {
                write!(f, "file has {n} bytes; the limit is {MAX_JSON_BYTES}")
            }
            LoadError::Syntax {
                line,
                column,
                message,
            } => write!(f, "line {line}, column {column}: {message}"),
            LoadError::Invalid(list) => {
                let parts: Vec<String> = list.iter().map(ToString::to_string).collect();
                write!(f, "{}", parts.join("; "))
            }
        }
    }
}

impl std::error::Error for LoadError {}

/// Parse JSON with the size limit and a located syntax error.
pub fn parse_json(bytes: &[u8]) -> Result<Value, LoadError> {
    if bytes.len() > MAX_JSON_BYTES {
        return Err(LoadError::TooLarge(bytes.len()));
    }
    serde_json::from_slice(bytes).map_err(|e| LoadError::Syntax {
        line: e.line(),
        column: e.column(),
        message: e.to_string(),
    })
}

// ---------------------------------------------------------------------------
// Bar modules
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Module {
    Tags,
    Mic,
    Audio,
    Cpu,
    Memory,
    Temperature,
    Network,
    Battery,
    Keyboard,
    Mpris,
    Cava,
    Clock,
    Weather,
    Recording,
    Notifications,
    Focus,
    Tray,
    ControlCenter,
    Settings,
    Power,
    Separator,
}

impl Module {
    pub const ALL: [Module; 21] = [
        Module::Tags,
        Module::Mic,
        Module::Audio,
        Module::Cpu,
        Module::Memory,
        Module::Temperature,
        Module::Network,
        Module::Battery,
        Module::Keyboard,
        Module::Mpris,
        Module::Cava,
        Module::Clock,
        Module::Weather,
        Module::Recording,
        Module::Notifications,
        Module::Focus,
        Module::Tray,
        Module::ControlCenter,
        Module::Settings,
        Module::Power,
        Module::Separator,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Module::Tags => "tags",
            Module::Mic => "mic",
            Module::Audio => "audio",
            Module::Cpu => "cpu",
            Module::Memory => "memory",
            Module::Temperature => "temperature",
            Module::Network => "network",
            Module::Battery => "battery",
            Module::Keyboard => "keyboard",
            Module::Mpris => "mpris",
            Module::Cava => "cava",
            Module::Clock => "clock",
            Module::Weather => "weather",
            Module::Recording => "recording",
            Module::Notifications => "notifications",
            Module::Focus => "focus",
            Module::Tray => "tray",
            Module::ControlCenter => "control_center",
            Module::Settings => "settings",
            Module::Power => "power",
            Module::Separator => "separator",
        }
    }

    pub fn parse(name: &str) -> Option<Module> {
        Module::ALL.iter().copied().find(|m| m.as_str() == name)
    }

    /// Minimum refresh interval when the module accepts `interval_ms`.
    pub fn interval_floor_ms(self) -> Option<u64> {
        match self {
            Module::Cpu | Module::Memory | Module::Temperature | Module::Network => Some(1_000),
            Module::Cava => Some(50),
            Module::Clock => Some(1_000),
            Module::Weather => Some(15 * 60 * 1_000),
            _ => None,
        }
    }

    /// Default refresh interval of periodic modules.
    pub fn default_interval_ms(self) -> Option<u64> {
        match self {
            Module::Cpu | Module::Memory | Module::Network => Some(2_000),
            Module::Temperature => Some(5_000),
            Module::Cava => Some(50),
            Module::Clock => Some(1_000),
            Module::Weather => Some(30 * 60 * 1_000),
            _ => None,
        }
    }

    /// Placeholders a `format` template may use; `None` = no `format` option.
    pub fn placeholders(self) -> Option<&'static [&'static str]> {
        Some(match self {
            Module::Cpu => &["usage", "icon"],
            Module::Memory => &["used", "total", "percent", "icon"],
            Module::Temperature => &["celsius", "icon"],
            Module::Network => &["name", "ifname", "ipv4", "down", "up", "icon"],
            Module::Battery => &["percent", "status", "icon"],
            Module::Audio | Module::Mic => &["volume", "icon"],
            Module::Mpris => &["artist", "title", "status", "player"],
            Module::Clock => &[
                "hour", "minute", "second", "day", "month", "year", "weekday", "ampm",
            ],
            Module::Weather => &["temp", "condition", "city", "updated"],
            Module::Keyboard => &["layout"],
            Module::Focus => &["title", "appid"],
            _ => return None,
        })
    }
}

impl fmt::Display for Module {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeparatorStyle {
    Line,
    Space,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChipOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<SeparatorStyle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u64>,
}

impl ChipOptions {
    pub fn is_empty(&self) -> bool {
        *self == ChipOptions::default()
    }
}

fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chip {
    pub id: String,
    pub module: Module,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "ChipOptions::is_empty")]
    pub options: ChipOptions,
}

impl Chip {
    pub fn new(id: impl Into<String>, module: Module) -> Self {
        Self {
            id: id.into(),
            module,
            enabled: true,
            options: ChipOptions::default(),
        }
    }

    /// Effective refresh interval for periodic modules (floor applied).
    pub fn interval_ms(&self) -> Option<u64> {
        let default = self.module.default_interval_ms()?;
        let floor = self.module.interval_floor_ms().unwrap_or(0);
        Some(self.options.interval_ms.unwrap_or(default).max(floor))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Zone {
    Left,
    Center,
    Right,
}

impl Zone {
    pub const ALL: [Zone; 3] = [Zone::Left, Zone::Center, Zone::Right];

    pub fn as_str(self) -> &'static str {
        match self {
            Zone::Left => "left",
            Zone::Center => "center",
            Zone::Right => "right",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarLayout {
    pub left: Vec<Chip>,
    pub center: Vec<Chip>,
    pub right: Vec<Chip>,
}

impl BarLayout {
    pub fn zone(&self, zone: Zone) -> &[Chip] {
        match zone {
            Zone::Left => &self.left,
            Zone::Center => &self.center,
            Zone::Right => &self.right,
        }
    }

    pub fn zone_mut(&mut self, zone: Zone) -> &mut Vec<Chip> {
        match zone {
            Zone::Left => &mut self.left,
            Zone::Center => &mut self.center,
            Zone::Right => &mut self.right,
        }
    }

    pub fn chips(&self) -> impl Iterator<Item = &Chip> {
        self.left.iter().chain(&self.center).chain(&self.right)
    }

    pub fn enabled_chips(&self) -> impl Iterator<Item = &Chip> {
        self.chips().filter(|c| c.enabled)
    }

    /// Build a layout from module lists, giving every chip a stable ID derived
    /// from its initial position: the first chip of a module is called by the
    /// module name, later ones get `-2`, `-3`… in reading order.
    pub fn from_modules(left: &[Module], center: &[Module], right: &[Module]) -> BarLayout {
        let mut seen: std::collections::HashMap<Module, usize> = Default::default();
        let mut make = |list: &[Module]| -> Vec<Chip> {
            list.iter()
                .map(|&m| {
                    let n = seen.entry(m).or_insert(0);
                    *n += 1;
                    let id = if *n == 1 {
                        m.as_str().replace('_', "-")
                    } else {
                        format!("{}-{}", m.as_str().replace('_', "-"), n)
                    };
                    let mut chip = Chip::new(id, m);
                    if m == Module::Separator {
                        chip.options.style = Some(SeparatorStyle::Line);
                    }
                    chip
                })
                .collect()
        };
        let left = make(left);
        let center = make(center);
        let right = make(right);
        BarLayout {
            left,
            center,
            right,
        }
    }

    /// The preset used when no previous layout can be imported.
    pub fn preset() -> BarLayout {
        use Module::*;
        BarLayout::from_modules(
            &[
                Tags, Separator, Settings, Mic, Audio, Separator, Cpu, Memory,
            ],
            &[Tray],
            &[
                Network,
                Temperature,
                Separator,
                Mpris,
                Cava,
                Clock,
                Notifications,
                ControlCenter,
                Power,
            ],
        )
    }

    /// The bar's own Control Center button and notification bell were not
    /// Waybar modules: add them to the right zone (before `power`) when a
    /// layout has neither chip at all. A chip the user disabled is kept.
    pub fn ensure_shell_buttons(&mut self) {
        for m in [Module::Notifications, Module::ControlCenter] {
            if self.chips().any(|c| c.module == m) {
                continue;
            }
            let chip = Chip::new(m.as_str().replace('_', "-"), m);
            let at = self
                .right
                .iter()
                .position(|c| c.module == Module::Power)
                .unwrap_or(self.right.len());
            self.right.insert(at, chip);
        }
    }

    pub fn uses(&self, module: Module) -> bool {
        self.enabled_chips().any(|c| c.module == module)
    }
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

macro_rules! defaults {
    ($($name:ident: $ty:ty = $value:expr;)*) => {
        $(fn $name() -> $ty { $value })*
    };
}

defaults! {
    d_font_size: u32 = 12;
    d_gaps: u32 = 8;
    d_border: u32 = 2;
    d_radius: u32 = 16;
    d_opacity: f64 = 0.94;
    d_true: bool = true;
    d_false: bool = false;
    d_bar_position: String = "top".into();
    d_color_mode: String = "wallpaper".into();
    d_accent: String = "#B9413E".into();
    d_animation_speed: String = "normal".into();
    d_cursor_size: u32 = 24;
    d_zero: u32 = 0;
    d_notification_position: String = "top-right".into();
    d_notification_timeout: u32 = 3;
    d_notification_width: u32 = 300;
    d_idle_lock: u32 = 10;
    d_idle_screen: u32 = 15;
    d_repeat_rate: u32 = 25;
    d_repeat_delay: u32 = 600;
    d_date_format: String = "dmy".into();
    d_schema: u64 = SCHEMA_VERSION;
}

/// `local/settings.json`, schema v2. Field order is the serialization order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "d_schema")]
    pub schema_version: u64,
    #[serde(default = "d_font_size")]
    pub font_size: u32,
    #[serde(default = "d_gaps")]
    pub gaps: u32,
    #[serde(default = "d_border")]
    pub border: u32,
    #[serde(default = "d_radius")]
    pub radius: u32,
    #[serde(default = "d_opacity")]
    pub opacity: f64,
    #[serde(default = "d_true")]
    pub animations: bool,
    #[serde(default = "d_false")]
    pub blur: bool,
    #[serde(default = "d_bar_position")]
    pub bar_position: String,
    #[serde(default = "d_color_mode")]
    pub color_mode: String,
    #[serde(default = "d_accent")]
    pub accent: String,
    #[serde(default = "d_true")]
    pub shadows: bool,
    #[serde(default = "d_animation_speed")]
    pub animation_speed: String,
    #[serde(default = "d_cursor_size")]
    pub cursor_size: u32,
    #[serde(default = "d_true")]
    pub focus_follows_mouse: bool,
    #[serde(default = "d_false")]
    pub natural_scroll: bool,
    #[serde(default = "d_true")]
    pub tap_to_click: bool,
    #[serde(default = "d_zero")]
    pub bar_margin: u32,
    #[serde(default = "d_true")]
    pub show_stats: bool,
    #[serde(default = "d_false")]
    pub show_media: bool,
    #[serde(default = "d_true")]
    pub show_visualizer: bool,
    #[serde(default = "d_true")]
    pub show_tray: bool,
    #[serde(default = "d_true")]
    pub clock_seconds: bool,
    #[serde(default = "d_true")]
    pub clock_24h: bool,
    #[serde(default = "d_notification_position")]
    pub notification_position: String,
    #[serde(default = "d_notification_timeout")]
    pub notification_timeout: u32,
    #[serde(default = "d_notification_width")]
    pub notification_width: u32,
    #[serde(default = "d_true")]
    pub notification_images: bool,
    #[serde(default = "d_false")]
    pub idle_enabled: bool,
    #[serde(default = "d_idle_lock")]
    pub idle_lock_minutes: u32,
    #[serde(default = "d_idle_screen")]
    pub idle_screen_minutes: u32,
    #[serde(default = "d_zero")]
    pub idle_suspend_minutes: u32,
    #[serde(default = "d_repeat_rate")]
    pub repeat_rate: u32,
    #[serde(default = "d_repeat_delay")]
    pub repeat_delay: u32,
    #[serde(default = "d_date_format")]
    pub date_format: String,
    #[serde(default = "d_false")]
    pub enable_mpris: bool,
    #[serde(default = "BarLayout::preset")]
    pub bar_layout: BarLayout,
    /// Unknown fields, kept for the round-trip in their original order.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        serde_json::from_value(Value::Object(Map::new())).expect("defaults deserialize")
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Int,
    Number { min: f64, max: f64 },
    Bool,
    Enum(&'static [&'static str]),
    Hex,
}

const SETTINGS_KEYS: &[(&str, Kind)] = &[
    ("font_size", Kind::Int),
    ("gaps", Kind::Int),
    ("border", Kind::Int),
    ("radius", Kind::Int),
    ("opacity", Kind::Number { min: 0.0, max: 1.0 }),
    ("animations", Kind::Bool),
    ("blur", Kind::Bool),
    ("bar_position", Kind::Enum(&["top", "bottom"])),
    ("color_mode", Kind::Enum(&["fixed", "wallpaper"])),
    ("accent", Kind::Hex),
    ("shadows", Kind::Bool),
    (
        "animation_speed",
        Kind::Enum(&["fast", "normal", "relaxed"]),
    ),
    ("cursor_size", Kind::Int),
    ("focus_follows_mouse", Kind::Bool),
    ("natural_scroll", Kind::Bool),
    ("tap_to_click", Kind::Bool),
    ("bar_margin", Kind::Int),
    ("show_stats", Kind::Bool),
    ("show_media", Kind::Bool),
    ("show_visualizer", Kind::Bool),
    ("show_tray", Kind::Bool),
    ("clock_seconds", Kind::Bool),
    ("clock_24h", Kind::Bool),
    (
        "notification_position",
        Kind::Enum(&["top-right", "top-left", "bottom-left", "bottom-right"]),
    ),
    ("notification_timeout", Kind::Int),
    ("notification_width", Kind::Int),
    ("notification_images", Kind::Bool),
    ("idle_enabled", Kind::Bool),
    ("idle_lock_minutes", Kind::Int),
    ("idle_screen_minutes", Kind::Int),
    ("idle_suspend_minutes", Kind::Int),
    ("repeat_rate", Kind::Int),
    ("repeat_delay", Kind::Int),
    ("date_format", Kind::Enum(&["dmy", "mdy", "ymd"])),
    ("enable_mpris", Kind::Bool),
];

fn check_kind(value: &Value, kind: Kind, pointer: &str, out: &mut Vec<Diagnostic>) {
    match kind {
        Kind::Int => match value.as_u64() {
            Some(n) if n <= u32::MAX as u64 => {}
            Some(_) => out.push(Diagnostic::new(pointer, "integer is too large")),
            None if value.as_i64().is_some() => out.push(Diagnostic::new(pointer, "must be ≥ 0")),
            None => out.push(Diagnostic::new(pointer, "must be an integer")),
        },
        Kind::Number { min, max } => match value.as_f64() {
            Some(n) if n >= min && n <= max => {}
            Some(_) => out.push(Diagnostic::new(
                pointer,
                format!("must be between {min} and {max}"),
            )),
            None => out.push(Diagnostic::new(pointer, "must be a number")),
        },
        Kind::Bool => {
            if !value.is_boolean() {
                out.push(Diagnostic::new(pointer, "must be true or false"));
            }
        }
        Kind::Enum(allowed) => match value.as_str() {
            Some(s) if allowed.contains(&s) => {}
            _ => out.push(Diagnostic::new(
                pointer,
                format!("must be one of: {}", allowed.join(", ")),
            )),
        },
        Kind::Hex => match value.as_str() {
            Some(s)
                if s.len() == 7
                    && s.starts_with('#')
                    && s[1..].chars().all(|c| c.is_ascii_hexdigit()) => {}
            _ => out.push(Diagnostic::new(pointer, "must be a colour like #B9413E")),
        },
    }
}

fn valid_chip_id(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Placeholders of a template: `{name}`; `{{` and `}}` are literal braces.
pub fn template_placeholders(template: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
            }
            '{' => {
                let mut name = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(ch) if ch.is_ascii_lowercase() || ch == '_' => name.push(ch),
                        Some(ch) => {
                            return Err(format!("invalid character {ch:?} in a placeholder"))
                        }
                        None => return Err("unterminated placeholder".into()),
                    }
                }
                if name.is_empty() {
                    return Err("empty placeholder".into());
                }
                out.push(name);
            }
            '}' => return Err("unmatched '}'".into()),
            _ => {}
        }
    }
    Ok(out)
}

/// Expand a template with the values a module provides. Unknown placeholders
/// were rejected at validation time; at runtime they expand to nothing.
pub fn render_template(template: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let mut name = String::new();
                for ch in chars.by_ref() {
                    if ch == '}' {
                        break;
                    }
                    name.push(ch);
                }
                if let Some(v) = lookup(&name) {
                    out.push_str(&v);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn validate_chip(
    value: &Value,
    pointer: &str,
    ids: &mut HashSet<String>,
    out: &mut Vec<Diagnostic>,
) {
    let Some(obj) = value.as_object() else {
        out.push(Diagnostic::new(pointer, "must be an object"));
        return;
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "id" | "module" | "enabled" | "options") {
            out.push(Diagnostic::new(
                format!("{pointer}/{}", pointer_token(key)),
                "unknown chip property",
            ));
        }
    }
    match obj.get("id").and_then(Value::as_str) {
        Some(id) if valid_chip_id(id) => {
            if !ids.insert(id.to_owned()) {
                out.push(Diagnostic::new(
                    format!("{pointer}/id"),
                    format!("duplicate chip id {id:?}; IDs are unique across the three zones"),
                ));
            }
        }
        Some(_) => out.push(Diagnostic::new(
            format!("{pointer}/id"),
            "must match ^[a-z0-9_-]{1,48}$",
        )),
        None => out.push(Diagnostic::new(format!("{pointer}/id"), "required")),
    }
    let module = match obj.get("module") {
        Some(Value::String(name)) => match Module::parse(name) {
            Some(m) => Some(m),
            None => {
                out.push(Diagnostic::new(
                    format!("{pointer}/module"),
                    format!("unknown module {name:?}"),
                ));
                None
            }
        },
        Some(_) => {
            out.push(Diagnostic::new(
                format!("{pointer}/module"),
                "must be a string",
            ));
            None
        }
        None => {
            out.push(Diagnostic::new(format!("{pointer}/module"), "required"));
            None
        }
    };
    if let Some(v) = obj.get("enabled") {
        check_kind(v, Kind::Bool, &format!("{pointer}/enabled"), out);
    }
    let Some(options) = obj.get("options") else {
        return;
    };
    let op = format!("{pointer}/options");
    let Some(options) = options.as_object() else {
        out.push(Diagnostic::new(op, "must be an object"));
        return;
    };
    for (key, v) in options {
        let p = format!("{op}/{}", pointer_token(key));
        match key.as_str() {
            "tooltip" => check_kind(v, Kind::Bool, &p, out),
            "width" => match v.as_u64() {
                Some(1..=512) => {}
                _ => out.push(Diagnostic::new(p, "must be an integer between 1 and 512")),
            },
            "format" => match v.as_str() {
                Some(s) if s.chars().count() <= 120 => {
                    if let Some(m) = module {
                        match (m.placeholders(), template_placeholders(s)) {
                            (None, _) => out
                                .push(Diagnostic::new(p, format!("module {m} has no text format"))),
                            (Some(_), Err(e)) => out.push(Diagnostic::new(p, e)),
                            (Some(allowed), Ok(names)) => {
                                for name in names {
                                    if !allowed.contains(&name.as_str()) {
                                        out.push(Diagnostic::new(
                                            p.clone(),
                                            format!(
                                                "unknown placeholder {{{name}}} for {m}; allowed: {}",
                                                allowed.join(", ")
                                            ),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                Some(_) => out.push(Diagnostic::new(p, "at most 120 characters")),
                None => out.push(Diagnostic::new(p, "must be a string")),
            },
            "style" => {
                check_kind(v, Kind::Enum(&["line", "space"]), &p, out);
                if module.is_some_and(|m| m != Module::Separator) {
                    out.push(Diagnostic::new(p, "only separators have a style"));
                }
            }
            "interval_ms" => match v.as_u64() {
                Some(n) if (50..=86_400_000).contains(&n) => {
                    if let Some(m) = module {
                        match m.interval_floor_ms() {
                            None => out.push(Diagnostic::new(
                                p,
                                format!("module {m} is event driven and has no interval"),
                            )),
                            Some(floor) if n < floor => out.push(Diagnostic::new(
                                p,
                                format!("the minimum for {m} is {floor} ms"),
                            )),
                            Some(_) => {}
                        }
                    }
                }
                _ => out.push(Diagnostic::new(
                    p,
                    "must be an integer between 50 and 86400000",
                )),
            },
            _ => out.push(Diagnostic::new(p, "unknown option")),
        }
    }
}

fn validate_layout(value: &Value, out: &mut Vec<Diagnostic>) {
    let Some(obj) = value.as_object() else {
        out.push(Diagnostic::new("/bar_layout", "must be an object"));
        return;
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "left" | "center" | "right") {
            out.push(Diagnostic::new(
                format!("/bar_layout/{}", pointer_token(key)),
                "unknown zone",
            ));
        }
    }
    let mut ids = HashSet::new();
    for zone in Zone::ALL {
        let p = format!("/bar_layout/{}", zone.as_str());
        match obj.get(zone.as_str()) {
            None => out.push(Diagnostic::new(p, "required")),
            Some(Value::Array(items)) => {
                if items.len() > MAX_CHIPS_PER_ZONE {
                    out.push(Diagnostic::new(
                        p.clone(),
                        format!("at most {MAX_CHIPS_PER_ZONE} chips"),
                    ));
                }
                for (i, item) in items.iter().enumerate() {
                    validate_chip(item, &format!("{p}/{i}"), &mut ids, out);
                }
            }
            Some(_) => out.push(Diagnostic::new(p, "must be an array")),
        }
    }
}

/// How a settings document was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// v1: no schema version; defaults applied while reading.
    Legacy,
    Current,
    /// Written by a newer Victoria: usable, but never written back.
    Future(u64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Loaded<T> {
    pub value: T,
    pub origin: Origin,
}

impl<T> Loaded<T> {
    pub fn read_only(&self) -> bool {
        matches!(self.origin, Origin::Future(_))
    }
}

fn schema_origin(obj: &Map<String, Value>, out: &mut Vec<Diagnostic>) -> Origin {
    match obj.get("schema_version") {
        None => Origin::Legacy,
        Some(v) => match v.as_u64() {
            Some(1) => Origin::Legacy,
            Some(SCHEMA_VERSION) => Origin::Current,
            Some(n) if n > SCHEMA_VERSION => Origin::Future(n),
            _ => {
                out.push(Diagnostic::new("/schema_version", "must be 2"));
                Origin::Current
            }
        },
    }
}

/// Validate a settings document (v1 or v2) without building it.
pub fn validate_settings(value: &Value) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let Some(obj) = value.as_object() else {
        out.push(Diagnostic::new("", "settings must be a JSON object"));
        return out;
    };
    let origin = schema_origin(obj, &mut out);
    for &(key, kind) in SETTINGS_KEYS {
        if let Some(v) = obj.get(key) {
            check_kind(v, kind, &format!("/{key}"), &mut out);
        }
    }
    match obj.get("bar_layout") {
        Some(layout) => validate_layout(layout, &mut out),
        None if origin == Origin::Current => {
            out.push(Diagnostic::new("/bar_layout", "required"));
        }
        None => {}
    }
    out
}

impl Settings {
    /// Read settings from a parsed document. v1 gets the defaults here.
    pub fn from_value(value: &Value) -> Result<Loaded<Settings>, Vec<Diagnostic>> {
        let diagnostics = validate_settings(value);
        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }
        let obj = value.as_object().expect("validated object");
        let origin = schema_origin(obj, &mut Vec::new());
        let mut settings: Settings = serde_json::from_value(value.clone())
            .map_err(|e| vec![Diagnostic::new("", e.to_string())])?;
        if origin == Origin::Legacy {
            settings.schema_version = SCHEMA_VERSION;
            if !obj.contains_key("enable_mpris") {
                settings.enable_mpris = settings.show_media;
            }
            if !obj.contains_key("bar_layout") {
                let snapshot = settings.clone();
                settings.bar_layout = BarLayout::preset();
                apply_visibility(&mut settings.bar_layout, &snapshot);
            }
        }
        Ok(Loaded {
            value: settings,
            origin,
        })
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Loaded<Settings>, LoadError> {
        let value = parse_json(bytes)?;
        Settings::from_value(&value).map_err(LoadError::Invalid)
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("settings serialize")
    }

    /// Canonical bytes: pretty JSON with a trailing newline.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(self).expect("settings serialize");
        bytes.push(b'\n');
        bytes
    }

    /// MPRIS is effective only with the global key on and a visible chip or an
    /// interested panel (checked by the daemon).
    pub fn mpris_allowed(&self) -> bool {
        self.enable_mpris
    }
}

/// `show_*` switches of v1 applied to a layout: disabled chips keep their
/// position and options.
pub fn apply_visibility(layout: &mut BarLayout, settings: &Settings) {
    for zone in Zone::ALL {
        for chip in layout.zone_mut(zone) {
            let visible = match chip.module {
                Module::Cpu | Module::Memory | Module::Temperature => settings.show_stats,
                Module::Mpris => settings.show_media && settings.enable_mpris,
                Module::Cava => settings.show_visualizer,
                Module::Tray => settings.show_tray,
                _ => true,
            };
            if !visible {
                chip.enabled = false;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Quick settings
// ---------------------------------------------------------------------------

defaults! {
    d_night_temp: u32 = 3800;
    d_night_mode: String = "always".into();
    d_night_start: String = "20:00".into();
    d_night_end: String = "07:00".into();
    d_wall_interval: u32 = 30;
    d_empty: String = String::new();
}

/// `~/.local/state/victoria/quick.json`, schema v2. Keys keep their legacy
/// camelCase names so the Python tools keep reading them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Quick {
    #[serde(default = "d_schema")]
    pub schema_version: u64,
    #[serde(rename = "nightLight", default = "d_false")]
    pub night_light: bool,
    #[serde(rename = "nightTemp", default = "d_night_temp")]
    pub night_temp: u32,
    #[serde(default = "d_true")]
    pub dnd: bool,
    #[serde(rename = "nightMode", default = "d_night_mode")]
    pub night_mode: String,
    #[serde(rename = "nightStart", default = "d_night_start")]
    pub night_start: String,
    #[serde(rename = "nightEnd", default = "d_night_end")]
    pub night_end: String,
    #[serde(rename = "wallRotate", default = "d_false")]
    pub wall_rotate: bool,
    #[serde(rename = "wallInterval", default = "d_wall_interval")]
    pub wall_interval: u32,
    #[serde(rename = "weatherOn", default = "d_false")]
    pub weather_on: bool,
    #[serde(rename = "weatherCity", default = "d_empty")]
    pub weather_city: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Quick {
    fn default() -> Self {
        serde_json::from_value(Value::Object(Map::new())).expect("defaults deserialize")
    }
}

fn valid_hhmm(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 5
        && b[2] == b':'
        && b[..2].iter().chain(&b[3..]).all(u8::is_ascii_digit)
        && (b[0] - b'0') * 10 + (b[1] - b'0') < 24
        && b[3] - b'0' < 6
}

/// Keys `quick.set` may change and how each is validated.
pub const QUICK_KEYS: &[&str] = &[
    "caffeine",
    "nightLight",
    "nightTemp",
    "dnd",
    "nightMode",
    "nightStart",
    "nightEnd",
    "wallRotate",
    "wallInterval",
    "weatherOn",
    "weatherCity",
];

fn validate_quick_key(key: &str, v: &Value, out: &mut Vec<Diagnostic>) {
    let p = format!("/{}", pointer_token(key));
    match key {
        "caffeine" | "nightLight" | "dnd" | "wallRotate" | "weatherOn" => {
            check_kind(v, Kind::Bool, &p, out)
        }
        "nightTemp" => match v.as_u64() {
            Some(1000..=10000) => {}
            _ => out.push(Diagnostic::new(
                p,
                "must be an integer between 1000 and 10000",
            )),
        },
        "nightMode" => {
            if !v.is_string() {
                out.push(Diagnostic::new(p, "must be a string"));
            }
        }
        "nightStart" | "nightEnd" => match v.as_str() {
            Some(s) if valid_hhmm(s) => {}
            _ => out.push(Diagnostic::new(p, "must be a time like 20:00")),
        },
        "wallInterval" => match v.as_u64() {
            Some(n) if n >= 1 && n <= u32::MAX as u64 => {}
            _ => out.push(Diagnostic::new(p, "must be an integer ≥ 1")),
        },
        "weatherCity" => match v.as_str() {
            Some(s) if s.chars().count() <= 100 => {}
            _ => out.push(Diagnostic::new(
                p,
                "must be a string of at most 100 characters",
            )),
        },
        _ => {}
    }
}

/// Validate a quick-settings document. `strict` applies the v2 rule that
/// weather needs a city; v1 documents are fixed by the migration instead.
pub fn validate_quick(value: &Value, strict: bool) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let Some(obj) = value.as_object() else {
        out.push(Diagnostic::new("", "quick settings must be a JSON object"));
        return out;
    };
    let origin = schema_origin(obj, &mut out);
    for key in QUICK_KEYS {
        if let Some(v) = obj.get(*key) {
            validate_quick_key(key, v, &mut out);
        }
    }
    if strict && origin == Origin::Current && obj.get("weatherOn") == Some(&Value::Bool(true)) {
        let city = obj.get("weatherCity").and_then(Value::as_str).unwrap_or("");
        if city.trim().is_empty() {
            out.push(Diagnostic::new(
                "/weatherCity",
                "weather needs a city; turn weather off or choose a city",
            ));
        }
    }
    out
}

impl Quick {
    pub fn from_value(value: &Value) -> Result<Loaded<Quick>, Vec<Diagnostic>> {
        let diagnostics = validate_quick(value, true);
        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }
        let obj = value.as_object().expect("validated object");
        let origin = schema_origin(obj, &mut Vec::new());
        let mut quick: Quick = serde_json::from_value(value.clone())
            .map_err(|e| vec![Diagnostic::new("", e.to_string())])?;
        if origin == Origin::Legacy {
            quick.schema_version = SCHEMA_VERSION;
            quick.normalize_weather();
        }
        Ok(Loaded {
            value: quick,
            origin,
        })
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Loaded<Quick>, LoadError> {
        let value = parse_json(bytes)?;
        Quick::from_value(&value).map_err(LoadError::Invalid)
    }

    /// Weather without a city never runs (BUG-19): no DNS, no timer.
    pub fn normalize_weather(&mut self) -> bool {
        if self.weather_on && self.weather_city.trim().is_empty() {
            self.weather_on = false;
            return true;
        }
        false
    }

    pub fn weather_active(&self) -> bool {
        self.weather_on && !self.weather_city.trim().is_empty()
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("quick serialize")
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(self).expect("quick serialize");
        bytes.push(b'\n');
        bytes
    }

    /// `quick.set(key, value)`: validated, then applied.
    pub fn set(&mut self, key: &str, value: &Value) -> Result<(), Vec<Diagnostic>> {
        if !QUICK_KEYS.contains(&key) {
            return Err(vec![Diagnostic::new(
                format!("/{}", pointer_token(key)),
                "unknown quick setting",
            )]);
        }
        let mut doc = self.to_value();
        doc[key] = value.clone();
        let loaded = Quick::from_value(&doc)?;
        *self = loaded.value;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Migration v1 → v2
// ---------------------------------------------------------------------------

/// Module lists of the previous Waybar configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WaybarLayout {
    pub left: Vec<String>,
    pub center: Vec<String>,
    pub right: Vec<String>,
}

/// Remove `//` and `/* */` comments and trailing commas outside strings.
pub fn strip_jsonc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = '\0';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    if n == '\n' {
                        out.push('\n');
                    }
                    prev = n;
                }
            }
            _ => out.push(c),
        }
    }
    // Trailing commas: ",   ]" / ",  }".
    let mut cleaned = String::with_capacity(out.len());
    let bytes: Vec<char> = out.chars().collect();
    let mut in_string = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            cleaned.push(c);
            if c == '\\' && i + 1 < bytes.len() {
                cleaned.push(bytes[i + 1]);
                i += 1;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            cleaned.push(c);
        } else if c == ',' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_whitespace() {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == ']' || bytes[j] == '}') {
                // drop the comma
            } else {
                cleaned.push(c);
            }
        } else {
            cleaned.push(c);
        }
        i += 1;
    }
    cleaned
}

impl WaybarLayout {
    /// Read `modules-left/center/right` of a Waybar config (JSONC; an array
    /// of bars uses the first one).
    pub fn parse(text: &str) -> Option<WaybarLayout> {
        let value: Value = serde_json::from_str(&strip_jsonc(text)).ok()?;
        let bar = match &value {
            Value::Array(list) => list.first()?.clone(),
            other => other.clone(),
        };
        let list = |key: &str| -> Vec<String> {
            bar.get(key)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let layout = WaybarLayout {
            left: list("modules-left"),
            center: list("modules-center"),
            right: list("modules-right"),
        };
        if layout.left.is_empty() && layout.center.is_empty() && layout.right.is_empty() {
            None
        } else {
            Some(layout)
        }
    }
}

/// Map a Waybar module name to a catalogue module.
pub fn map_waybar_module(name: &str) -> Option<Module> {
    let mapped = match name {
        "mango/workspaces" | "mango/tags" => Module::Tags,
        "pulseaudio#mic" => Module::Mic,
        "pulseaudio#audio" | "pulseaudio" | "wireplumber" => Module::Audio,
        "custom/cava_mviz" | "cava" => Module::Cava,
        "custom/sep" => Module::Separator,
        "custom/power" => Module::Power,
        "custom/control-center" => Module::ControlCenter,
        "custom/victoria-settings" => Module::Settings,
        "mango/keyboard" | "keyboard-state" => Module::Keyboard,
        "mango/window" => Module::Focus,
        other => {
            let base = other.split('#').next().unwrap_or(other);
            return Module::parse(base);
        }
    };
    Some(mapped)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Migration {
    pub settings: Settings,
    pub quick: Quick,
    /// Waybar modules that have no equivalent; the original layout is kept.
    pub incompatible: Vec<String>,
    pub diagnostics: Vec<String>,
    /// Nothing changed: the documents were already v2.
    pub unchanged: bool,
}

/// Deterministic migration. `fresh_install` decides the MPRIS default when
/// neither `enable_mpris` nor a v1 file exists.
pub fn migrate(
    settings_doc: Option<&Value>,
    quick_doc: Option<&Value>,
    waybar: Option<&WaybarLayout>,
    fresh_install: bool,
) -> Result<Migration, Vec<Diagnostic>> {
    let mut diagnostics = Vec::new();
    let mut incompatible = Vec::new();
    let empty = Value::Object(Map::new());
    let sdoc = settings_doc.unwrap_or(&empty);
    let qdoc = quick_doc.unwrap_or(&empty);
    let sobj = sdoc.as_object();
    let settings_was_v2 = sobj
        .and_then(|o| o.get("schema_version"))
        .and_then(Value::as_u64)
        == Some(SCHEMA_VERSION);
    let quick_was_v2 = qdoc
        .as_object()
        .and_then(|o| o.get("schema_version"))
        .and_then(Value::as_u64)
        == Some(SCHEMA_VERSION);

    let mut settings = if settings_was_v2 {
        Settings::from_value(sdoc)?.value
    } else {
        let errors = validate_settings(sdoc);
        if !errors.is_empty() {
            return Err(errors);
        }
        let mut s: Settings = serde_json::from_value(sdoc.clone())
            .map_err(|e| vec![Diagnostic::new("", e.to_string())])?;
        s.schema_version = SCHEMA_VERSION;
        let explicit_mpris = sobj.is_some_and(|o| o.contains_key("enable_mpris"));
        if !explicit_mpris {
            s.enable_mpris = if settings_doc.is_none() && fresh_install {
                false
            } else {
                s.show_media
            };
        }
        let has_layout = sobj.is_some_and(|o| o.contains_key("bar_layout"));
        if !has_layout {
            s.bar_layout = match waybar {
                Some(w) => {
                    let mut lists: [Vec<Module>; 3] = Default::default();
                    for (slot, names) in lists.iter_mut().zip([&w.left, &w.center, &w.right]) {
                        for name in names {
                            match map_waybar_module(name) {
                                Some(m) => slot.push(m),
                                None => incompatible.push(name.clone()),
                            }
                        }
                    }
                    if lists.iter().all(Vec::is_empty) {
                        diagnostics.push(
                            "no Waybar module could be mapped; the preset layout is used".into(),
                        );
                        BarLayout::preset()
                    } else {
                        let mut l = BarLayout::from_modules(&lists[0], &lists[1], &lists[2]);
                        l.ensure_shell_buttons();
                        l
                    }
                }
                None => BarLayout::preset(),
            };
            let snapshot = s.clone();
            apply_visibility(&mut s.bar_layout, &snapshot);
        }
        if !incompatible.is_empty() {
            diagnostics.push(format!(
                "custom Waybar modules without an equivalent (kept only in the original Waybar layout): {}",
                incompatible.join(", ")
            ));
        }
        s
    };

    let mut quick = if quick_was_v2 {
        Quick::from_value(qdoc)?.value
    } else {
        let errors = validate_quick(qdoc, false);
        if !errors.is_empty() {
            return Err(errors);
        }
        let mut q: Quick = serde_json::from_value(qdoc.clone())
            .map_err(|e| vec![Diagnostic::new("", e.to_string())])?;
        q.schema_version = SCHEMA_VERSION;
        q
    };
    if quick.normalize_weather() {
        diagnostics
            .push("weather was on without a city; it is now off (no network request)".into());
    }
    // Validate the result exactly as the reader will.
    let final_errors = validate_settings(&settings.to_value());
    if !final_errors.is_empty() {
        return Err(final_errors);
    }
    settings.schema_version = SCHEMA_VERSION;
    Ok(Migration {
        settings,
        quick,
        incompatible,
        diagnostics,
        unchanged: settings_was_v2 && quick_was_v2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const JULIA_V1: &str = include_str!("../../../fixtures/settings-v1.json");
    const JULIA_QUICK_V1: &str = include_str!("../../../fixtures/quick-v1.json");

    fn julia() -> (Value, Value) {
        (
            serde_json::from_str(JULIA_V1).unwrap(),
            serde_json::from_str(JULIA_QUICK_V1).unwrap(),
        )
    }

    #[test]
    fn defaults_match_schema() {
        let s = Settings::default();
        assert_eq!(s.font_size, 12);
        assert_eq!(s.opacity, 0.94);
        assert_eq!(s.accent, "#B9413E");
        assert!(!s.enable_mpris);
        assert_eq!(s.bar_layout, BarLayout::preset());
        let q = Quick::default();
        assert_eq!(q.night_temp, 3800);
        assert!(q.dnd);
    }

    #[test]
    fn julia_migration_keeps_her_choices() {
        let (s, q) = julia();
        let m = migrate(Some(&s), Some(&q), None, false).unwrap();
        let st = &m.settings;
        assert_eq!(st.schema_version, 2);
        assert!(st.enable_mpris, "show_media=true becomes enable_mpris");
        assert!(st.bar_layout.uses(Module::Mpris));
        assert!(st.bar_layout.uses(Module::Cava));
        assert!(st.bar_layout.uses(Module::Tray));
        assert!(st.clock_24h && st.clock_seconds);
        assert_eq!(st.radius, 16);
        assert_eq!(st.opacity, 0.94);
        assert_eq!(st.cursor_size, 24);
        assert!(!st.idle_enabled);
        assert_eq!(st.notification_timeout, 3);
        assert!(m.quick.dnd);
        assert!(!m.quick.weather_on, "weather without a city is turned off");
        assert_eq!(m.quick.night_temp, 3800);
        assert_eq!(m.quick.night_start, "20:00");
        assert_eq!(m.quick.night_end, "07:00");
        assert!(!m.unchanged);
        assert!(m.diagnostics.iter().any(|d| d.contains("weather")));
    }

    #[test]
    fn migration_is_idempotent_byte_for_byte() {
        let (s, q) = julia();
        let first = migrate(Some(&s), Some(&q), None, false).unwrap();
        let bytes_s = first.settings.to_bytes();
        let bytes_q = first.quick.to_bytes();
        let s2: Value = serde_json::from_slice(&bytes_s).unwrap();
        let q2: Value = serde_json::from_slice(&bytes_q).unwrap();
        let second = migrate(Some(&s2), Some(&q2), None, false).unwrap();
        assert!(second.unchanged);
        assert_eq!(second.settings.to_bytes(), bytes_s);
        assert_eq!(second.quick.to_bytes(), bytes_q);
    }

    #[test]
    fn preset_layout_and_stable_ids() {
        let layout = BarLayout::preset();
        let ids: Vec<&str> = layout.chips().map(|c| c.id.as_str()).collect();
        assert_eq!(&ids[..3], &["tags", "separator", "settings"]);
        assert!(ids.contains(&"separator-2") && ids.contains(&"separator-3"));
        assert!(ids.contains(&"control-center"));
        assert_eq!(layout.center.len(), 1);
        assert!(validate_settings(&Settings::default().to_value()).is_empty());
    }

    #[test]
    fn visibility_switches_disable_without_removing() {
        let doc = json!({"show_stats": false, "show_tray": false, "show_media": false, "show_visualizer": false});
        let m = migrate(Some(&doc), None, None, false).unwrap();
        let layout = &m.settings.bar_layout;
        for module in [
            Module::Cpu,
            Module::Memory,
            Module::Temperature,
            Module::Tray,
            Module::Mpris,
            Module::Cava,
        ] {
            let chips: Vec<_> = layout.chips().filter(|c| c.module == module).collect();
            assert!(!chips.is_empty(), "{module} keeps its position");
            assert!(chips.iter().all(|c| !c.enabled), "{module} disabled");
        }
        assert!(!m.settings.enable_mpris);
    }

    #[test]
    fn enable_mpris_explicit_wins_and_fresh_install_is_off() {
        let doc = json!({"show_media": true, "enable_mpris": false});
        assert!(
            !migrate(Some(&doc), None, None, false)
                .unwrap()
                .settings
                .enable_mpris
        );
        assert!(
            !migrate(None, None, None, true)
                .unwrap()
                .settings
                .enable_mpris
        );
    }

    #[test]
    fn waybar_layout_is_imported_and_unknown_modules_listed() {
        let text = r#"// comment
        {
          "modules-left": ["mango/workspaces", "custom/sep", "custom/victoria-settings", "pulseaudio#mic", "pulseaudio#audio",],
          /* block */ "modules-center": ["tray"],
          "modules-right": ["network", "custom/weird", "custom/cava_mviz", "clock", "custom/control-center", "custom/power"]
        }"#;
        let w = WaybarLayout::parse(text).unwrap();
        let m = migrate(Some(&json!({})), None, Some(&w), false).unwrap();
        let mods: Vec<Module> = m
            .settings
            .bar_layout
            .left
            .iter()
            .map(|c| c.module)
            .collect();
        assert_eq!(
            mods,
            vec![
                Module::Tags,
                Module::Separator,
                Module::Settings,
                Module::Mic,
                Module::Audio
            ]
        );
        assert_eq!(m.incompatible, vec!["custom/weird".to_string()]);
        assert!(m
            .settings
            .bar_layout
            .right
            .iter()
            .any(|c| c.module == Module::ControlCenter));
    }

    #[test]
    fn unknown_fields_round_trip_in_order() {
        let doc = json!({"schema_version": 2, "bar_layout": {"left": [], "center": [], "right": []},
                         "zz_future": {"a": 1}, "aa_other": [1, 2]});
        let s = Settings::from_value(&doc).unwrap().value;
        let v = s.to_value();
        assert_eq!(v["zz_future"], json!({"a": 1}));
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        let zz = keys.iter().position(|k| *k == "zz_future").unwrap();
        let aa = keys.iter().position(|k| *k == "aa_other").unwrap();
        assert!(zz < aa, "original order of unknown fields is kept");
    }

    #[test]
    fn validation_reports_json_pointers() {
        let doc = json!({
            "schema_version": 2, "opacity": 1.5, "accent": "red", "bar_position": "left",
            "bar_layout": {"left": [
                {"id": "cpu", "module": "cpu", "options": {"interval_ms": 200}},
                {"id": "cpu", "module": "clock", "options": {"format": "{hour}:{nope}"}},
                {"id": "Bad Id", "module": "tags", "options": {"interval_ms": 1000}},
                {"id": "sep", "module": "separator", "options": {"style": "dots", "width": 0}},
                {"id": "x", "module": "audio", "options": {"style": "line"}}
            ], "center": [], "right": []}
        });
        let errs = validate_settings(&doc);
        let pointers: Vec<&str> = errs.iter().map(|d| d.pointer.as_str()).collect();
        for p in [
            "/opacity",
            "/accent",
            "/bar_position",
            "/bar_layout/left/0/options/interval_ms",
            "/bar_layout/left/1/id",
            "/bar_layout/left/1/options/format",
            "/bar_layout/left/2/id",
            "/bar_layout/left/2/options/interval_ms",
            "/bar_layout/left/3/options/style",
            "/bar_layout/left/3/options/width",
            "/bar_layout/left/4/options/style",
        ] {
            assert!(pointers.contains(&p), "missing {p} in {pointers:?}");
        }
    }

    #[test]
    fn malformed_file_reports_line() {
        let err = Settings::from_slice(b"{\n  \"gaps\": 8,\n  oops\n}").unwrap_err();
        match err {
            LoadError::Syntax { line, .. } => assert_eq!(line, 3),
            other => panic!("unexpected {other:?}"),
        }
        let big = vec![b' '; MAX_JSON_BYTES + 1];
        assert!(matches!(
            Settings::from_slice(&big),
            Err(LoadError::TooLarge(_))
        ));
    }

    #[test]
    fn future_schema_opens_read_only() {
        let doc = json!({"schema_version": 3, "bar_layout": {"left": [], "center": [], "right": []}, "new_key": true});
        let loaded = Settings::from_value(&doc).unwrap();
        assert!(loaded.read_only());
    }

    #[test]
    fn quick_set_validates() {
        let mut q = Quick::default();
        q.set("dnd", &json!(false)).unwrap();
        assert!(!q.dnd);
        assert!(q.set("nightTemp", &json!(50)).is_err());
        assert!(q.set("nightStart", &json!("24:00")).is_err());
        assert!(q.set("weatherOn", &json!(true)).is_err(), "no city yet");
        q.set("weatherCity", &json!("Recife")).unwrap();
        q.set("weatherOn", &json!(true)).unwrap();
        assert!(q.weather_active());
        assert!(q.set("rm -rf", &json!(1)).is_err());
    }

    #[test]
    fn templates() {
        assert_eq!(
            template_placeholders("{hour}:{minute} {{x}}").unwrap(),
            vec!["hour", "minute"]
        );
        assert!(template_placeholders("{unterminated").is_err());
        let out = render_template("{a}-{{b}}", |k| (k == "a").then(|| "1".to_string()));
        assert_eq!(out, "1-{b}");
    }

    #[test]
    fn interval_floor_applies() {
        let mut chip = Chip::new("cpu", Module::Cpu);
        assert_eq!(chip.interval_ms(), Some(2000));
        chip.options.interval_ms = Some(100);
        assert_eq!(chip.interval_ms(), Some(1000));
        assert_eq!(Chip::new("t", Module::Tags).interval_ms(), None);
    }

    #[test]
    fn schemas_match_the_readers() {
        let settings: Value =
            serde_json::from_str(include_str!("../../../schemas/settings-v2.json")).unwrap();
        let mut props: Vec<&str> = settings["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut keys: Vec<&str> = SETTINGS_KEYS.iter().map(|(k, _)| *k).collect();
        keys.push("bar_layout");
        keys.push("schema_version");
        props.sort_unstable();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(props, keys);
        let quick: Value =
            serde_json::from_str(include_str!("../../../schemas/quick-v2.json")).unwrap();
        let mut qprops: Vec<&str> = quick["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut qkeys: Vec<&str> = QUICK_KEYS.to_vec();
        qkeys.push("schema_version");
        qprops.sort_unstable();
        qkeys.sort_unstable();
        qkeys.dedup();
        assert_eq!(qprops, qkeys);
        // The module catalogue of the schema is the Module enum.
        let text = include_str!("../../../schemas/settings-v2.json");
        for m in Module::ALL {
            assert!(
                text.contains(&format!("\"{}\"", m.as_str())),
                "{}",
                m.as_str()
            );
        }
    }
}

//! IPC protocol v1: NDJSON over `AF_UNIX`/`SOCK_STREAM`.
//!
//! Every line is one UTF-8 JSON object terminated by LF, at most 64 KiB.
//! The first request of a connection must be `hello`. Requests carry a
//! positive integer `id`, unique per connection; responses echo it. Events
//! carry the topic, a per-daemon sequence number and the daemon epoch.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const PROTOCOL_VERSION: u64 = 1;
pub const MAX_LINE: usize = 64 * 1024;
pub const MAX_PENDING: usize = 32;
pub const EVENT_QUEUE: usize = 128;
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Invalid,
    Unsupported,
    Busy,
    Conflict,
    Unavailable,
    Denied,
    Timeout,
    TooLarge,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Invalid => "invalid",
            ErrorCode::Unsupported => "unsupported",
            ErrorCode::Busy => "busy",
            ErrorCode::Conflict => "conflict",
            ErrorCode::Unavailable => "unavailable",
            ErrorCode::Denied => "denied",
            ErrorCode::Timeout => "timeout",
            ErrorCode::TooLarge => "too_large",
        }
    }

    /// `victoria-ctl` exit status for this error.
    ///
    /// 2 invalid usage, 3 not implemented by this backend (the dispatcher then
    /// runs the legacy implementation, exactly as when no daemon answers),
    /// 4 conflict/busy, 5 resource unavailable.
    pub fn exit_code(self) -> i32 {
        match self {
            ErrorCode::Invalid | ErrorCode::TooLarge => 2,
            ErrorCode::Unsupported => 3,
            ErrorCode::Conflict | ErrorCode::Busy => 4,
            ErrorCode::Unavailable | ErrorCode::Denied | ErrorCode::Timeout => 5,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ErrorBody {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            extra: Map::new(),
        }
    }

    pub fn with(mut self, key: &str, value: Value) -> Self {
        self.extra.insert(key.to_owned(), value);
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Invalid, message)
    }
}

impl fmt::Display for ErrorBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub v: u64,
    pub id: u64,
    pub op: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub v: u64,
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, error: ErrorBody) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            ok: false,
            result: None,
            error: Some(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub v: u64,
    pub event: String,
    pub seq: u64,
    pub epoch: String,
    #[serde(default)]
    pub data: Value,
}

/// Serialize one message as an NDJSON line.
pub fn to_line<T: Serialize>(message: &T) -> Vec<u8> {
    let mut line = serde_json::to_vec(message).expect("message serializes");
    line.push(b'\n');
    line
}

// ---------------------------------------------------------------------------
// Topics and typed operations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    Bar,
    Monitors,
    Clients,
    Audio,
    Notifications,
    Tray,
    Media,
    Quick,
    Config,
    Capture,
    Session,
    Weather,
}

impl Topic {
    pub const ALL: [Topic; 12] = [
        Topic::Bar,
        Topic::Monitors,
        Topic::Clients,
        Topic::Audio,
        Topic::Notifications,
        Topic::Tray,
        Topic::Media,
        Topic::Quick,
        Topic::Config,
        Topic::Capture,
        Topic::Session,
        Topic::Weather,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Topic::Bar => "bar",
            Topic::Monitors => "monitors",
            Topic::Clients => "clients",
            Topic::Audio => "audio",
            Topic::Notifications => "notifications",
            Topic::Tray => "tray",
            Topic::Media => "media",
            Topic::Quick => "quick",
            Topic::Config => "config",
            Topic::Capture => "capture",
            Topic::Session => "session",
            Topic::Weather => "weather",
        }
    }

    pub fn parse(s: &str) -> Option<Topic> {
        Topic::ALL.iter().copied().find(|t| t.as_str() == s)
    }

    /// Topics whose events replace each other (only the latest matters).
    pub fn coalesces(self) -> bool {
        matches!(
            self,
            Topic::Bar
                | Topic::Monitors
                | Topic::Clients
                | Topic::Audio
                | Topic::Media
                | Topic::Tray
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PanelKind {
    Control,
    Mixer,
    Calendar,
    Tray,
    Media,
    Launcher,
    Clipboard,
    Wallpaper,
    Settings,
}

impl PanelKind {
    pub const ALL: [PanelKind; 9] = [
        PanelKind::Control,
        PanelKind::Mixer,
        PanelKind::Calendar,
        PanelKind::Tray,
        PanelKind::Media,
        PanelKind::Launcher,
        PanelKind::Clipboard,
        PanelKind::Wallpaper,
        PanelKind::Settings,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            PanelKind::Control => "control",
            PanelKind::Mixer => "mixer",
            PanelKind::Calendar => "calendar",
            PanelKind::Tray => "tray",
            PanelKind::Media => "media",
            PanelKind::Launcher => "launcher",
            PanelKind::Clipboard => "clipboard",
            PanelKind::Wallpaper => "wallpaper",
            PanelKind::Settings => "settings",
        }
    }

    pub fn parse(s: &str) -> Option<PanelKind> {
        PanelKind::ALL.iter().copied().find(|k| k.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    Lock,
    LogoutConfirm,
    Suspend,
    ScreenOff,
    ScreenOn,
    IdleRestart,
}

impl SessionAction {
    pub fn parse(s: &str) -> Option<SessionAction> {
        Some(match s {
            "lock" => SessionAction::Lock,
            "logout-confirm" => SessionAction::LogoutConfirm,
            "suspend" => SessionAction::Suspend,
            "screen-off" => SessionAction::ScreenOff,
            "screen-on" => SessionAction::ScreenOn,
            "idle-restart" => SessionAction::IdleRestart,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SessionAction::Lock => "lock",
            SessionAction::LogoutConfirm => "logout-confirm",
            SessionAction::Suspend => "suspend",
            SessionAction::ScreenOff => "screen-off",
            SessionAction::ScreenOn => "screen-on",
            SessionAction::IdleRestart => "idle-restart",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTarget {
    Sink,
    Source,
    SinkInput,
    SourceOutput,
}

impl AudioTarget {
    pub fn parse(s: &str) -> Option<AudioTarget> {
        Some(match s {
            "sink" => AudioTarget::Sink,
            "source" => AudioTarget::Source,
            "sink-input" => AudioTarget::SinkInput,
            "source-output" => AudioTarget::SourceOutput,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            AudioTarget::Sink => "sink",
            AudioTarget::Source => "source",
            AudioTarget::SinkInput => "sink-input",
            AudioTarget::SourceOutput => "source-output",
        }
    }
}

/// A Pulse object: its index, or the current default sink/source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioId {
    Default,
    Index(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaAction {
    PlayPause,
    Play,
    Pause,
    Next,
    Previous,
}

impl MediaAction {
    pub fn parse(s: &str) -> Option<MediaAction> {
        Some(match s {
            "play-pause" | "play_pause" | "toggle" => MediaAction::PlayPause,
            "play" => MediaAction::Play,
            "pause" => MediaAction::Pause,
            "next" => MediaAction::Next,
            "previous" => MediaAction::Previous,
            _ => return None,
        })
    }

    pub fn dbus_method(self) -> &'static str {
        match self {
            MediaAction::PlayPause => "PlayPause",
            MediaAction::Play => "Play",
            MediaAction::Pause => "Pause",
            MediaAction::Next => "Next",
            MediaAction::Previous => "Previous",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagAction {
    View,
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsdKind {
    Volume,
    Mic,
    Brightness,
    Layout,
}

impl OsdKind {
    pub fn parse(s: &str) -> Option<OsdKind> {
        Some(match s {
            "volume" => OsdKind::Volume,
            "mic" => OsdKind::Mic,
            "brightness" => OsdKind::Brightness,
            "layout" => OsdKind::Layout,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            OsdKind::Volume => "volume",
            OsdKind::Mic => "mic",
            OsdKind::Brightness => "brightness",
            OsdKind::Layout => "layout",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureKind {
    Window,
    Annotate,
    Region,
    Screen,
    RecordStart,
    RecordStop,
}

impl CaptureKind {
    pub fn parse(s: &str) -> Option<CaptureKind> {
        Some(match s {
            "region" => CaptureKind::Region,
            "window" => CaptureKind::Window,
            "annotate" => CaptureKind::Annotate,
            "screen" => CaptureKind::Screen,
            "record-start" => CaptureKind::RecordStart,
            "record-stop" => CaptureKind::RecordStop,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Rust,
    Quickshell,
    Waybar,
}

impl Backend {
    pub fn parse(s: &str) -> Option<Backend> {
        Some(match s {
            "rust" => Backend::Rust,
            "quickshell" => Backend::Quickshell,
            "waybar" => Backend::Waybar,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Rust => "rust",
            Backend::Quickshell => "quickshell",
            Backend::Waybar => "waybar",
        }
    }
}

/// A validated request.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Hello {
        display: String,
        role: String,
    },
    Status,
    Get {
        topics: Vec<Topic>,
    },
    Subscribe {
        topics: Vec<Topic>,
    },
    Unsubscribe {
        topics: Vec<Topic>,
    },
    ConfigValidate {
        settings: Option<Value>,
        quick: Option<Value>,
    },
    ConfigApply {
        base_revision: u64,
        settings: Option<Value>,
        quick: Option<Value>,
        /// A generation the caller committed for the keys the daemon does not
        /// write itself (appearance, input); it must be `local/current`.
        generation: Option<String>,
    },
    ConfigReload,
    PanelOpen {
        kind: PanelKind,
        output: Option<String>,
        anchor: Option<(i32, i32)>,
        seat: Option<String>,
        view: Option<String>,
    },
    PanelClose {
        seat: Option<String>,
        kind: PanelKind,
    },
    SessionAction {
        action: SessionAction,
    },
    AudioSet {
        target: AudioTarget,
        id: AudioId,
        value: f64,
    },
    AudioMute {
        target: AudioTarget,
        id: AudioId,
        on: bool,
    },
    AudioDefault {
        target: AudioTarget,
        id: AudioId,
    },
    QuickSet {
        key: String,
        value: Value,
    },
    MediaAction {
        player: Option<String>,
        action: MediaAction,
    },
    TagAction {
        output: String,
        index: u8,
        action: TagAction,
    },
    NotificationAction {
        id: u32,
        key: String,
    },
    NotificationClose {
        id: u32,
    },
    TrayMenu {
        service: String,
        path: String,
        item: i32,
        event: String,
    },
    OsdShow {
        kind: OsdKind,
        value: f64,
        output: Option<String>,
    },
    CaptureAction {
        kind: CaptureKind,
    },
    ServiceLease {
        topic: Topic,
        on: bool,
    },
    SessionSwitch {
        backend: Backend,
    },
}

fn obj(args: &Value) -> Result<&Map<String, Value>, ErrorBody> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    match args {
        Value::Null => Ok(EMPTY.get_or_init(Map::new)),
        Value::Object(m) => Ok(m),
        _ => Err(ErrorBody::invalid("args must be an object")),
    }
}

fn s<'a>(m: &'a Map<String, Value>, key: &str) -> Result<&'a str, ErrorBody> {
    m.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ErrorBody::invalid(format!("argument {key:?} must be a string")))
}

fn opt_s(m: &Map<String, Value>, key: &str) -> Result<Option<String>, ErrorBody> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(v)) if v.len() <= 256 => Ok(Some(v.clone())),
        _ => Err(ErrorBody::invalid(format!(
            "argument {key:?} must be a short string"
        ))),
    }
}

fn b(m: &Map<String, Value>, key: &str) -> Result<bool, ErrorBody> {
    m.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| ErrorBody::invalid(format!("argument {key:?} must be true or false")))
}

/// Generation directory names written by the 3A transaction: `r` + 6 digits.
pub fn valid_generation(name: &str) -> bool {
    name.len() == 7 && name.starts_with('r') && name[1..].bytes().all(|b| b.is_ascii_digit())
}

fn u(m: &Map<String, Value>, key: &str) -> Result<u64, ErrorBody> {
    m.get(key).and_then(Value::as_u64).ok_or_else(|| {
        ErrorBody::invalid(format!("argument {key:?} must be a non-negative integer"))
    })
}

fn f(m: &Map<String, Value>, key: &str) -> Result<f64, ErrorBody> {
    m.get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| ErrorBody::invalid(format!("argument {key:?} must be a number")))
}

fn topics(m: &Map<String, Value>) -> Result<Vec<Topic>, ErrorBody> {
    let list = m
        .get("topics")
        .and_then(Value::as_array)
        .ok_or_else(|| ErrorBody::invalid("argument \"topics\" must be an array"))?;
    let mut out = Vec::new();
    for t in list {
        let name = t.as_str().unwrap_or("");
        let topic = Topic::parse(name)
            .ok_or_else(|| ErrorBody::invalid(format!("unknown topic {name:?}")))?;
        if !out.contains(&topic) {
            out.push(topic);
        }
    }
    Ok(out)
}

fn audio_id(m: &Map<String, Value>) -> Result<AudioId, ErrorBody> {
    match m.get("id") {
        Some(Value::String(s)) if s == "default" || s == "@default" => Ok(AudioId::Default),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(AudioId::Index)
            .ok_or_else(|| ErrorBody::invalid("argument \"id\" must be an index or \"default\"")),
        None => Ok(AudioId::Default),
    }
}

fn simple_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/'))
}

impl Op {
    /// Validate a request's operation and arguments.
    pub fn parse(op: &str, args: &Value) -> Result<Op, ErrorBody> {
        let m = obj(args)?;
        Ok(match op {
            "hello" => Op::Hello {
                display: opt_s(m, "display")?.unwrap_or_default(),
                role: opt_s(m, "role")?.unwrap_or_else(|| "client".into()),
            },
            "status" => Op::Status,
            "get" => Op::Get { topics: topics(m)? },
            "subscribe" => Op::Subscribe { topics: topics(m)? },
            "unsubscribe" => Op::Unsubscribe { topics: topics(m)? },
            "config.validate" => Op::ConfigValidate {
                settings: m.get("settings").cloned().filter(|v| !v.is_null()),
                quick: m.get("quick").cloned().filter(|v| !v.is_null()),
            },
            "config.apply" => Op::ConfigApply {
                base_revision: u(m, "base_revision")?,
                settings: m.get("settings").cloned().filter(|v| !v.is_null()),
                quick: m.get("quick").cloned().filter(|v| !v.is_null()),
                generation: match m.get("generation") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(g)) if valid_generation(g) => Some(g.clone()),
                    Some(_) => return Err(ErrorBody::invalid("generation must match ^r[0-9]{6}$")),
                },
            },
            "config.reload" => Op::ConfigReload,
            "panel.open" => {
                let kind = s(m, "kind")?;
                let anchor = match m.get("anchor") {
                    None | Some(Value::Null) => None,
                    Some(Value::Array(a)) if a.len() == 2 => {
                        let x = a[0].as_i64().and_then(|v| i32::try_from(v).ok());
                        let y = a[1].as_i64().and_then(|v| i32::try_from(v).ok());
                        match (x, y) {
                            (Some(x), Some(y)) => Some((x, y)),
                            _ => return Err(ErrorBody::invalid("anchor must be [x, y]")),
                        }
                    }
                    _ => return Err(ErrorBody::invalid("anchor must be [x, y]")),
                };
                Op::PanelOpen {
                    kind: PanelKind::parse(kind)
                        .ok_or_else(|| ErrorBody::invalid(format!("unknown panel {kind:?}")))?,
                    output: opt_s(m, "output")?,
                    anchor,
                    seat: opt_s(m, "seat")?,
                    view: opt_s(m, "view")?,
                }
            }
            "panel.close" => {
                let kind = s(m, "kind")?;
                Op::PanelClose {
                    seat: opt_s(m, "seat")?,
                    kind: PanelKind::parse(kind)
                        .ok_or_else(|| ErrorBody::invalid(format!("unknown panel {kind:?}")))?,
                }
            }
            "session.action" => {
                let a = s(m, "action")?;
                Op::SessionAction {
                    action: SessionAction::parse(a).ok_or_else(|| {
                        ErrorBody::invalid(format!("unknown session action {a:?}"))
                    })?,
                }
            }
            "audio.set" | "audio.mute" | "audio.default" => {
                let t = s(m, "target")?;
                let target = AudioTarget::parse(t)
                    .ok_or_else(|| ErrorBody::invalid(format!("unknown audio target {t:?}")))?;
                let id = audio_id(m)?;
                match op {
                    "audio.set" => Op::AudioSet {
                        target,
                        id,
                        value: f(m, "value")?,
                    },
                    "audio.mute" => Op::AudioMute {
                        target,
                        id,
                        on: b(m, "on")?,
                    },
                    _ => {
                        if !matches!(target, AudioTarget::Sink | AudioTarget::Source) {
                            return Err(ErrorBody::invalid(
                                "audio.default only applies to sink or source",
                            ));
                        }
                        if id == AudioId::Default {
                            return Err(ErrorBody::invalid("audio.default needs an index"));
                        }
                        Op::AudioDefault { target, id }
                    }
                }
            }
            "quick.set" => Op::QuickSet {
                key: s(m, "key")?.to_owned(),
                value: m
                    .get("value")
                    .cloned()
                    .ok_or_else(|| ErrorBody::invalid("argument \"value\" is required"))?,
            },
            "media.action" => {
                let a = s(m, "action")?;
                let player = opt_s(m, "player")?;
                if let Some(p) = &player {
                    if !simple_id(p, 200) {
                        return Err(ErrorBody::invalid("invalid player name"));
                    }
                }
                Op::MediaAction {
                    player,
                    action: MediaAction::parse(a)
                        .ok_or_else(|| ErrorBody::invalid(format!("unknown media action {a:?}")))?,
                }
            }
            "tag.action" => {
                let output = s(m, "output")?.to_owned();
                if !simple_id(&output, 64) {
                    return Err(ErrorBody::invalid("invalid output name"));
                }
                let index = u(m, "index")?;
                if !(1..=9).contains(&index) {
                    return Err(ErrorBody::invalid("tag index must be between 1 and 9"));
                }
                let action = match s(m, "action")? {
                    "view" => TagAction::View,
                    "toggle" => TagAction::Toggle,
                    other => {
                        return Err(ErrorBody::invalid(format!("unknown tag action {other:?}")))
                    }
                };
                Op::TagAction {
                    output,
                    index: index as u8,
                    action,
                }
            }
            "notification.action" => Op::NotificationAction {
                id: u32::try_from(u(m, "id")?)
                    .map_err(|_| ErrorBody::invalid("id out of range"))?,
                key: s(m, "key")?.to_owned(),
            },
            "notification.close" => Op::NotificationClose {
                id: u32::try_from(u(m, "id")?)
                    .map_err(|_| ErrorBody::invalid("id out of range"))?,
            },
            "tray.menu" => {
                let service = s(m, "service")?.to_owned();
                let path = s(m, "path")?.to_owned();
                if !service.starts_with(':') && !simple_id(&service, 255) {
                    return Err(ErrorBody::invalid("invalid service name"));
                }
                if !path.starts_with('/') || path.len() > 255 {
                    return Err(ErrorBody::invalid("invalid object path"));
                }
                let item = m
                    .get("item")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok())
                    .unwrap_or(0);
                let event = s(m, "event")?.to_owned();
                if !matches!(
                    event.as_str(),
                    "clicked" | "hovered" | "opened" | "closed" | "about-to-show" | "layout"
                ) {
                    return Err(ErrorBody::invalid(format!("unknown menu event {event:?}")));
                }
                Op::TrayMenu {
                    service,
                    path,
                    item,
                    event,
                }
            }
            "osd.show" => {
                let k = s(m, "kind")?;
                Op::OsdShow {
                    kind: OsdKind::parse(k)
                        .ok_or_else(|| ErrorBody::invalid(format!("unknown OSD kind {k:?}")))?,
                    value: f(m, "value")?,
                    output: opt_s(m, "output")?,
                }
            }
            "capture.action" => {
                let k = s(m, "kind")?;
                Op::CaptureAction {
                    kind: CaptureKind::parse(k)
                        .ok_or_else(|| ErrorBody::invalid(format!("unknown capture kind {k:?}")))?,
                }
            }
            "service.lease" => {
                let t = s(m, "topic")?;
                Op::ServiceLease {
                    topic: Topic::parse(t)
                        .ok_or_else(|| ErrorBody::invalid(format!("unknown topic {t:?}")))?,
                    on: b(m, "on")?,
                }
            }
            "session.switch" => {
                let name = s(m, "backend")?;
                Op::SessionSwitch {
                    backend: Backend::parse(name)
                        .ok_or_else(|| ErrorBody::invalid(format!("unknown backend {name:?}")))?,
                }
            }
            other => {
                return Err(ErrorBody::new(
                    ErrorCode::Unsupported,
                    format!("unknown operation {other:?}"),
                ))
            }
        })
    }

    /// Toggles and irreversible actions are never retried automatically.
    pub fn retry_safe(&self) -> bool {
        matches!(
            self,
            Op::Hello { .. }
                | Op::Status
                | Op::Get { .. }
                | Op::Subscribe { .. }
                | Op::Unsubscribe { .. }
                | Op::ConfigValidate { .. }
                | Op::ConfigReload
                | Op::AudioSet { .. }
                | Op::AudioMute { .. }
                | Op::AudioDefault { .. }
                | Op::OsdShow { .. }
                | Op::ServiceLease { .. }
        )
    }
}

/// Parse one request line. On failure, the id (when readable) and the error.
pub fn parse_request(line: &[u8]) -> Result<(Request, Op), (Option<u64>, ErrorBody)> {
    if line.len() > MAX_LINE {
        return Err((
            None,
            ErrorBody::new(ErrorCode::TooLarge, "line exceeds 64 KiB"),
        ));
    }
    let text =
        std::str::from_utf8(line).map_err(|_| (None, ErrorBody::invalid("line is not UTF-8")))?;
    let value: Value = serde_json::from_str(text)
        .map_err(|e| (None, ErrorBody::invalid(format!("not JSON: {e}"))))?;
    let id = value.get("id").and_then(Value::as_u64);
    let request: Request = serde_json::from_value(value)
        .map_err(|e| (id, ErrorBody::invalid(format!("malformed request: {e}"))))?;
    if request.v != PROTOCOL_VERSION {
        return Err((
            Some(request.id),
            ErrorBody::new(
                ErrorCode::Unsupported,
                format!(
                    "protocol version {} is not supported; this daemon speaks 1",
                    request.v
                ),
            )
            .with("version", json!(PROTOCOL_VERSION)),
        ));
    }
    if request.id == 0 {
        return Err((Some(0), ErrorBody::invalid("id must be a positive integer")));
    }
    let op = Op::parse(&request.op, &request.args).map_err(|e| (Some(request.id), e))?;
    Ok((request, op))
}

// ---------------------------------------------------------------------------
// Framing and queues
// ---------------------------------------------------------------------------

/// Bytes in, complete LF-terminated lines out. A line over the limit is an
/// error: the peer is disconnected.
#[derive(Debug, Default)]
pub struct LineBuffer {
    buf: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineTooLong;

impl LineBuffer {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, LineTooLong> {
        self.buf.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.len() > MAX_LINE {
                return Err(LineTooLong);
            }
            if !line.iter().all(u8::is_ascii_whitespace) {
                lines.push(line);
            }
        }
        if self.buf.len() > MAX_LINE {
            return Err(LineTooLong);
        }
        Ok(lines)
    }

    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

/// Bounded per-client event queue. Metric-like topics coalesce (the queued
/// event is replaced by the newer one); when the queue still overflows, it is
/// cleared and the client must take a new snapshot (`resync`).
#[derive(Debug, Default)]
pub struct EventQueue {
    events: VecDeque<Event>,
    pub needs_resync: bool,
}

impl EventQueue {
    pub fn push(&mut self, event: Event) {
        if self.needs_resync {
            return;
        }
        if let Some(topic) = Topic::parse(&event.event) {
            if topic.coalesces() {
                if let Some(slot) = self.events.iter_mut().find(|e| e.event == event.event) {
                    *slot = event;
                    return;
                }
            }
        }
        if self.events.len() >= EVENT_QUEUE {
            self.events.clear();
            self.needs_resync = true;
            return;
        }
        self.events.push_back(event);
    }

    pub fn pop(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Blocking client (victoria-ctl, tests, panels)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum ClientError {
    /// No daemon listens on the socket.
    NoDaemon(io::Error),
    Io(io::Error),
    Protocol(String),
    Remote(ErrorBody),
    Timeout,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::NoDaemon(e) => write!(f, "no Victoria daemon: {e}"),
            ClientError::Io(e) => write!(f, "I/O error: {e}"),
            ClientError::Protocol(m) => write!(f, "protocol error: {m}"),
            ClientError::Remote(e) => write!(f, "{e}"),
            ClientError::Timeout => write!(f, "the daemon did not answer in time"),
        }
    }
}

impl std::error::Error for ClientError {}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    pub hello: Value,
    /// Events received while waiting for a response.
    pub backlog: VecDeque<Event>,
}

impl Client {
    pub fn connect(path: &Path, role: &str, deadline: Duration) -> Result<Client, ClientError> {
        let stream = UnixStream::connect(path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ClientError::NoDaemon(e),
            _ => ClientError::Io(e),
        })?;
        stream
            .set_read_timeout(Some(deadline))
            .map_err(ClientError::Io)?;
        stream
            .set_write_timeout(Some(deadline))
            .map_err(ClientError::Io)?;
        let writer = stream.try_clone().map_err(ClientError::Io)?;
        let mut client = Client {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
            hello: Value::Null,
            backlog: VecDeque::new(),
        };
        let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
        client.hello = client.call("hello", json!({"display": display, "role": role}))?;
        Ok(client)
    }

    pub fn set_timeout(&self, deadline: Option<Duration>) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(deadline)
    }

    fn read_message(&mut self) -> Result<Value, ClientError> {
        let mut line = Vec::new();
        let n = (&mut self.reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| match e.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => ClientError::Timeout,
                _ => ClientError::Io(e),
            })?;
        if n == 0 {
            return Err(ClientError::Protocol(
                "the daemon closed the connection".into(),
            ));
        }
        if line.last() != Some(&b'\n') {
            return Err(ClientError::Protocol(
                "line without LF or over 64 KiB".into(),
            ));
        }
        serde_json::from_slice(&line).map_err(|e| ClientError::Protocol(e.to_string()))
    }

    /// Send a request and wait for its response; events that arrive first go
    /// to `backlog`.
    pub fn call(&mut self, op: &str, args: Value) -> Result<Value, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request {
            v: PROTOCOL_VERSION,
            id,
            op: op.to_owned(),
            args,
        };
        self.writer
            .write_all(&to_line(&request))
            .map_err(ClientError::Io)?;
        loop {
            let message = self.read_message()?;
            if message.get("event").is_some() {
                if let Ok(event) = serde_json::from_value::<Event>(message) {
                    self.backlog.push_back(event);
                }
                continue;
            }
            let response: Response = serde_json::from_value(message)
                .map_err(|e| ClientError::Protocol(e.to_string()))?;
            if response.id != id {
                continue;
            }
            return if response.ok {
                Ok(response.result.unwrap_or(Value::Null))
            } else {
                Err(ClientError::Remote(response.error.unwrap_or_else(|| {
                    ErrorBody::invalid("error without a body")
                })))
            };
        }
    }

    /// Next event (backlog first).
    pub fn next_event(&mut self) -> Result<Event, ClientError> {
        if let Some(e) = self.backlog.pop_front() {
            return Ok(e);
        }
        loop {
            let message = self.read_message()?;
            if message.get("event").is_some() {
                return serde_json::from_value(message)
                    .map_err(|e| ClientError::Protocol(e.to_string()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip_and_validation() {
        let line = br#"{"v":1,"id":1,"op":"hello","args":{"display":"wayland-1","role":"panels"}}"#;
        let (req, op) = parse_request(line).unwrap();
        assert_eq!(req.id, 1);
        assert_eq!(
            op,
            Op::Hello {
                display: "wayland-1".into(),
                role: "panels".into()
            }
        );
        let (_, op) = parse_request(br#"{"v":1,"id":2,"op":"subscribe","args":{"topics":["audio","notifications","audio"]}}"#).unwrap();
        assert_eq!(
            op,
            Op::Subscribe {
                topics: vec![Topic::Audio, Topic::Notifications]
            }
        );
    }

    #[test]
    fn version_and_errors() {
        let (id, err) = parse_request(br#"{"v":2,"id":5,"op":"status"}"#).unwrap_err();
        assert_eq!((id, err.code), (Some(5), ErrorCode::Unsupported));
        let (_, err) = parse_request(b"not json").unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
        let (id, err) = parse_request(br#"{"v":1,"id":0,"op":"status"}"#).unwrap_err();
        assert_eq!((id, err.code), (Some(0), ErrorCode::Invalid));
        let (_, err) =
            parse_request(br#"{"v":1,"id":3,"op":"shell.exec","args":{"cmd":"rm"}}"#).unwrap_err();
        assert_eq!(err.code, ErrorCode::Unsupported);
        let (_, err) = parse_request(br#"{"v":1,"id":3,"op":"tag.action","args":{"output":"DP-1","index":10,"action":"view"}}"#).unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
        let (_, err) = parse_request(
            br#"{"v":1,"id":3,"op":"audio.default","args":{"target":"sink-input","id":4}}"#,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
    }

    #[test]
    fn all_documented_ops_parse() {
        let cases = [
            r#"{"op":"status"}"#,
            r#"{"op":"get","args":{"topics":["bar","monitors"]}}"#,
            r#"{"op":"unsubscribe","args":{"topics":["tray"]}}"#,
            r#"{"op":"config.validate","args":{"settings":{}}}"#,
            r#"{"op":"config.apply","args":{"base_revision":41,"quick":{}}}"#,
            r#"{"op":"config.reload"}"#,
            r#"{"op":"panel.open","args":{"kind":"mixer","output":"DP-1","anchor":[10,20]}}"#,
            r#"{"op":"panel.close","args":{"kind":"mixer"}}"#,
            r#"{"op":"session.action","args":{"action":"logout-confirm"}}"#,
            r#"{"op":"audio.set","args":{"target":"sink","id":"default","value":0.4}}"#,
            r#"{"op":"audio.mute","args":{"target":"source-output","id":12,"on":true}}"#,
            r#"{"op":"audio.default","args":{"target":"source","id":3}}"#,
            r#"{"op":"quick.set","args":{"key":"dnd","value":false}}"#,
            r#"{"op":"media.action","args":{"action":"next"}}"#,
            r#"{"op":"tag.action","args":{"output":"DP-3","index":2,"action":"toggle"}}"#,
            r#"{"op":"notification.action","args":{"id":7,"key":"default"}}"#,
            r#"{"op":"notification.close","args":{"id":7}}"#,
            r#"{"op":"tray.menu","args":{"service":":1.42","path":"/MenuBar","item":3,"event":"clicked"}}"#,
            r#"{"op":"osd.show","args":{"kind":"brightness","value":0.5}}"#,
            r#"{"op":"capture.action","args":{"kind":"record-start"}}"#,
            r#"{"op":"service.lease","args":{"topic":"media","on":true}}"#,
            r#"{"op":"session.switch","args":{"backend":"waybar"}}"#,
        ];
        for (i, c) in cases.iter().enumerate() {
            let mut v: Value = serde_json::from_str(c).unwrap();
            v["v"] = json!(1);
            v["id"] = json!(i + 1);
            let line = serde_json::to_vec(&v).unwrap();
            parse_request(&line).unwrap_or_else(|e| panic!("{c}: {e:?}"));
        }
    }

    #[test]
    fn line_buffer_framing() {
        let mut lb = LineBuffer::default();
        assert!(lb.push(b"{\"a\":").unwrap().is_empty());
        let lines = lb.push(b"1}\n\n{\"b\":2}\r\n{\"c\"").unwrap();
        assert_eq!(lines, vec![b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]);
        assert_eq!(lb.pending(), 4);
        let mut lb = LineBuffer::default();
        assert_eq!(lb.push(&vec![b'x'; MAX_LINE + 1]), Err(LineTooLong));
    }

    #[test]
    fn event_queue_coalesces_and_resyncs() {
        let ev = |topic: &str, seq| Event {
            v: 1,
            event: topic.into(),
            seq,
            epoch: "e".into(),
            data: json!(seq),
        };
        let mut q = EventQueue::default();
        q.push(ev("audio", 1));
        q.push(ev("audio", 2));
        assert_eq!(q.len(), 1);
        assert_eq!(q.pop().unwrap().seq, 2);
        for i in 0..EVENT_QUEUE as u64 {
            q.push(ev("notifications", i));
        }
        assert!(!q.needs_resync);
        q.push(ev("notifications", 999));
        assert!(q.needs_resync);
        assert!(q.is_empty());
    }

    #[test]
    fn exit_codes() {
        assert_eq!(ErrorCode::Invalid.exit_code(), 2);
        assert_eq!(ErrorCode::Unsupported.exit_code(), 3);
        assert_eq!(ErrorCode::Conflict.exit_code(), 4);
        assert_eq!(ErrorCode::Unavailable.exit_code(), 5);
    }

    #[test]
    fn fixture_cases() {
        let doc: Value = serde_json::from_str(include_str!("../../../fixtures/ipc.json")).unwrap();
        let cases = doc["cases"].as_array().unwrap();
        assert!(cases.len() >= 30);
        for case in cases {
            let line = case["line"].as_str().unwrap();
            match (
                parse_request(line.as_bytes()),
                case.get("error").and_then(Value::as_str),
            ) {
                (Ok(_), None) => {}
                (Err((_, e)), Some(code)) => assert_eq!(e.code.as_str(), code, "{line}"),
                (Ok(_), Some(code)) => panic!("{line}: expected {code}, parsed"),
                (Err((_, e)), None) => panic!("{line}: unexpected {e}"),
            }
        }
    }

    #[test]
    fn schema_lists_every_operation_and_topic() {
        let schema: Value =
            serde_json::from_str(include_str!("../../../schemas/ipc-v1.json")).unwrap();
        let topics: Vec<&str> = schema["$defs"]["topic"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            topics,
            Topic::ALL.iter().map(|t| t.as_str()).collect::<Vec<_>>()
        );
        let text = include_str!("../../../schemas/ipc-v1.json");
        for op in [
            "hello",
            "get",
            "subscribe",
            "config.validate",
            "config.apply",
            "panel.open",
            "panel.close",
            "session.action",
            "session.switch",
            "audio.set",
            "audio.mute",
            "audio.default",
            "quick.set",
            "media.action",
            "tag.action",
            "notification.action",
            "notification.close",
            "tray.menu",
            "osd.show",
            "capture.action",
            "service.lease",
        ] {
            assert!(
                text.contains(&format!("\"const\": \"{op}\""))
                    || text.contains(&format!("\"{op}\"")),
                "{op}"
            );
        }
    }
}

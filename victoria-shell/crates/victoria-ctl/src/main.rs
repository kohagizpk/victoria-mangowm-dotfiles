//! victoria-ctl: command line client of victoria-daemon.
//!
//! Exit status: 0 success; 2 invalid usage or arguments; 3 not provided by
//! this backend or no daemon answers (the 3A dispatcher then runs the legacy
//! implementation); 4 conflict or busy; 5 unavailable, denied, timeout or
//! protocol failure. `status` exits 0 only when the daemon is ready.

use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::{json, Value};
use victoria_common::ipc::{Client, ClientError, ErrorCode, DEFAULT_DEADLINE};
use victoria_common::paths;

const USAGE: &str = "usage: victoria-ctl <command> [arguments]

  status [--json]                        daemon state (exit 0 only when ready)
  get <topic>...                         snapshot of topics
  watch <topic>...                       print events as NDJSON until interrupted
  lease <topic> [seconds]                hold a service lease (default: until killed)
  panel open <kind> [--output NAME] [--view PAGE]
                                         control mixer calendar tray media launcher
  panel close <kind>                     clipboard wallpaper settings
  session action <action>                lock logout-confirm suspend screen-off
                                         screen-on idle-restart
  session switch <backend>               rust quickshell waybar
  audio set <target> <id|default> <0..1> sink source sink_input source_output
  audio mute <target> <id|default> on|off
  audio default <sink|source> <index>
  quick set <key> <json-value>
  media <play_pause|play|pause|next|previous> [--player NAME]
  tag <output> <1-9> [view|toggle]
  notification action <id> <key>
  notification close <id>
  tray menu <service> <path> <item> <event>
  osd <volume|mic|brightness|layout> <value> [--output NAME]
  config validate [--settings FILE] [--quick FILE]
  config apply --base REVISION [--settings FILE] [--quick FILE]
  config reload
  call <op> [json-args]                  raw request

Environment: VICTORIA_SOCKET overrides the socket path.";

struct Usage(String);

fn usage(msg: impl Into<String>) -> Usage {
    Usage(msg.into())
}

fn take_flag(args: &mut Vec<String>, name: &str) -> Result<Option<String>, Usage> {
    let Some(pos) = args.iter().position(|a| a == name) else {
        return Ok(None);
    };
    if pos + 1 >= args.len() {
        return Err(usage(format!("{name} needs a value")));
    }
    let value = args.remove(pos + 1);
    args.remove(pos);
    Ok(Some(value))
}

fn read_json_file(path: &str) -> Result<Value, Usage> {
    let bytes = std::fs::read(path).map_err(|e| usage(format!("{path}: {e}")))?;
    serde_json::from_slice(&bytes).map_err(|e| usage(format!("{path}: {e}")))
}

fn audio_id(s: &str) -> Result<Value, Usage> {
    if s == "default" || s == "@default" {
        return Ok(json!("default"));
    }
    s.parse::<u32>()
        .map(|n| json!(n))
        .map_err(|_| usage(format!("invalid audio id {s:?}")))
}

enum Plan {
    Call {
        op: String,
        args: Value,
        status: bool,
        json: bool,
    },
    Watch(Vec<String>),
    Lease(String, Option<u64>),
}

fn plan(mut args: Vec<String>) -> Result<Plan, Usage> {
    if args.is_empty() {
        return Err(usage("missing command"));
    }
    let cmd = args.remove(0);
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let call = |op: &str, v: Value| Plan::Call {
        op: op.into(),
        args: v,
        status: false,
        json: true,
    };
    Ok(match (cmd.as_str(), a.as_slice()) {
        ("status", rest) => Plan::Call {
            op: "status".into(),
            args: json!({}),
            status: true,
            json: rest.contains(&"--json"),
        },
        ("get", topics) if !topics.is_empty() => call("get", json!({"topics": topics})),
        ("watch", topics) if !topics.is_empty() => {
            Plan::Watch(topics.iter().map(|s| s.to_string()).collect())
        }
        ("lease", [topic]) => Plan::Lease(topic.to_string(), None),
        ("lease", [topic, secs]) => Plan::Lease(
            topic.to_string(),
            Some(
                secs.parse()
                    .map_err(|_| usage("seconds must be a number"))?,
            ),
        ),
        ("panel", ["open", ..]) => {
            let output = take_flag(&mut args, "--output")?;
            let view = take_flag(&mut args, "--view")?;
            let kind = args
                .get(1)
                .ok_or_else(|| usage("panel open needs a kind"))?;
            let mut a = json!({"kind": kind, "output": output});
            if let Some(view) = view {
                a["view"] = json!(view);
            }
            call("panel.open", a)
        }
        ("panel", ["close", kind]) => call("panel.close", json!({"kind": kind})),
        ("session", ["action", action]) => call("session.action", json!({"action": action})),
        ("session", ["switch", backend]) => call("session.switch", json!({"backend": backend})),
        ("audio", ["set", target, id, value]) => {
            let v: f64 = value
                .parse()
                .map_err(|_| usage("volume must be a number between 0 and 1"))?;
            call(
                "audio.set",
                json!({"target": target, "id": audio_id(id)?, "value": v}),
            )
        }
        ("audio", ["mute", target, id, on]) => {
            let on = match *on {
                "on" | "true" | "1" => true,
                "off" | "false" | "0" => false,
                _ => return Err(usage("mute takes on or off")),
            };
            call(
                "audio.mute",
                json!({"target": target, "id": audio_id(id)?, "on": on}),
            )
        }
        ("audio", ["default", target, id]) => call(
            "audio.default",
            json!({"target": target, "id": audio_id(id)?}),
        ),
        ("quick", ["set", key, value]) => {
            let v: Value = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
            call("quick.set", json!({"key": key, "value": v}))
        }
        ("media", [..]) if !a.is_empty() => {
            let player = take_flag(&mut args, "--player")?;
            let action = args.first().ok_or_else(|| usage("media needs an action"))?;
            call("media.action", json!({"action": action, "player": player}))
        }
        ("tag", [output, index, rest @ ..]) if rest.len() <= 1 => {
            let index: u64 = index.parse().map_err(|_| usage("tag index must be 1-9"))?;
            let action = rest.first().copied().unwrap_or("view");
            call(
                "tag.action",
                json!({"output": output, "index": index, "action": action}),
            )
        }
        ("notification", ["action", id, key]) => {
            let id: u64 = id.parse().map_err(|_| usage("invalid notification id"))?;
            call("notification.action", json!({"id": id, "key": key}))
        }
        ("notification", ["close", id]) => {
            let id: u64 = id.parse().map_err(|_| usage("invalid notification id"))?;
            call("notification.close", json!({"id": id}))
        }
        ("tray", ["menu", service, path, item, event]) => {
            let item: i64 = item
                .parse()
                .map_err(|_| usage("menu item must be an integer"))?;
            call(
                "tray.menu",
                json!({"service": service, "path": path, "item": item, "event": event}),
            )
        }
        ("osd", [..]) if a.len() >= 2 => {
            let output = take_flag(&mut args, "--output")?;
            let (kind, value) = match args.as_slice() {
                [k, v] => (k.clone(), v.clone()),
                _ => return Err(usage("osd <kind> <value> [--output NAME]")),
            };
            let value: f64 = value
                .parse()
                .map_err(|_| usage("OSD value must be a number"))?;
            call(
                "osd.show",
                json!({"kind": kind, "value": value, "output": output}),
            )
        }
        ("config", ["reload"]) => call("config.reload", json!({})),
        ("config", [sub, ..]) if *sub == "validate" || *sub == "apply" => {
            let sub = sub.to_string();
            let settings = take_flag(&mut args, "--settings")?
                .map(|p| read_json_file(&p))
                .transpose()?;
            let quick = take_flag(&mut args, "--quick")?
                .map(|p| read_json_file(&p))
                .transpose()?;
            let base = take_flag(&mut args, "--base")?;
            if args.len() != 1 {
                return Err(usage(format!(
                    "unexpected arguments: {}",
                    args[1..].join(" ")
                )));
            }
            if sub == "validate" {
                call(
                    "config.validate",
                    json!({"settings": settings, "quick": quick}),
                )
            } else {
                let base: u64 = base
                    .ok_or_else(|| usage("config apply needs --base REVISION"))?
                    .parse()
                    .map_err(|_| usage("--base must be a number"))?;
                call(
                    "config.apply",
                    json!({"base_revision": base, "settings": settings, "quick": quick}),
                )
            }
        }
        ("call", [op]) => call(op, json!({})),
        ("call", [op, raw]) => {
            let v: Value = serde_json::from_str(raw)
                .map_err(|e| usage(format!("arguments are not JSON: {e}")))?;
            call(op, v)
        }
        ("--help" | "-h" | "help", _) => {
            println!("{USAGE}");
            std::process::exit(0);
        }
        ("--version" | "-V", _) => {
            println!("victoria-ctl {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        _ => {
            return Err(usage(format!("unknown command: {cmd} {}", a.join(" "))));
        }
    })
}

/// Map a client failure to the exit status and print it.
fn fail(e: &ClientError) -> u8 {
    match e {
        ClientError::NoDaemon(err) => {
            eprintln!(
                "victoria-ctl: no Victoria daemon on {} ({err})",
                paths::socket_path().display()
            );
            3
        }
        ClientError::Remote(body) => {
            eprintln!("victoria-ctl: {body}");
            if let Some(Value::Array(list)) = body.extra.get("diagnostics") {
                for d in list {
                    eprintln!(
                        "  {}: {}",
                        d.get("pointer").and_then(Value::as_str).unwrap_or(""),
                        d.get("message").and_then(Value::as_str).unwrap_or("")
                    );
                }
            }
            for key in ["revision", "keys", "display"] {
                if let Some(v) = body.extra.get(key) {
                    eprintln!("  {key}: {v}");
                }
            }
            body.code.exit_code() as u8
        }
        ClientError::Timeout => {
            eprintln!("victoria-ctl: {e}");
            ErrorCode::Timeout.exit_code() as u8
        }
        ClientError::Io(_) | ClientError::Protocol(_) => {
            eprintln!("victoria-ctl: {e}");
            5
        }
    }
}

fn connect(role: &str) -> Result<Client, ClientError> {
    Client::connect(
        &paths::socket_path(),
        role,
        DEFAULT_DEADLINE + Duration::from_millis(500),
    )
}

fn print(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = serde_json::to_writer_pretty(&mut out, v);
    let _ = out.write_all(b"\n");
}

fn run(p: Plan) -> u8 {
    match p {
        Plan::Call {
            op,
            args,
            status,
            json,
        } => {
            let mut client = match connect("ctl") {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            match client.call(&op, args) {
                Ok(v) if status => {
                    let ready = v.get("ready").and_then(Value::as_bool).unwrap_or(false);
                    if json {
                        print(&v);
                    } else {
                        let outputs: Vec<String> = v
                            .get("outputs")
                            .and_then(Value::as_array)
                            .map(|l| {
                                l.iter()
                                    .filter_map(|o| o.get("name").and_then(Value::as_str))
                                    .map(String::from)
                                    .collect()
                            })
                            .unwrap_or_default();
                        println!(
                            "{} pid {} display {} revision {} outputs [{}]",
                            if ready { "ready" } else { "starting" },
                            v.get("pid").unwrap_or(&Value::Null),
                            v.get("display").and_then(Value::as_str).unwrap_or(""),
                            v.get("revision").unwrap_or(&Value::Null),
                            outputs.join(", ")
                        );
                    }
                    if ready {
                        0
                    } else {
                        5
                    }
                }
                Ok(v) => {
                    if json {
                        print(&v);
                    }
                    0
                }
                Err(e) => fail(&e),
            }
        }
        Plan::Watch(topics) => {
            let mut client = match connect("ctl-watch") {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            match client.call("subscribe", json!({"topics": topics})) {
                Ok(v) => {
                    println!("{}", json!({"snapshot": v}));
                }
                Err(e) => return fail(&e),
            }
            let _ = client.set_timeout(None);
            loop {
                match client.next_event() {
                    Ok(ev) => {
                        let mut out = std::io::stdout().lock();
                        if serde_json::to_writer(&mut out, &ev).is_err()
                            || out.write_all(b"\n").is_err()
                            || out.flush().is_err()
                        {
                            return 0;
                        }
                    }
                    Err(e) => return fail(&e),
                }
            }
        }
        Plan::Lease(topic, secs) => {
            let mut client = match connect("ctl-lease") {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            if let Err(e) = client.call("service.lease", json!({"topic": topic, "on": true})) {
                return fail(&e);
            }
            match secs {
                Some(s) => {
                    std::thread::sleep(Duration::from_secs(s));
                    match client.call("service.lease", json!({"topic": topic, "on": false})) {
                        Ok(_) => 0,
                        Err(e) => fail(&e),
                    }
                }
                None => {
                    // Held until this process dies (the daemon drops leases on EOF).
                    let _ = client.set_timeout(None);
                    loop {
                        if let Err(e) = client.next_event() {
                            return fail(&e);
                        }
                    }
                }
            }
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match plan(args) {
        Ok(p) => ExitCode::from(run(p)),
        Err(Usage(msg)) => {
            eprintln!("victoria-ctl: {msg}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Plan, Usage> {
        plan(args.iter().map(|s| s.to_string()).collect())
    }

    fn op_args(args: &[&str]) -> (String, Value) {
        match p(args) {
            Ok(Plan::Call { op, args, .. }) => (op, args),
            _ => panic!("not a call: {args:?}"),
        }
    }

    #[test]
    fn commands_map_to_operations() {
        assert_eq!(op_args(&["panel", "open", "control"]).0, "panel.open");
        let (op, a) = op_args(&["panel", "open", "mixer", "--output", "DP-1"]);
        assert_eq!(
            (op.as_str(), a["output"].as_str()),
            ("panel.open", Some("DP-1"))
        );
        let (_, a) = op_args(&["panel", "open", "settings", "--view", "bar"]);
        assert_eq!(
            a,
            json!({"kind": "settings", "output": null, "view": "bar"})
        );
        assert_eq!(
            op_args(&["session", "action", "lock"]).1,
            json!({"action": "lock"})
        );
        assert_eq!(
            op_args(&["audio", "set", "sink", "default", "0.5"]).1["id"],
            "default"
        );
        assert_eq!(op_args(&["audio", "mute", "source", "3", "on"]).1["id"], 3);
        assert_eq!(op_args(&["quick", "set", "dnd", "true"]).1["value"], true);
        assert_eq!(
            op_args(&["quick", "set", "weatherCity", "Recife"]).1["value"],
            "Recife"
        );
        assert_eq!(op_args(&["tag", "DP-3", "4"]).1["action"], "view");
        assert_eq!(
            op_args(&["media", "next", "--player", "spotify"]).1["player"],
            "spotify"
        );
        assert_eq!(op_args(&["osd", "volume", "0.4"]).1["kind"], "volume");
        assert_eq!(op_args(&["call", "status"]).0, "status");
    }

    #[test]
    fn usage_errors() {
        assert!(p(&[]).is_err());
        assert!(p(&["audio", "set", "sink", "x", "0.5"]).is_err());
        assert!(p(&["audio", "mute", "sink", "default", "maybe"]).is_err());
        assert!(p(&["config", "apply"]).is_err());
        assert!(p(&["frobnicate"]).is_err());
        assert!(p(&["call", "status", "{bad"]).is_err());
    }

    #[test]
    fn exit_codes_follow_the_error_class() {
        use victoria_common::ipc::ErrorBody;
        let code = |c| fail(&ClientError::Remote(ErrorBody::new(c, "x")));
        assert_eq!(code(ErrorCode::Invalid), 2);
        assert_eq!(code(ErrorCode::Unsupported), 3);
        assert_eq!(code(ErrorCode::Conflict), 4);
        assert_eq!(code(ErrorCode::Busy), 4);
        assert_eq!(code(ErrorCode::Unavailable), 5);
        assert_eq!(code(ErrorCode::Timeout), 5);
        assert_eq!(
            fail(&ClientError::NoDaemon(std::io::Error::from(
                std::io::ErrorKind::NotFound
            ))),
            3
        );
        assert_eq!(fail(&ClientError::Protocol("x".into())), 5);
    }
}

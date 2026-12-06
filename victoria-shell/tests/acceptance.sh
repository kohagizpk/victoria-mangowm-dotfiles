#!/usr/bin/env bash
# Exercise real panels in a private Mango + PipeWire session, then check the
# daemon CLI against recorded mmsg streams with the compositor unavailable.
# Both stages use temporary HOME/XDG directories and private D-Bus services.
#
#   tests/acceptance.sh            build (debug) if needed and run
#   VICTORIA_BIN=dir tests/...     use binaries from dir (e.g. target/release)
#
# Sourcing it with VICTORIA_LIB_ONLY=1 only defines the helpers (perf.sh).
set -uo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
FIX="$ROOT/fixtures"

pass=0
fail=0
ok() { pass=$((pass + 1)); printf '  ok   %s\n' "$*"; }
ko() { fail=$((fail + 1)); printf '  FAIL %s\n' "$*"; }
check() { # check "label" expected actual
    if [[ "$2" == "$3" ]]; then ok "$1"; else ko "$1 (expected $2, got $3)"; fi
}

find_bins() {
    BIN=${VICTORIA_BIN:-}
    if [[ -z "$BIN" ]]; then
        if [[ -x "$ROOT/target/release/victoria-daemon" && -x "$ROOT/target/release/victoria-ctl" && -x "$ROOT/target/release/victoria-panels" ]]; then
            BIN="$ROOT/target/release"
        else
            (cd "$ROOT" && cargo build --locked -q) || { echo "build failed" >&2; exit 1; }
            BIN="$ROOT/target/debug"
        fi
    fi
    DAEMON="$BIN/victoria-daemon"
    CTL="$BIN/victoria-ctl"
}

# Isolated environment under $T.
setup_env() {
    T=$(mktemp -d "${TMPDIR:-/tmp}/victoria-acc.XXXXXX")
    mkdir -p "$T/home" "$T/run" "$T/mango/local" "$T/state" "$T/bin" "$T/cache"
    chmod 700 "$T/run"
    cp "$FIX/settings-v1.json" "$T/mango/local/settings.json"
    cp "$FIX/quick-v1.json" "$T/state/quick.json"
    export HOME="$T/home"
    export XDG_RUNTIME_DIR="$T/run"
    export XDG_STATE_HOME="$T/home/.local/state"
    export XDG_CACHE_HOME="$T/cache"
    export XDG_CONFIG_HOME="$T/home/.config"
    export VICTORIA_CONFIG_ROOT="$T/mango"
    export VICTORIA_STATE_DIR="$T/state"
    export WAYLAND_DISPLAY="victoria-test-$$"
    export DBUS_SYSTEM_BUS_ADDRESS="unix:path=$T/no-system-bus"
    unset PULSE_SERVER DISPLAY
    export MMSG_LOG="$T/mmsg.log"
    export MMSG_FIX="$FIX"
    cat >"$T/bin/mmsg" <<'EOF'
#!/bin/sh
# Fake mmsg: replays the fixtures once, then idles like the real stream.
case "$1" in
    watch)
        case "$2" in
            all-monitors) python3 -c 'import json,sys; print(json.dumps(json.load(open(sys.argv[1])), separators=(",", ":")))' "$MMSG_FIX/monitors.json" ;;
            all-clients)
                # Initial snapshot, then a new tiled PiP window (id 70) appears.
                python3 -c '
import json, sys, time
d = json.load(open(sys.argv[1]))
print(json.dumps(d, separators=(",", ":")), flush=True)
time.sleep(0.3)
pip = dict(d["clients"][0], id=70, title="Picture-in-Picture", appid="helium", monitor="DP-1",
           is_floating=False, is_overlay=False, is_global=False, is_focused=False, width=960, height=1040)
d["clients"].append(pip)
print(json.dumps(d, separators=(",", ":")), flush=True)
' "$MMSG_FIX/clients.json" ;;
        esac
        echo "watch $2" >>"$MMSG_LOG"
        exec sleep 3600
        ;;
    dispatch) echo "dispatch $2 ${3:-}" >>"$MMSG_LOG" ;;
esac
EOF
    chmod +x "$T/bin/mmsg"
    export PATH="$T/bin:$PATH"
    SOCK="$T/run/victoria/$WAYLAND_DISPLAY/daemon.sock"
}

start_daemon() {
    "$DAEMON" 2>"$T/daemon.log" &
    DPID=$!
    for _ in $(seq 1 50); do
        if "$CTL" status >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.1
    done
    return 1
}

stop_daemon() {
    if [[ -n "${DPID:-}" ]] && kill -0 "$DPID" 2>/dev/null; then
        kill -TERM "$DPID"
        wait "$DPID"
        DSTATUS=$?
    fi
}

cleanup() {
    stop_daemon
    pkill -f "$T/bin/mmsg" 2>/dev/null
    [[ -n "${T:-}" && -d "$T" ]] && rm -rf "$T"
}

jq_py() { # jq_py <expr> : evaluate a Python expression on JSON from stdin (as d)
    python3 -c "import json,sys; d=json.load(sys.stdin); v=($1); print(json.dumps(v) if not isinstance(v,str) else v)"
}

ctl_code() { "$CTL" "$@" >/dev/null 2>&1; echo $?; }

[[ "${VICTORIA_LIB_ONLY:-}" == 1 ]] && return 0 2>/dev/null

# Private session bus: never take org.freedesktop.Notifications from the user.
if [[ -z "${VICTORIA_TEST_INNER:-}" ]]; then
    command -v dbus-run-session >/dev/null || { echo "dbus-run-session is required" >&2; exit 77; }
    export VICTORIA_TEST_INNER=1
    exec dbus-run-session -- "$0" "$@"
fi

find_bins
panel_args=(--bin "$BIN")
if [[ -n ${VICTORIA_TEST_SCREENSHOTS:-} ]]; then
    panel_args+=(--screens "$VICTORIA_TEST_SCREENSHOTS")
fi
python3 "$HERE/panels.py" "${panel_args[@]}" || exit 1
setup_env
trap cleanup EXIT

echo "victoria-shell acceptance ($BIN)"

# --- no daemon --------------------------------------------------------------
check "no daemon → exit 3 (legacy fallback)" 3 "$(ctl_code status)"

# --- startup and readiness ----------------------------------------------------
t0=$(date +%s%N)
if start_daemon; then
    ok "ready (headless) in $(( ($(date +%s%N) - t0) / 1000000 )) ms"
else
    ko "daemon not ready in 5 s"; cat "$T/daemon.log"; exit 1
fi
check "status exits 0 when ready" 0 "$(ctl_code status)"
check "socket mode 0600" 600 "$(stat -c %a "$SOCK")"
check "runtime dir mode 0700" 700 "$(stat -c %a "$(dirname "$SOCK")")"
"$DAEMON" 2>/dev/null
check "second instance refused" 1 $?

S=$("$CTL" status --json)
check "headless" true "$(jq_py 'd["headless"]' <<<"$S")"
check "notifications name owned" true "$(jq_py 'd["notifications"]["owned"]' <<<"$S")"
sleep 0.5
S=$("$CTL" status --json)
check "exactly 2 mmsg watch streams" 2 "$(jq_py 'd["mango"]["streams"]' <<<"$S")"
check "watch processes" 2 "$(grep -c '^watch ' "$MMSG_LOG")"
check "PiP already floating/overlay/global: no dispatch" no "$(grep -q 'client,63' "$MMSG_LOG" && echo yes || echo no)"
check "new tiled PiP: float, overlay, global, resize" 4 "$(grep -cE '^dispatch (togglefloating|toggleoverlay|toggleglobal|resizewin,560,315) client,70$' "$MMSG_LOG")"
check "new tiled PiP: bottom-right of DP-1" yes "$(grep -qE '^dispatch movewin,[0-9-]+,[0-9-]+ client,70$' "$MMSG_LOG" && echo yes || echo no)"
check "OAuth popup (pre-existing 61) not floated" no "$(grep -q 'client,61' "$MMSG_LOG" && echo yes || echo no)"
check "children: only the 2 streams (zero-fork telemetry)" 2 "$(jq_py 'd["children"]' <<<"$S")"
check "CAVA off without a visible bar" false "$(jq_py 'd["collectors"]["cava"]["active"]' <<<"$S")"
check "weather off (weatherOn with empty city)" false "$(jq_py 'd["collectors"]["weather"]["active"]' <<<"$S")"
check "v1 quick normalised (weatherOn false)" false "$("$CTL" get quick | jq_py 'd["quick"]["weatherOn"]')"

# --- handshake and exit codes ---------------------------------------------------
check "other display refused (denied → 5)" 5 "$(WAYLAND_DISPLAY=wayland-other VICTORIA_SOCKET="$SOCK" "$CTL" status >/dev/null 2>&1; echo $?)"
check "unknown operation → 3" 3 "$(ctl_code call shell.exec '{"cmd":"id"}')"
check "panel without a compositor → 3" 3 "$(ctl_code panel open control)"
check "logout-confirm stays legacy → 3" 3 "$(ctl_code session action logout-confirm)"
check "invalid tag → 2" 2 "$(ctl_code tag DP-3 10)"
check "invalid argument → 2" 2 "$(ctl_code call tag.action '{"output":"DP-3;x","index":1,"action":"view"}')"
check "usage error → 2" 2 "$(ctl_code frobnicate)"
check "stale revision → conflict 4" 4 "$(ctl_code config apply --base 0 --quick "$T/state/quick.json")"
python3 - "$SOCK" <<'EOF' && ok "64 KiB line limit closes the peer" || ko "64 KiB line limit"
import json, os, socket, sys
s = socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); s.settimeout(3)
s.sendall(json.dumps({"v":1,"id":1,"op":"hello","args":{"display":os.environ["WAYLAND_DISPLAY"]}}).encode() + b"\n")
s.recv(65536)
s.sendall(b"x" * 70000 + b"\n")
data = b""
while True:
    chunk = s.recv(65536)
    if not chunk: break
    data += chunk
assert b"too_large" in data, data
EOF

# --- configuration: v2 contracts, JSON Pointer errors, atomic apply ---------------
CFG=$("$CTL" get config)
REV=$(jq_py 'd["config"]["revision"]' <<<"$CFG")
jq_py 'd["config"]["settings"]' <<<"$CFG" >"$T/s.json"
python3 - "$T/s.json" <<'EOF'
import json, sys
p = sys.argv[1]; d = json.load(open(p)); d["bar_layout"]["left"][0]["module"] = "nope"; json.dump(d, open(p + ".bad", "w"))
EOF
OUT=$("$CTL" config validate --settings "$T/s.json.bad" 2>&1); code=$?
check "invalid settings → 2" 2 "$code"
check "diagnostic uses a JSON Pointer" yes "$(grep -q '/settings/bar_layout/left/0/module' <<<"$OUT" && echo yes || echo no)"
python3 - "$T/s.json" <<'EOF'
import json, sys
p = sys.argv[1]; d = json.load(open(p))
d["enable_mpris"] = False
for z in ("left", "center", "right"):
    d["bar_layout"][z] = [c for c in d["bar_layout"][z] if c["module"] not in ("mic", "audio")]
json.dump(d, open(p, "w"), indent=2)
EOF
check "apply (MPRIS off, no audio chips)" 0 "$(ctl_code config apply --base "$REV" --settings "$T/s.json")"
check "settings written as v2" 2 "$(jq_py 'd["schema_version"]' <"$T/mango/local/settings.json")"
check "v1 backup kept" yes "$([[ -f "$T/state/settings-v1.json" ]] && echo yes || echo no)"
check "no temporary files left" 0 "$(find "$T/mango/local" "$T/state" -name '*.tmp*' | wc -l)"
S=$("$CTL" status --json)
check "MPRIS off: collector inactive" false "$(jq_py 'd["collectors"]["mpris"]["active"]' <<<"$S")"
check "MPRIS off: media.action unavailable → 5" 5 "$(ctl_code media play-pause)"
"$CTL" lease media 1 >/dev/null 2>&1 &
LP=$!
sleep 0.4
check "MPRIS off: lease does not start it" false "$("$CTL" status --json | jq_py 'd["collectors"]["mpris"]["active"]')"
wait "$LP"
python3 -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["gaps"]=d.get("gaps",8)+1; json.dump(d,open(p+".gaps","w"))' "$T/s.json"
REV=$("$CTL" get config | jq_py 'd["config"]["revision"]')
check "appearance keys stay legacy → 3" 3 "$(ctl_code config apply --base "$REV" --settings "$T/s.json.gaps")"

# --- refcount 0 → 1 → 0 through a lease ------------------------------------------
S=$("$CTL" status --json)
check "audio idle without chip or lease" false "$(jq_py 'd["collectors"]["audio"]["active"]' <<<"$S")"
started0=$(jq_py 'd["collectors"]["audio"]["started"]' <<<"$S")
"$CTL" lease audio 1 >/dev/null 2>&1 &
LP=$!
sleep 0.4
check "lease 0 → 1 starts audio" true "$("$CTL" status --json | jq_py 'd["collectors"]["audio"]["active"]')"
wait "$LP"
sleep 0.2
S=$("$CTL" status --json)
check "lease 1 → 0 stops audio" false "$(jq_py 'd["collectors"]["audio"]["active"]' <<<"$S")"
check "audio mainloop thread joined" 0 "$(jq_py 'd["audio"]["threads"]' <<<"$S")"
check "one start per transition" $((started0 + 1)) "$(jq_py 'd["collectors"]["audio"]["started"]' <<<"$S")"
"$CTL" lease audio >/dev/null 2>&1 &
LP=$!
sleep 0.3
kill "$LP"; wait "$LP" 2>/dev/null
sleep 0.2
check "lease dropped when the client dies" false "$("$CTL" status --json | jq_py 'd["collectors"]["audio"]["active"]')"

# --- notifications -----------------------------------------------------------------
notify() {
    busctl --user call org.freedesktop.Notifications /org/freedesktop/Notifications \
        org.freedesktop.Notifications Notify 'susssasa{sv}i' "$1" 0 '' "$2" body 0 1 urgency y "$3" 0 | awk '{print $2}'
}
"$CTL" quick set dnd false >/dev/null
id=$(notify test hello 1)
check "Notify returns an id" yes "$([[ "$id" =~ ^[0-9]+$ ]] && echo yes || echo no)"
check "stored" 1 "$("$CTL" get notifications | jq_py 'len(d["notifications"])')"
id2=$(notify test replaced 1)
check "close by id" 0 "$(ctl_code notification close "$id")"
check "unknown id → 2" 2 "$(ctl_code notification close 999999)"
"$CTL" quick set dnd true >/dev/null
notify test critical 2 >/dev/null
check "DND keeps critical popups" yes "$("$CTL" get notifications | python3 -c 'import json,sys; d=json.load(sys.stdin)["notifications"]; print("yes" if any(e["urgency"]==2 and e["popup"] for e in d) else "no")')"
for i in $(seq 1 110); do notify flood "n$i" 1 >/dev/null; done
check "history capped at 100" 100 "$("$CTL" status --json | jq_py 'd["notifications"]["count"]')"
: "$id2"

# --- shutdown ------------------------------------------------------------------------
stop_daemon
check "SIGTERM → exit 0" 0 "${DSTATUS:-x}"
check "socket removed" no "$([[ -e "$SOCK" ]] && echo yes || echo no)"
sleep 0.2
check "watch streams terminated" 0 "$(pgrep -fc "$T/bin/mmsg" || true)"

echo "passed $pass, failed $fail"
[[ $fail -eq 0 ]]

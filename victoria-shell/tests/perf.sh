#!/usr/bin/env bash
# Performance budget of victoria-daemon, in the same isolated environment as
# acceptance.sh (headless, private D-Bus, fake mmsg).
#
#   tests/perf.sh                      measure with target/release
#   PERF_IDLE_S=30 tests/perf.sh       longer idle window
#
# Budgets (override with env): RSS_MAX_KIB, CPU_IDLE_MAX_PCT, THREADS_MAX,
# FDS_MAX, STATUS_P95_MAX_MS, DAEMON_MAX_BYTES, CTL_MAX_BYTES, PANELS_MAX_BYTES,
# SETTINGS_MAX_BYTES, SETTINGS_P95_MAX_MS, SETTINGS_PSS_MAX_KIB, SETTINGS_USS_MAX_KIB.
set -uo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)

if [[ -z "${VICTORIA_TEST_INNER:-}" ]]; then
    command -v dbus-run-session >/dev/null || { echo "dbus-run-session is required" >&2; exit 77; }
    export VICTORIA_TEST_INNER=1
    exec dbus-run-session -- "$0" "$@"
fi

VICTORIA_LIB_ONLY=1 source "$HERE/acceptance.sh"
if [[ -z "${VICTORIA_BIN:-}" ]]; then
    (cd "$ROOT" && cargo build --release --locked -q) || exit 1
    VICTORIA_BIN="$ROOT/target/release"
fi
find_bins
panel_args=(--bin "$BIN" --perf)
if [[ -n ${VICTORIA_TEST_TIMINGS:-} ]]; then
    panel_args+=(--timings "$VICTORIA_TEST_TIMINGS")
fi
python3 "$HERE/panels.py" "${panel_args[@]}" || exit 1
SETTINGS_PERF=$(mktemp)
python3 "$HERE/settings.py" --bin "$BIN" --perf --timings "$SETTINGS_PERF" >/dev/null || exit 1
setup_env
trap cleanup EXIT

RSS_MAX_KIB=${RSS_MAX_KIB:-32768}
CPU_IDLE_MAX_PCT=${CPU_IDLE_MAX_PCT:-0.5}
THREADS_MAX=${THREADS_MAX:-4}
FDS_MAX=${FDS_MAX:-48}
STATUS_P95_MAX_MS=${STATUS_P95_MAX_MS:-10}
DAEMON_MAX_BYTES=${DAEMON_MAX_BYTES:-12582912}
CTL_MAX_BYTES=${CTL_MAX_BYTES:-2097152}
PANELS_MAX_BYTES=${PANELS_MAX_BYTES:-12582912}
SETTINGS_MAX_BYTES=${SETTINGS_MAX_BYTES:-8388608}
SETTINGS_P95_MAX_MS=${SETTINGS_P95_MAX_MS:-30}
SETTINGS_PSS_MAX_KIB=${SETTINGS_PSS_MAX_KIB:-40960}
SETTINGS_USS_MAX_KIB=${SETTINGS_USS_MAX_KIB:-32768}
IDLE=${PERF_IDLE_S:-10}

budget() { # budget label value max
    if python3 -c "import sys; sys.exit(0 if float(sys.argv[1]) <= float(sys.argv[2]) else 1)" "$2" "$3"; then
        ok "$(printf '%-28s %12s  (max %s)' "$1" "$2" "$3")"
    else
        ko "$(printf '%-28s %12s  (max %s)' "$1" "$2" "$3")"
    fi
}

echo "victoria-shell perf ($BIN)"
budget "victoria-daemon bytes" "$(stat -c %s "$DAEMON")" "$DAEMON_MAX_BYTES"
budget "victoria-ctl bytes" "$(stat -c %s "$CTL")" "$CTL_MAX_BYTES"
budget "victoria-panels bytes" "$(stat -c %s "$BIN/victoria-panels")" "$PANELS_MAX_BYTES"
budget "victoria-settings bytes" "$(stat -c %s "$SETTINGS")" "$SETTINGS_MAX_BYTES"
sp() { python3 -c "import json,sys; print(round(json.load(open(sys.argv[1]))[sys.argv[2]], 2))" "$SETTINGS_PERF" "$1"; }
info_line() { printf '  info %-28s %12s\n' "$1" "$2"; }
info_line "settings commit p50 (ms)" "$(sp commit_p50)"
info_line "settings present p50 (ms)" "$(sp present_p50)"
budget "settings present p95 (ms)" "$(sp present_p95)" "$SETTINGS_P95_MAX_MS"
budget "settings/wallpaper PSS (KiB)" "$(sp pss_kb)" "$SETTINGS_PSS_MAX_KIB"
budget "settings/wallpaper USS (KiB)" "$(sp uss_kb)" "$SETTINGS_USS_MAX_KIB"
rm -f "$SETTINGS_PERF"

t0=$(date +%s%N)
start_daemon || { ko "daemon not ready"; exit 1; }
budget "time to ready (ms)" "$(( ($(date +%s%N) - t0) / 1000000 ))" 1500
sleep 1

ticks() { awk '{print $14 + $15}' "/proc/$DPID/stat"; }
hz=$(getconf CLK_TCK)
c0=$(ticks)
sleep "$IDLE"
c1=$(ticks)
budget "idle CPU % (${IDLE}s)" "$(python3 -c "print(round(($c1-$c0)/$hz/$IDLE*100, 3))")" "$CPU_IDLE_MAX_PCT"
budget "RSS (KiB)" "$(awk '/^VmRSS/{print $2}' "/proc/$DPID/status")" "$RSS_MAX_KIB"
budget "threads" "$(awk '/^Threads/{print $2}' "/proc/$DPID/status")" "$THREADS_MAX"
budget "open fds" "$(find "/proc/$DPID/fd" -mindepth 1 | wc -l)" "$FDS_MAX"
budget "children (streams only)" "$(pgrep -P "$DPID" | wc -l)" 3

# Request latency over one connection (200 status round trips).
p95=$(python3 - "$SOCK" <<'EOF'
import json, os, socket, sys, time
s = socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])
f = s.makefile("rwb")
def call(i, op, args=None):
    f.write(json.dumps({"v": 1, "id": i, "op": op, "args": args or {}}).encode() + b"\n"); f.flush()
    while True:
        m = json.loads(f.readline())
        if m.get("id") == i: return m
call(1, "hello", {"display": os.environ["WAYLAND_DISPLAY"], "role": "perf"})
lat = []
for i in range(2, 202):
    t = time.perf_counter(); call(i, "status"); lat.append((time.perf_counter() - t) * 1000)
lat.sort(); print(round(lat[int(len(lat) * 0.95)], 3))
EOF
)
budget "status p95 (ms)" "$p95" "$STATUS_P95_MAX_MS"

c0=$(ticks)
for _ in $(seq 1 50); do "$CTL" get monitors clients >/dev/null; done
c1=$(ticks)
budget "CPU ticks for 50 ctl calls" "$((c1 - c0))" 50

echo "passed $pass, failed $fail"
[[ $fail -eq 0 ]]

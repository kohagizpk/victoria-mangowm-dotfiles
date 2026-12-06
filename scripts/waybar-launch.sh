#!/usr/bin/env bash
# Waybar supervisor: one per session (flock), restarts quick crashes, and wires
# the readiness signal. The generated config contains a one-shot module that
# writes this launch's random token to the ready file once Waybar has created
# its modules; wait-for-bar.sh compares the token and checks Waybar is alive.
set -u
# shellcheck source=victoria-session.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/victoria-session.sh"
umask 077
victoria_prepare || exit 1
CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}"
mkdir -p "$CACHE_DIR" || exit 1
LOG="$CACHE_DIR/waybar.log"
STYLE="$victoria_root/local/current/waybar.css"
[[ -r "$STYLE" ]] || STYLE="$victoria_root/waybar/style.css"
exec 9>"$victoria_runtime/waybar-launcher.lock"
if ! flock -n 9; then
    # An existing supervisor already owns the bar; do not reload it.
    exit 0
fi
CONFIG_RUN="$(mktemp "$victoria_runtime/waybar-config.XXXXXXXX.jsonc")" || exit 1
child=""
cleanup() {
    if [[ -n "$child" ]]; then
        kill "$child" 2>/dev/null || true
        wait "$child" 2>/dev/null || true
    fi
    rm -f -- "$CONFIG_RUN" "$victoria_runtime/waybar.pid"
}
trap cleanup EXIT
trap 'exit 0' INT TERM
VICTORIA_READY_FILE="$victoria_runtime/waybar.ready"
VICTORIA_READY_TOKEN="$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
export VICTORIA_READY_FILE VICTORIA_READY_TOKEN
rm -f -- "$VICTORIA_READY_FILE"
printf '%s\n' "$VICTORIA_READY_TOKEN" > "$victoria_runtime/waybar.token"
python3 "$victoria_scripts/bar_config.py" "$CONFIG_RUN" || exit 1
code=1
for ((attempt=1; attempt<=5; attempt++)); do
    start=$SECONDS
    # The child must not inherit the supervisor's lock.
    waybar -c "$CONFIG_RUN" -s "$STYLE" 9>&- >>"$LOG" 2>&1 &
    child=$!
    victoria_record waybar "$child"
    wait "$child"
    code=$?
    child=""
    rm -f -- "$VICTORIA_READY_FILE"
    elapsed=$((SECONDS - start))
    printf '%s -- waybar exit=%s after %ss, attempt=%s\n' "$(date '+%F %T')" "$code" "$elapsed" "$attempt" >>"$LOG"
    [[ "$code" -eq 0 || "$code" -ge 128 || "$elapsed" -ge 5 ]] && break
    [[ "$attempt" -lt 5 ]] && sleep 1
done
exit "$code"

#!/usr/bin/env bash
# Wait until the bar of this session is *ready*, not merely started:
#   quickshell  the shell answers the `ready` IPC once every output has a bar
#               ("headless" when no output exists yet; surfaces follow hotplug)
#   waybar      the ready module wrote this launch's token and Waybar is alive
#   rust        victoria-ctl status succeeds (hello + services + first commit)
#
#   wait-for-bar.sh [rust|quickshell|waybar] [--timeout SECONDS]
# Exit: 0 ready, 1 timeout, 2 usage, 3 the bar process is gone.
set -u
# shellcheck source=victoria-session.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/victoria-session.sh"
backend=""
timeout="${VICTORIA_BAR_TIMEOUT:-20}"
while (($#)); do
    case "$1" in
        rust|quickshell|waybar) backend="$1"; shift ;;
        --timeout) timeout="${2:-}"; shift 2 ;;
        *) echo 'usage: wait-for-bar.sh [rust|quickshell|waybar] [--timeout SECONDS]' >&2; exit 2 ;;
    esac
done
[[ "$timeout" =~ ^[0-9]+([.][0-9]+)?$ ]] || { echo 'wait-for-bar: invalid timeout' >&2; exit 2; }
if [[ -z "$backend" ]]; then
    backend="$(cat "$victoria_runtime/bar.backend" 2>/dev/null || victoria_backend)"
fi

ready() {
    case "$backend" in
        quickshell)
            local answer
            answer="$(timeout 2 quickshell ipc -p "$victoria_root/quickshell" call bar ready 2>/dev/null)" || return 1
            [[ "$answer" == ready || "$answer" == headless ]] ;;
        waybar)
            local token written pid start
            read -r token < "$victoria_runtime/waybar.token" 2>/dev/null || return 1
            read -r written < "$victoria_runtime/waybar.ready" 2>/dev/null || return 1
            [[ -n "$token" && "$token" == "$written" ]] || return 1
            read -r pid start < <(victoria_recorded waybar) || return 1 ;;
        rust)
            timeout 2 victoria-ctl status >/dev/null 2>&1 ;;
    esac
}

gone() {
    # The launcher records itself before exec; once recorded, its death is final.
    [[ -r "$victoria_runtime/bar.pid" ]] && ! victoria_recorded bar >/dev/null
}

deadline=$(awk -v now="$(date +%s.%N)" -v t="$timeout" 'BEGIN { printf "%.3f", now + t }')
while :; do
    ready && exit 0
    if gone; then exit 3; fi
    awk -v now="$(date +%s.%N)" -v d="$deadline" 'BEGIN { exit !(now >= d) }' && exit 1
    sleep 0.1
done

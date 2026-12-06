#!/usr/bin/env bash
# Transactional bar switch for this Wayland session.
#
#   bar-switch.sh rust|quickshell|waybar
#
# 1. One switch at a time per session (flock); a second concurrent call waits
#    and then finds the target healthy.
# 2. The candidate is validated (binary and configuration) before anything stops.
# 3. Same healthy target: immediate success.
# 4. Stop only the recorded processes of the current bar (PID + start time),
#    hand the D-Bus notification name and the PiP watcher over, start the
#    candidate and wait for real readiness (not just a started process).
# 5. On failure: stop the candidate, restore the previous bar and its services,
#    report the diagnosis. The preference (local/bar-backend) is renamed into
#    place only after success. Every step is journaled in the state directory.
# Exit: 0 success, 1 rolled back, 2 usage, 4 busy, 5 candidate unavailable.
set -u
# shellcheck source=victoria-session.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/victoria-session.sh"
cd "$HOME" || exit 1
target="${1:-}"
case "$target" in rust|quickshell|waybar) ;; *) echo 'Usage: bar-switch.sh rust|quickshell|waybar' >&2; exit 2 ;; esac
victoria_prepare || exit 1
deadline="${VICTORIA_SWITCH_TIMEOUT:-5}"
journal="$victoria_state/bar-switch.journal"

log() { printf '%s %s\n' "$(date -u +%FT%TZ)" "$*" >>"$journal"; }
say() { printf 'bar-switch: %s\n' "$*" >&2; }

exec 7>"$victoria_runtime/bar-switch.lock"
if ! flock -w 30 7; then
    say 'another bar switch is still running'
    exit 4
fi

validate() {
    case "$1" in
        rust)
            command -v victoria-daemon >/dev/null 2>&1 && command -v victoria-ctl >/dev/null 2>&1 ||
                { say 'the Rust backend is not installed (victoria-daemon, victoria-ctl); current bar preserved'; return 1; } ;;
        quickshell)
            command -v quickshell >/dev/null 2>&1 && quickshell --version >/dev/null 2>&1 ||
                { say 'quickshell cannot start; current bar preserved'; return 1; }
            [[ -r "$victoria_root/quickshell/shell.qml" ]] ||
                { say "missing $victoria_root/quickshell/shell.qml; current bar preserved"; return 1; } ;;
        waybar)
            command -v waybar >/dev/null 2>&1 && waybar --version >/dev/null 2>&1 ||
                { say 'Waybar cannot start; repair its packages first. Current bar preserved.'; return 1; }
            python3 "$victoria_scripts/bar_config.py" --check >/dev/null 2>&1 ||
                { say 'the Waybar configuration is invalid; current bar preserved'; return 1; } ;;
    esac
}

stop_bar() { # backend: registered processes first, then this session's exact command lines
    victoria_stop_role waybar
    victoria_stop_role bar
    case "$1" in
        quickshell)
            victoria_stop_matching "quickshell .*-p $victoria_root/quickshell( |$)" ;;
        waybar)
            victoria_stop_matching "bash $victoria_scripts/waybar-launch\.sh"
            victoria_stop_matching "waybar -c $victoria_runtime/waybar-config\." ;;
        rust)
            victoria_stop_matching '(^|/)victoria-daemon( |$)' ;;
    esac
    rm -f -- "$victoria_runtime/bar.backend" "$victoria_runtime/waybar.ready"
}

handoff() { # entering backend
    case "$1" in
        quickshell|rust)
            # They own org.freedesktop.Notifications and the OSD themselves.
            victoria_stop_role notifications
            victoria_stop_role osd ;;
    esac
    if [[ "$1" == rust ]]; then
        # The daemon takes over PiP before the event stream is released.
        victoria_stop_matching 'popup-pip-watcher\.py'
    elif [[ -r "$victoria_scripts/popup-pip-watcher.py" ]] && command -v mmsg >/dev/null 2>&1 &&
         [[ -z "$(victoria_session_pids 'popup-pip-watcher\.py')" ]]; then
        victoria_detach python3 "$victoria_scripts/popup-pip-watcher.py"
    fi
}

start_bar() { # backend
    victoria_detach bash "$victoria_scripts/bar-launch.sh" "$1"
    bash "$victoria_scripts/wait-for-bar.sh" "$1" --timeout "$deadline"
}

validate "$target" || exit 5
previous="$(victoria_backend)"
running="$(cat "$victoria_runtime/bar.backend" 2>/dev/null || true)"
if [[ "$running" == "$target" ]] && bash "$victoria_scripts/wait-for-bar.sh" "$target" --timeout 1; then
    [[ "$previous" == "$target" ]] || victoria_set_backend "$target"
    log "noop $target healthy"
    echo "Bar: $target (already running)"
    exit 0
fi
[[ -n "$running" ]] || running="$previous"

log "begin from=$running to=$target"
stop_bar "$running"
log "stopped $running"
handoff "$target"
if start_bar "$target"; then
    victoria_set_backend "$target"
    log "done $target"
    echo "Bar: $target"
    exit 0
fi
code=$?
reason=$([[ $code -eq 3 ]] && echo 'the bar exited during startup' || echo "not ready after ${deadline}s")
say "$target failed: $reason (log: $victoria_runtime/bar.log); restoring $running"
log "failed $target code=$code"
stop_bar "$target"
handoff "$running"
if start_bar "$running"; then
    log "rolled-back $running"
else
    log "rollback-not-ready $running"
    say "the previous bar ($running) did not report ready either; check $victoria_runtime/bar.log"
fi
exit 1

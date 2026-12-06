# shellcheck shell=bash
# Shared helpers for the bar launch/switch scripts. Source, do not execute.
#
# Every bar process Victoria starts is recorded as "<role> <pid> <starttime>"
# under the per-session runtime directory. Only recorded processes, or
# processes of *this* Wayland session matching an exact Victoria command line
# (installations older than these records), are ever stopped.

# Login sessions often start without ~/.local/bin in PATH; the Rust shell
# (installer/deploy.py rust) links victoria-ctl/daemon/panels/settings there.
case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) PATH="$HOME/.local/bin:$PATH"; export PATH ;; esac

victoria_root="$HOME/.config/mango"
# The scripts next to this library (the deployed tree, or a checkout under test).
victoria_scripts="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
victoria_display="$(printf '%s' "${WAYLAND_DISPLAY:-no-display}" | tr -c 'A-Za-z0-9_.-' '_')"
victoria_runtime="${XDG_RUNTIME_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}}/victoria/$victoria_display"
victoria_state="${XDG_STATE_HOME:-$HOME/.local/state}/victoria"
victoria_uid="$(id -u)"

victoria_prepare() {
    (umask 077; mkdir -p -- "$victoria_runtime" "$victoria_state")
}

# Field 22 of /proc/PID/stat; the command name may contain spaces or ')'.
victoria_starttime() {
    local stat rest
    read -r stat < "/proc/$1/stat" 2>/dev/null || return 1
    rest="${stat##*) }"
    # shellcheck disable=SC2086
    set -- $rest
    printf '%s\n' "${20}"
}

victoria_alive() { # pid starttime
    [[ -n "${1:-}" && -n "${2:-}" ]] || return 1
    [[ "$(victoria_starttime "$1" 2>/dev/null)" == "$2" ]]
}

victoria_record() { # role pid
    local start
    start="$(victoria_starttime "$2")" || return 1
    printf '%s %s %s\n' "$1" "$2" "$start" > "$victoria_runtime/$1.pid.tmp" &&
        mv -f -- "$victoria_runtime/$1.pid.tmp" "$victoria_runtime/$1.pid"
}

victoria_recorded() { # role -> "pid starttime" when alive
    local role pid start
    [[ -r "$victoria_runtime/$1.pid" ]] || return 1
    read -r role pid start < "$victoria_runtime/$1.pid" || return 1
    [[ "$role" == "$1" ]] && victoria_alive "$pid" "$start" || return 1
    printf '%s %s\n' "$pid" "$start"
}

# PIDs of this user, this Wayland session, whose command line matches an ERE.
victoria_session_pids() {
    local pid
    for pid in $(pgrep -u "$victoria_uid" -f "$1" 2>/dev/null); do
        [[ "$pid" == "$$" || "$pid" == "$BASHPID" ]] && continue
        if [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
            tr '\0' '\n' < "/proc/$pid/environ" 2>/dev/null | grep -qxF "WAYLAND_DISPLAY=$WAYLAND_DISPLAY" || continue
        fi
        printf '%s\n' "$pid"
    done
}

# Wait for a process to exit (event based through tail --pid), then KILL.
victoria_stop_pid() { # pid starttime [seconds]
    local pid="$1" start="$2" deadline="${3:-3}"
    victoria_alive "$pid" "$start" || return 0
    kill -TERM "$pid" 2>/dev/null || return 0
    timeout "$deadline" tail --pid="$pid" -f /dev/null 2>/dev/null
    if victoria_alive "$pid" "$start"; then
        kill -KILL "$pid" 2>/dev/null
        timeout 1 tail --pid="$pid" -f /dev/null 2>/dev/null
    fi
    ! victoria_alive "$pid" "$start"
}

victoria_stop_role() { # role
    local pid start
    if read -r pid start < <(victoria_recorded "$1"); then
        victoria_stop_pid "$pid" "$start" || return 1
    fi
    rm -f -- "$victoria_runtime/$1.pid"
}

victoria_stop_matching() { # ERE
    local pid start
    for pid in $(victoria_session_pids "$1"); do
        start="$(victoria_starttime "$pid")" || continue
        victoria_stop_pid "$pid" "$start"
    done
}

# Free org.freedesktop.Notifications and the OSD for a bar that serves them itself
# (Rust or Quickshell). Besides the recorded daemons this stops ones nobody recorded,
# e.g. a swaync that D-Bus activation started from /usr/bin.
victoria_free_notifications() {
    local pid comm start
    victoria_stop_role notifications
    victoria_stop_role osd
    victoria_stop_matching '^([^ ]*/)?(swaync|dunst|mako|swayosd-server)( |$)'
    for _ in {1..20}; do
        pid="$(busctl --user status org.freedesktop.Notifications 2>/dev/null | sed -n 's/^PID=//p')"
        [[ -n "$pid" ]] || return 0
        comm="$(cat "/proc/$pid/comm" 2>/dev/null)"
        case "$comm" in
            swaync|dunst|mako)
                start="$(victoria_starttime "$pid")" && victoria_stop_pid "$pid" "$start" ;;
            *) return 0 ;; # a bar (or something else we do not own) holds the name
        esac
        sleep 0.1
    done
}

victoria_backend() {
    local value
    value="$(cat "$victoria_root/local/bar-backend" 2>/dev/null)"
    case "$value" in rust|quickshell|waybar) printf '%s\n' "$value" ;; *) printf 'quickshell\n' ;; esac
}

victoria_set_backend() { # backend; rename only after success
    mkdir -p -- "$victoria_root/local" &&
        printf '%s\n' "$1" > "$victoria_root/local/.bar-backend.tmp" &&
        mv -f -- "$victoria_root/local/.bar-backend.tmp" "$victoria_root/local/bar-backend"
}

# Start detached, without inheriting the caller's lock descriptors.
victoria_detach() {
    setsid -f "$@" </dev/null >>"$victoria_runtime/bar.log" 2>&1 7>&- 8>&- 9>&-
}

#!/usr/bin/env bash
# Start the selected bar once for this Wayland session and become it (exec).
#
#   bar-launch.sh [--login] [rust|quickshell|waybar]
#
# --login first restores the wallpaper and palette (autostart.sh). Without a
# backend argument the persisted choice in local/bar-backend is used. The
# process records itself (PID + start time) before exec, so bar-switch.sh can
# stop exactly this instance; a second launch while it runs is a no-op.
set -u
# shellcheck source=victoria-session.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/victoria-session.sh"
# Apps opened from the bar inherit its working directory.
cd "$HOME" || exit 1
login=0
if [[ "${1:-}" == --login ]]; then login=1; shift; fi
backend="${1:-$(victoria_backend)}"
case "$backend" in rust|quickshell|waybar) ;; *) echo 'usage: bar-launch.sh [--login] [rust|quickshell|waybar]' >&2; exit 2 ;; esac
victoria_prepare

if ((login)); then
    bash "$victoria_scripts/wallpaper-start.sh" >>"$victoria_runtime/bar.log" 2>&1 ||
        printf '%s wallpaper restore failed; keeping the bar start\n' "$(date '+%F %T')" >>"$victoria_runtime/bar.log"
fi

# The Rust backend is used only when its binaries are installed (package 3B);
# otherwise the legacy Quickshell bar is chosen explicitly.
if [[ "$backend" == rust ]] && ! { command -v victoria-daemon >/dev/null 2>&1 && command -v victoria-ctl >/dev/null 2>&1; }; then
    printf '%s rust backend not installed; using quickshell\n' "$(date '+%F %T')" >>"$victoria_runtime/bar.log"
    backend=quickshell
fi
if [[ "$backend" == quickshell ]] && ! command -v quickshell >/dev/null 2>&1; then
    backend=waybar
fi

exec 8>"$victoria_runtime/bar-launch.lock"
flock 8
if victoria_recorded bar >/dev/null; then
    exit 0  # This session already has a bar; bar-switch.sh replaces it.
fi
victoria_record bar "$$" || exit 1
printf '%s\n' "$backend" > "$victoria_runtime/bar.backend"
exec 8>&-

case "$backend" in
    rust)
        exec victoria-daemon ;;
    quickshell)
        # Quickshell serves notifications and the OSD: free the D-Bus name it needs.
        victoria_stop_role notifications
        victoria_stop_role osd
        victoria_stop_matching '^(swaync|dunst|mako|swayosd-server)( |$)'
        for _ in {1..20}; do
            busctl --user status org.freedesktop.Notifications >/dev/null 2>&1 || break
            sleep 0.1
        done
        # Quickshell binds PipeWire once at startup; wait (max 10 s) for its socket
        # at login so volume and microphone never start as "-".
        runtime="${XDG_RUNTIME_DIR:-/run/user/$victoria_uid}"
        for _ in {1..50}; do
            [[ -S "$runtime/pipewire-0" ]] && break
            sleep 0.2
        done
        export QT_QUICK_CONTROLS_STYLE=Basic
        # Software scene graph: ~100 MB less RAM than OpenGL for a mostly static bar.
        export QT_QUICK_BACKEND=software
        exec quickshell --no-duplicate -p "$victoria_root/quickshell" --no-color ;;
    waybar)
        # Waybar has no notification daemon or OSD of its own.
        if ! victoria_recorded notifications >/dev/null && command -v swaync >/dev/null 2>&1 &&
           ! busctl --user status org.freedesktop.Notifications >/dev/null 2>&1; then
            victoria_detach sh -c 'echo "notifications $$ $(cut -d" " -f22 /proc/$$/stat)" > "$1"; shift; exec "$@"' \
                sh "$victoria_runtime/notifications.pid" env GSK_RENDERER=cairo swaync
        fi
        if ! victoria_recorded osd >/dev/null && command -v swayosd-server >/dev/null 2>&1 &&
           [[ -z "$(victoria_session_pids '^swayosd-server( |$)')" ]]; then
            victoria_detach sh -c 'echo "osd $$ $(cut -d" " -f22 /proc/$$/stat)" > "$1"; shift; exec "$@"' \
                sh "$victoria_runtime/osd.pid" swayosd-server
        fi
        exec bash "$victoria_scripts/waybar-launch.sh" ;;
esac

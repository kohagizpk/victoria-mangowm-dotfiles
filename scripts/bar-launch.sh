#!/usr/bin/env bash
# Choose the bar explicitly; keep the original Waybar launcher as fallback.
set -eu
root="$HOME/.config/mango"
choice="$(cat "$root/local/bar-backend" 2>/dev/null || echo quickshell)"
uid="$(id -u)"
if [[ "$choice" == waybar ]] || ! command -v quickshell >/dev/null; then
    # Waybar has no notification daemon or OSD of its own.
    pgrep -u "$uid" -x swaync >/dev/null || GSK_RENDERER=cairo swaync >/dev/null 2>&1 &
    pgrep -u "$uid" -x swayosd-server >/dev/null || swayosd-server >/dev/null 2>&1 &
    exec bash "$root/scripts/waybar-launch.sh"
fi
# Quickshell serves notifications and the OSD; free the D-Bus name for it
# (dunst/swaync can be D-Bus activated while the bar restarts).
for proc in swaync dunst mako swayosd-server; do
    pkill -u "$uid" -x "$proc" 2>/dev/null || true
done
for _ in {1..20}; do
    pgrep -u "$uid" -x 'swaync|dunst|mako|swayosd-server' >/dev/null || break
    sleep 0.1
done
export QT_QUICK_CONTROLS_STYLE=Basic
# Software scene graph: ~100 MB less RAM than OpenGL for a mostly static bar.
export QT_QUICK_BACKEND=software
exec quickshell --no-duplicate -p "$root/quickshell" --no-color

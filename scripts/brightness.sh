#!/bin/sh
# Brightness keys. Usage: brightness.sh up|down
if pgrep -x swayosd-server >/dev/null; then
    case "$1" in
        up)   swayosd-client --brightness +2 ;;
        down) swayosd-client --brightness -2 ;;
        *)    exit 2 ;;
    esac
    exit 0
fi
command -v brightnessctl >/dev/null || exit 0
case "$1" in
    up)   brightnessctl -q set 2%+ ;;
    down) brightnessctl -q set 2%- ;;
    *)    exit 2 ;;
esac
# Show the bar's OSD with the new level (0..1): the Rust daemon through
# victoria-ctl, otherwise Quickshell. Waybar has no OSD of its own.
level=$(brightnessctl -m 2>/dev/null | awk -F, '{gsub("%","",$4); if ($4 != "") print $4/100}')
[ -n "$level" ] || exit 0
backend=$(cat "$HOME/.config/mango/local/bar-backend" 2>/dev/null || echo quickshell)
case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) PATH="$HOME/.local/bin:$PATH" ;; esac
if [ "$backend" = rust ] && command -v victoria-ctl >/dev/null 2>&1; then
    victoria-ctl osd brightness "$level" >/dev/null 2>&1 && exit 0
fi
quickshell ipc -p "$HOME/.config/mango/quickshell" call bar osd brightness "$level" >/dev/null 2>&1 || true

#!/usr/bin/env bash
cd "$HOME"  # launched apps inherit the working directory
set -eu
root="$HOME/.config/mango"
case "${1:-}" in quickshell|waybar) ;; *) echo 'Usage: bar-switch.sh quickshell|waybar' >&2; exit 2;; esac
# Check the target binary before removing the currently working bar.
if [[ "$1" == waybar ]]; then
    waybar --version >/dev/null || { echo 'Waybar cannot start; repair its packages first. Current bar preserved.' >&2; exit 1; }
else
    quickshell --version >/dev/null
fi
uid="$(id -u)"
mkdir -p "$root/local" "$HOME/.cache"
printf '%s\n' "$1" > "$root/local/bar-backend"
quickshell -p "$root/quickshell" kill 2>/dev/null || true
pkill -u "$uid" -x waybar || true
# Let previous bars release their locks before starting another bar.
for _ in {1..25}; do
    pgrep -u "$uid" -x waybar >/dev/null || pgrep -u "$uid" -f "quickshell.*$root/quickshell" >/dev/null || break
    sleep 0.1
done
if [[ "$1" == quickshell ]]; then
    for proc in swaync dunst mako swayosd-server; do
        pkill -u "$uid" -x "$proc" 2>/dev/null || true
    done
    for _ in {1..20}; do
        pgrep -u "$uid" -x 'swaync|dunst|mako|swayosd-server' >/dev/null || break
        sleep 0.1
    done
    QT_QUICK_CONTROLS_STYLE=Basic QT_QUICK_BACKEND=software quickshell --no-duplicate -p "$root/quickshell" -d --no-color
else
    pgrep -u "$uid" -x swaync >/dev/null || (GSK_RENDERER=cairo setsid -f swaync >/dev/null 2>&1)
    pgrep -u "$uid" -x swayosd-server >/dev/null || (setsid -f swayosd-server >/dev/null 2>&1)
    python3 - <<'PYLAUNCH'
from pathlib import Path
import subprocess
home = Path.home()
with (home / '.cache/victoria-bar.log').open('ab') as log:
    subprocess.Popen(['bash', str(home / '.config/mango/scripts/waybar-launch.sh')],
                     stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
PYLAUNCH
fi

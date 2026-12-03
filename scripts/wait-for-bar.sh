#!/bin/sh
# Block until the bar is ready to host tray icons (Quickshell answers IPC, or
# Waybar is running), at most ~20 s. Used by autostart.sh for startup apps.
root="$HOME/.config/mango"
i=0
while [ "$i" -lt 100 ]; do
    if command -v quickshell >/dev/null 2>&1 &&
        quickshell ipc -p "$root/quickshell" call bar lockStatus >/dev/null 2>&1; then
        # Give the tray watcher a moment after the first IPC answer.
        sleep 1
        exit 0
    fi
    pgrep -u "$(id -u)" -x waybar >/dev/null 2>&1 && { sleep 1; exit 0; }
    sleep 0.2
    i=$((i + 1))
done
exit 0

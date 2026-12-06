#!/bin/sh
# Startup apps, launched once per login by autostart.sh and then exiting.
# Waits for the bar's readiness event first: tray icons (Discord, Spotify, ...)
# register with the bar's StatusNotifier watcher and are lost if it is not up.
root="$HOME/.config/mango"
scripts="$root/scripts"
cd "$HOME" || exit 1
start() { setsid -f "$@" </dev/null >/dev/null 2>&1; }

# Ready, timeout or no bar at all: the apps still start (exit code ignored).
bash "$scripts/wait-for-bar.sh" >/dev/null 2>&1

if [ -r "$root/apps.conf" ]; then
    # apps.conf is written by the installer with KEY=0/1 and a browser name only.
    START_DISCORD=0 START_SPOTIFY=0 START_BROWSER=0 BROWSER_COMMAND=
    while IFS='=' read -r key value; do
        case "$key" in
            START_DISCORD|START_SPOTIFY|START_BROWSER)
                case "$value" in 0|1) eval "$key=\$value" ;; esac ;;
            BROWSER_COMMAND)
                case "$value" in helium-browser|firefox|brave) BROWSER_COMMAND=$value ;; esac ;;
        esac
    done < "$root/apps.conf"
    [ "$START_DISCORD" = 1 ] && start discord --enable-features=UseOzonePlatform,WebRTCPipeWireCapturer --ozone-platform=wayland
    [ "$START_SPOTIFY" = 1 ] && start sh "$scripts/spotify-launch.sh"
    [ "$START_BROWSER" = 1 ] && [ -n "$BROWSER_COMMAND" ] && start "$BROWSER_COMMAND"
fi
# Personal startup commands stay outside managed files.
if [ -r "$root/local/autostart.sh" ]; then
    start sh "$root/local/autostart.sh"
fi
exit 0

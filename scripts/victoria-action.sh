#!/usr/bin/env bash
# Session action dispatcher: one entry point for binds, bars and menus.
#
#   victoria-action.sh <action> [argument]
#
# With the Rust backend selected (local/bar-backend = rust) the action goes to
# victoria-ctl first. victoria-ctl exits 3 when no daemon answers; only then,
# and for actions it does not implement yet, the legacy implementation runs
# (Quickshell IPC, then the GTK/Rofi tools). Settings and the wallpaper
# picker are victoria-settings, through the daemon or standalone. Other victoria-ctl codes are final:
# 0 success, 2 invalid usage, 4 conflict, 5 resource unavailable.
# Nothing here evaluates text as shell code.
set -u
# Login sessions often start without ~/.local/bin in PATH; the Rust shell
# (installer/deploy.py rust) links victoria-ctl/daemon/panels/settings there.
case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) PATH="$HOME/.local/bin:$PATH"; export PATH ;; esac
root="$HOME/.config/mango"
scripts="$root/scripts"
current="$root/local/current"
cd "$HOME" || exit 1

usage() {
    echo 'usage: victoria-action.sh settings [page] | control | shortcuts | setup | launcher | clipboard' >&2
    echo '       | mixer | lock | logout-confirm | focus | performance | terminal | browser' >&2
    echo '       | suspend | screen-off | screen-on | idle-restart | wallpaper' >&2
    exit 2
}

action="${1:-}"
argument="${2:-}"
[[ -n "$action" ]] || usage
case "$action" in
    settings|control|shortcuts|setup|launcher|clipboard|mixer|lock|logout-confirm|focus|performance|terminal|browser|suspend|screen-off|screen-on|idle-restart|wallpaper) ;;
    *) usage ;;
esac
# A page name is a plain identifier; never pass anything else along.
[[ -z "$argument" || "$argument" =~ ^[a-z][a-z0-9_-]{0,31}$ ]] || usage

backend="$(cat "$root/local/bar-backend" 2>/dev/null || echo quickshell)"

# ---------- Rust backend (package 3B+) ----------
if [[ "$backend" == rust ]] && command -v victoria-ctl >/dev/null 2>&1; then
    rust=()
    case "$action" in
        settings)       rust=(panel open settings ${argument:+--view "$argument"}) ;;
        shortcuts|setup) rust=(panel open settings --view "$action") ;;
        control)        rust=(panel open control) ;;
        launcher)       rust=(panel open launcher) ;;
        clipboard)      rust=(panel open clipboard) ;;
        mixer)          rust=(panel open mixer) ;;
        wallpaper)      rust=(panel open wallpaper) ;;
        lock|logout-confirm|suspend|screen-off|screen-on|idle-restart) rust=(session action "$action") ;;
    esac
    if ((${#rust[@]})); then
        victoria-ctl "${rust[@]}"
        code=$?
        # 3: no daemon, or the panel is not installed. Settings and the
        # wallpaper picker also run standalone (they read settings.json and
        # local/current directly); otherwise fall through to the legacy tools.
        [[ "$code" -eq 3 ]] || exit "$code"
        if command -v victoria-settings >/dev/null 2>&1; then
            case "$action" in
                wallpaper) exec victoria-settings --wallpaper ;;
                settings) exec victoria-settings ${argument:+--view "$argument"} ;;
                shortcuts|setup) exec victoria-settings --view "$action" ;;
            esac
        fi
    fi
fi

# ---------- Legacy implementation (Quickshell / Waybar) ----------
ipc() {
    [[ "$backend" != waybar ]] && command -v quickshell >/dev/null 2>&1 &&
        quickshell ipc -p "$root/quickshell" call bar "$@" >/dev/null 2>&1
}
first() {
    local candidate
    for candidate in "$@"; do
        [[ -e "$candidate" ]] && { printf '%s\n' "$candidate"; return 0; }
    done
    printf '%s\n' "$1"
}
app_choice() {
    # local/current/apps.env holds TERMINAL=/BROWSER= chosen in Setup.
    local key="$1" fallback="$2" value="" line
    shift 2
    if [[ -r "$current/apps.env" ]]; then
        while IFS= read -r line; do
            [[ "$line" == "$key="* ]] && value="${line#*=}"
        done < "$current/apps.env"
    fi
    local allowed
    for allowed in "$@"; do
        if [[ "$value" == "$allowed" ]] && command -v "$value" >/dev/null 2>&1; then
            printf '%s\n' "$value"; return 0
        fi
    done
    command -v "$fallback" >/dev/null 2>&1 && { printf '%s\n' "$fallback"; return 0; }
    for allowed in "$@"; do
        command -v "$allowed" >/dev/null 2>&1 && { printf '%s\n' "$allowed"; return 0; }
    done
    return 1
}

case "$action" in
    launcher)
        ipc launcher || exec rofi -show drun -theme "$(first "$current/rofi.rasi" "$root/config/rofi/theme.rasi")" ;;
    clipboard)
        ipc clipboard || exec python3 "$scripts/clipboard-picker.py" ;;
    control)
        ipc controlCenter || exec python3 "$scripts/control-center.py" --gtk ;;
    mixer)
        ipc toggle audio || exec python3 "$scripts/audio-mixer.py" output ;;
    shortcuts)
        ipc settings shortcuts || exec python3 "$scripts/victoria-controls.py" --shortcuts --gtk ;;
    setup)
        ipc settings setup || exec python3 "$scripts/victoria-controls.py" --setup --gtk ;;
    settings)
        ipc settings "${argument:-appearance}" || exec python3 "$scripts/victoria-controls.py" --gtk ;;
    focus)
        exec python3 "$scripts/victoria-controls.py" --focus ;;
    performance|lock|suspend|screen-off|screen-on|idle-restart)
        exec python3 "$scripts/session-controls.py" "$action" ;;
    wallpaper)
        exec bash "$scripts/wallpaper-picker.sh" ;;
    logout-confirm)
        # One confirmation dialog, themed by the current generation.
        if pgrep -u "$(id -u)" -x wlogout >/dev/null 2>&1; then exit 0; fi
        command -v wlogout >/dev/null 2>&1 || {
            command -v notify-send >/dev/null 2>&1 && notify-send -a Victoria 'Sign out' 'Install wlogout to confirm signing out.'
            exit 5
        }
        layout="$(first "$current/wlogout/layout" "$root/config/wlogout/layout")"
        style="$(first "$current/wlogout/style.css" "$root/config/wlogout/style.css")"
        exec wlogout -l "$layout" -C "$style" ;;
    terminal)
        terminal="$(app_choice TERMINAL kitty kitty foot alacritty wezterm ghostty)" || exit 5
        exec "$terminal" ;;
    browser)
        browser="$(app_choice BROWSER helium-browser firefox helium-browser brave chromium zen-browser librewolf)" || exit 5
        exec "$browser" ;;
esac

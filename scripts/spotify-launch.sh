#!/bin/sh
# One resolver for Spotify-like players, used by the Super+S bind, autostart
# and the installer. The installed choice wins; both app_ids are covered by
# rule.conf. Override with SPOTIFY_COMMAND=spotify|spotifast in local/env.conf.
#   spotify-launch.sh            start (or focus) the player
#   spotify-launch.sh --resolve  print the command that would run; exit 1 if none
pick() {
    case "${SPOTIFY_COMMAND:-}" in
        spotify|spotifast)
            command -v "$SPOTIFY_COMMAND" >/dev/null 2>&1 && { echo "$SPOTIFY_COMMAND"; return 0; } ;;
    esac
    choice="$HOME/.config/mango/apps.conf"
    if [ -r "$choice" ]; then
        preferred=$(sed -n 's/^SPOTIFY_COMMAND=\(spotify\|spotifast\)$/\1/p' "$choice" | tail -n 1)
        if [ -n "$preferred" ] && command -v "$preferred" >/dev/null 2>&1; then
            echo "$preferred"; return 0
        fi
    fi
    # Spotifast is only installed deliberately; prefer it when both exist.
    for candidate in spotifast spotify; do
        command -v "$candidate" >/dev/null 2>&1 && { echo "$candidate"; return 0; }
    done
    return 1
}
player=$(pick) || {
    [ "${1:-}" = --resolve ] && exit 1
    command -v notify-send >/dev/null 2>&1 &&
        notify-send -a Victoria 'Spotify' 'Neither spotify nor spotifast is installed.'
    exit 1
}
[ "${1:-}" = --resolve ] && { echo "$player"; exit 0; }
cd "$HOME" || exit 1
exec "$player"

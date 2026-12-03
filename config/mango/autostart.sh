#!/bin/sh
# ~/.config/mango/autostart.sh — chamado pelo exec_once do config.conf

# ---------- Ambiente ----------
export LANG=C.UTF-8
export LC_ALL=C.UTF-8
export LANGUAGE=en
export LC_MESSAGES=C.UTF-8
export LC_TIME=C.UTF-8
export GTK_THEME=Materia-dark-compact
export QT_STYLE_OVERRIDE=kvantum
export XCURSOR_THEME=VictoriaScaled-Samuel-Noticias-Cursor-24
export XCURSOR_SIZE=24
export XDG_CURRENT_DESKTOP=wlroots
export XDG_SESSION_TYPE=wayland

dbus-update-activation-environment \
    LANG LC_ALL LANGUAGE LC_MESSAGES LC_TIME \
    GTK_THEME \
    QT_STYLE_OVERRIDE \
    WAYLAND_DISPLAY \
    XDG_CURRENT_DESKTOP \
    XDG_SESSION_TYPE \
    XCURSOR_THEME \
    XCURSOR_SIZE


# ---------- Áudio ----------
uid=$(id -u)
# systemd distros (Arch, CachyOS, Fedora) socket-activate PipeWire as user units:
# starting a second, unmanaged copy here leaves two daemons fighting and no
# default device. Only start them by hand where no user unit exists (dinit/OpenRC).
if command -v systemctl >/dev/null 2>&1 && systemctl --user cat pipewire.service >/dev/null 2>&1; then
    systemctl --user start pipewire.socket pipewire-pulse.socket wireplumber.service >/dev/null 2>&1 &
else
    pgrep -u "$uid" -x pipewire >/dev/null || pipewire &
    pgrep -u "$uid" -x wireplumber >/dev/null || wireplumber &
    pgrep -u "$uid" -x pipewire-pulse >/dev/null || pipewire-pulse &
fi

# ---------- Desktop portals ----------
# D-Bus activates portals on demand with the environment imported above.
# Do not kill/restart them or block login with fixed sleeps.

# ---------- Script pessoal (opcional) ----------
[ -f "$HOME/.local/bin/fix-volume.sh" ] && bash "$HOME/.local/bin/fix-volume.sh" &

# ---------- Wallpaper (awww restaura o último; wallust gera as cores) ----------
(
    bash "$HOME/.config/mango/scripts/wallpaper-start.sh"
    bash "$HOME/.config/mango/scripts/bar-launch.sh"
) &

# ---------- Barra, notificações e OSD ----------
# Notifications and the volume OSD come from the bar: Quickshell draws its own;
# bar-launch.sh starts swaync + swayosd only for Waybar.

# ---------- Clipboard ----------
uid=$(id -u)
if command -v wl-clip-persist >/dev/null 2>&1; then
    pgrep -u "$uid" -x wl-clip-persist >/dev/null || wl-clip-persist --clipboard regular --reconnect-tries 0 >/dev/null 2>&1 &
fi
if command -v wl-paste >/dev/null 2>&1 && command -v cliphist >/dev/null 2>&1; then
    pgrep -u "$uid" -f 'wl-paste --type text --watch cliphist store' >/dev/null || wl-paste --type text --watch cliphist store >/dev/null 2>&1 &
    pgrep -u "$uid" -f 'wl-paste --type image --watch cliphist store' >/dev/null || wl-paste --type image --watch cliphist store >/dev/null 2>&1 &
fi

# ---------- Serviços auxiliares ----------
# autenticação gráfica (pkexec etc.)
if command -v xfce-polkit >/dev/null 2>&1; then
    pgrep -u "$uid" -x xfce-polkit >/dev/null || xfce-polkit >/dev/null 2>&1 &
elif [ -x /usr/lib/xfce-polkit/xfce-polkit ]; then
    pgrep -u "$uid" -f xfce-polkit >/dev/null || /usr/lib/xfce-polkit/xfce-polkit >/dev/null 2>&1 &
else
    # polkit-gnome is in the official repos (xfce-polkit is AUR-only).
    for agent in /usr/lib/polkit-gnome/polkit-gnome-authentication-agent-1 \
                 /usr/libexec/polkit-gnome-authentication-agent-1; do
        if [ -x "$agent" ]; then
            pgrep -u "$uid" -f polkit-gnome-authentication-agent-1 >/dev/null || "$agent" >/dev/null 2>&1 &
            break
        fi
    done
fi
# não suspende enquanto toca áudio
if command -v sway-audio-idle-inhibit >/dev/null 2>&1; then
    pgrep -u "$uid" -x sway-audio-idle-inhibit >/dev/null || sway-audio-idle-inhibit >/dev/null 2>&1 &
fi

# ---------- DPI do XWayland ----------
# Scale 1 is the portable default; customize DPI if needed.
if [ -n "${DISPLAY:-}" ] && command -v xrdb >/dev/null 2>&1; then
    echo "Xft.dpi: 96" | xrdb -merge
fi

# ---------- Apps (chosen by install.sh) + personal startup ----------
# Started only once the bar is up: tray icons (Discord, Spotify, ...) register
# with the bar's StatusNotifier watcher and are lost if it doesn't exist yet.
(
    sh "$HOME/.config/mango/scripts/wait-for-bar.sh"
    if [ -r "$HOME/.config/mango/apps.conf" ]; then
        . "$HOME/.config/mango/apps.conf"
        [ "${START_DISCORD:-0}" = 1 ] && discord --ozone-platform=wayland &
        [ "${START_SPOTIFY:-0}" = 1 ] && spotify &
        if [ "${START_BROWSER:-0}" = 1 ]; then
            case "${BROWSER_COMMAND:-}" in
                helium-browser|firefox|brave) "$BROWSER_COMMAND" & ;;
            esac
        fi
    fi
    # Personal startup commands stay outside managed files.
    [ ! -r "$HOME/.config/mango/local/autostart.sh" ] || sh "$HOME/.config/mango/local/autostart.sh" &
) &
# Spicetify is intentionally applied manually after Spotify updates.

# Show guided setup until the user completes it.
python3 "$HOME/.config/mango/scripts/victoria-controls.py" --first-run &

python3 "$HOME/.config/mango/scripts/session-controls.py" idle-restart &

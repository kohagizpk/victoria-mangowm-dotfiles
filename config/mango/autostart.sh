#!/bin/sh
# ~/.config/mango/autostart.sh — chamado uma vez pelo exec_once do config.conf.
#
# Regras (BUG-01): toda decisão é síncrona; só o comando final vai para segundo
# plano, desacoplado com `setsid -f`, que faz fork+exec e não deixa nenhum shell
# esperando. Nunca usar `cond || cmd &` nem `( ... ) &`: isso cria um shell
# filho que fica vivo enquanto o serviço rodar. Duas execuções simultâneas são
# serializadas por flock e cada serviço é checado antes de iniciar.

root="$HOME/.config/mango"
scripts="$root/scripts"
uid=$(id -u)
state="${XDG_STATE_HOME:-$HOME/.local/state}/victoria"
display=$(printf '%s' "${WAYLAND_DISPLAY:-no-display}" | tr -c 'A-Za-z0-9_.-' '_')
runtime="${XDG_RUNTIME_DIR:-$HOME/.cache}/victoria/$display"
mkdir -p "$runtime" "$state"
cd "$HOME" || exit 1

# Iniciar desacoplado, sem herdar o lock (fd 9) nem prender o terminal.
start() {
    setsid -f "$@" </dev/null >/dev/null 2>&1 9>&-
}
running_exact() { pgrep -u "$uid" -x "$1" >/dev/null 2>&1; }
running_match() { pgrep -u "$uid" -f "$1" >/dev/null 2>&1; }

# ---------- Serialização ----------
if command -v flock >/dev/null 2>&1; then
    exec 9>"$runtime/autostart.lock"
    flock 9
fi

# ---------- Ambiente da sessão ----------
# Os valores vêm do mango (env.conf, local/env.conf e a geração atual); aqui só
# são publicados para serviços ativados por D-Bus e portais.
dbus-update-activation-environment \
    LANG LC_ALL LANGUAGE LC_MESSAGES LC_TIME \
    GTK_THEME QT_STYLE_OVERRIDE \
    WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE \
    XCURSOR_THEME XCURSOR_SIZE \
    ELECTRON_OZONE_PLATFORM_HINT >/dev/null 2>&1

# ---------- Arquivos locais exigidos pelos source= ----------
python3 "$scripts/victoria_generation.py" ensure >/dev/null 2>&1

# ---------- Áudio ----------
# Distros com systemd ativam o PipeWire por socket: uma segunda cópia manual
# deixaria dois daemons disputando o dispositivo padrão.
if command -v systemctl >/dev/null 2>&1 && systemctl --user cat pipewire.service >/dev/null 2>&1; then
    start systemctl --user start pipewire.socket pipewire-pulse.socket wireplumber.service
else
    for daemon in pipewire wireplumber pipewire-pulse; do
        if command -v "$daemon" >/dev/null 2>&1 && ! running_exact "$daemon"; then
            start "$daemon"
        fi
    done
fi

# ---------- Script pessoal (opcional) ----------
if [ -f "$HOME/.local/bin/fix-volume.sh" ]; then
    start bash "$HOME/.local/bin/fix-volume.sh"
fi

# ---------- Wallpaper e barra ----------
# bar-launch.sh restaura o wallpaper/paleta e então executa (exec) a barra
# escolhida em local/bar-backend; o próprio launcher garante instância única.
start bash "$scripts/bar-launch.sh" --login

# ---------- Clipboard ----------
if command -v wl-clip-persist >/dev/null 2>&1 && ! running_exact wl-clip-persist; then
    start wl-clip-persist --clipboard regular --reconnect-tries 0
fi
if command -v wl-paste >/dev/null 2>&1 && command -v cliphist >/dev/null 2>&1; then
    for kind in text image; do
        if ! running_match "wl-paste --type $kind --watch cliphist store"; then
            start wl-paste --type "$kind" --watch cliphist store
        fi
    done
fi

# ---------- Autenticação gráfica (pkexec etc.) ----------
if ! running_match 'xfce-polkit|polkit-gnome-authentication-agent-1|polkit-kde-authentication-agent-1'; then
    if command -v xfce-polkit >/dev/null 2>&1; then
        start xfce-polkit
    else
        for agent in /usr/lib/xfce-polkit/xfce-polkit \
                     /usr/lib/polkit-gnome/polkit-gnome-authentication-agent-1 \
                     /usr/libexec/polkit-gnome-authentication-agent-1; do
            if [ -x "$agent" ]; then
                start "$agent"
                break
            fi
        done
    fi
fi

# ---------- Não suspender enquanto toca áudio ----------
if command -v sway-audio-idle-inhibit >/dev/null 2>&1 && ! running_exact sway-audio-idle-inhibit; then
    start sway-audio-idle-inhibit
fi

# ---------- Watcher de PiP e popups (backends legados) ----------
# Com o backend Rust o daemon assume essa função: nunca dois watchers.
backend=$(cat "$root/local/bar-backend" 2>/dev/null || echo quickshell)
if [ "$backend" != rust ] && [ -r "$scripts/popup-pip-watcher.py" ] && command -v mmsg >/dev/null 2>&1; then
    # O próprio watcher usa flock; a checagem evita um processo Python efêmero.
    if ! running_match 'popup-pip-watcher\.py'; then
        start python3 "$scripts/popup-pip-watcher.py"
    fi
fi

# ---------- DPI do XWayland ----------
if [ -n "${DISPLAY:-}" ] && command -v xrdb >/dev/null 2>&1; then
    echo "Xft.dpi: 96" | xrdb -merge
fi

# ---------- Apps de inicialização ----------
# session-apps.sh espera o evento de readiness da barra (ícones da bandeja se
# registram no watcher SNI dela), lança os apps e termina.
start sh "$scripts/session-apps.sh"

# ---------- Configuração guiada ----------
# Decidida aqui, em sh: o Python só é iniciado quando a janela vai mesmo abrir.
if [ -e "$state/settings-autostart-enabled" ] ||
   { [ ! -e "$state/setup-complete" ] && [ ! -e "$state/settings-autostart-disabled" ]; }; then
    start python3 "$scripts/victoria-controls.py" --first-run
fi

# ---------- Inatividade (swayidle), preparada uma vez ----------
# idle-restart tem lock próprio e substitui apenas o swayidle que registrou.
start python3 "$scripts/session-controls.py" idle-restart

exit 0

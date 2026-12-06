#!/usr/bin/env bash
# Sourced by full.sh after distribution, init and choices have been validated.

# ly >= 1.1 ships the ly@.service template; older or distro builds ship ly.service.
enable_ly_systemd() {
    local unit
    if systemctl list-unit-files --no-legend 'ly@.service' 2>/dev/null | grep -q .; then
        unit=ly@tty2.service
    elif systemctl list-unit-files --no-legend 'ly.service' 2>/dev/null | grep -q .; then
        unit=ly.service
    else
        warn "ly provides no systemd unit (is it installed?) — enable your display manager by hand."
        return 0
    fi
    if sudo systemctl enable "$unit"; then
        ok "ly enabled as the display manager ($unit)"
        log_adapt "Installed and enabled $unit as the display manager — Mango now shows up as a selectable session on the login screen"
    else
        warn "Couldn't enable $unit — enable it by hand with: sudo systemctl enable $unit"
    fi
}

# Session entry so ly (or any other display manager) can list Mango, in case
# the compositor package doesn't ship one. dbus-run-session gives mango its own
# D-Bus session, which it needs when launched from a display manager.
write_mango_session() {
    sudo mkdir -p /usr/share/wayland-sessions
    sudo tee /usr/share/wayland-sessions/mango.desktop >/dev/null <<'LYEOF'
[Desktop Entry]
Name=Mango
Comment=MangoWM, a dwl-based Wayland compositor
Exec=dbus-run-session mango
Type=Application
LYEOF
    log_adapt "Created/updated /usr/share/wayland-sessions/mango.desktop (dbus-run-session mango) so display managers can list Mango as a session"
}
# ---------- Arch's own repos, on Arch-based (non-Arch) distros ----------
# CachyOS, EndeavourOS etc. already ship Arch's [extra] repos, so this
# is a no-op there — this only ever actually does something on distros like
# Artix that deliberately don't include them by default.
if [[ "$DISTRO_FAMILY" == "arch" && "$(. /etc/os-release; printf '%s' "$ID")" == artix ]] && ! grep -qE '^\[extra\]' /etc/pacman.conf 2>/dev/null; then
    step "Arch's official repos"
    DISTRO_PRETTY="$(. /etc/os-release 2>/dev/null; echo "${PRETTY_NAME:-your distro}")"
    info "$DISTRO_PRETTY doesn't have Arch's own [extra] repos enabled."
    info "Some AUR packages depend on things only published there (this is the standard artix-archlinux-support approach)."
    if confirm "Add them now, with a mirrorlist matched to your region?"; then
        sudo pacman -S --needed artix-archlinux-support
        sudo pacman-key --populate archlinux

        # Try to reuse whatever region your existing mirrors are already in,
        # by reading the "## CountryName" comment above them (the same
        # convention Arch's, Artix's, and reflector-generated mirrorlists
        # all use) — fall back to a quick IP geolocation lookup.
        REGION=""
        for ml in /etc/pacman.d/mirrorlist /etc/pacman.d/*mirrorlist*; do
            [[ -f "$ml" ]] || continue
            REGION="$(grep -m1 -oE '^## +[A-Za-z ]+$' "$ml" 2>/dev/null | sed 's/^## *//')"
            [[ -n "$REGION" ]] && break
        done
        if [[ -z "$REGION" ]]; then
            REGION="$(curl -fsSL --max-time 3 https://ipapi.co/country_name/ 2>/dev/null || true)"
        fi

        if command -v reflector >/dev/null 2>&1 || sudo pacman -S --needed --noconfirm reflector 2>/dev/null; then
            if [[ -n "$REGION" ]]; then
                if sudo reflector --country "$REGION" --protocol https --latest 10 --sort rate --save /etc/pacman.d/mirrorlist-arch 2>/dev/null; then
                    ok "Arch mirrorlist generated for: $REGION"
                else
                    warn "No Arch mirrors found for '$REGION' specifically — grabbing the fastest ones worldwide instead."
                    sudo reflector --latest 15 --protocol https --sort rate --save /etc/pacman.d/mirrorlist-arch 2>/dev/null || true
                fi
            else
                sudo reflector --latest 15 --protocol https --sort rate --save /etc/pacman.d/mirrorlist-arch 2>/dev/null || true
                ok "Arch mirrorlist generated (fastest available; couldn't work out a region)"
            fi
        else
            warn "reflector isn't available — using the default mirrorlist-arch from artix-archlinux-support as-is (still works, just not latency-sorted)."
        fi

        if [[ -f /etc/pacman.d/mirrorlist-arch ]] && ! grep -q 'mirrorlist-arch' /etc/pacman.conf; then
            sudo tee -a /etc/pacman.conf >/dev/null <<'PACMANEOF'

[extra]
Include = /etc/pacman.d/mirrorlist-arch
PACMANEOF
            sudo pacman -Syu
            ok "Arch's [extra] repository added to /etc/pacman.conf"
            log_adapt "Added Arch's official [extra] repos as extra pacman sources (via artix-archlinux-support), with a mirrorlist matched to $([[ -n "$REGION" ]] && echo "$REGION" || echo "the fastest available mirrors") — some AUR/community packages depend on things only published there"
        else
            warn "Couldn't confirm mirrorlist-arch was created — skipping the pacman.conf edit. Packages needing Arch's repos may still fail; check https://wiki.artixlinux.org manually."
        fi
    fi
fi

# ---------- systemd-libs dummy (Artix) ----------
# AUR packages (built for vanilla Arch) commonly depend on systemd/systemd-libs.
# On Artix with libelogind this causes a file conflict; the official fix is to
# install artix-archlinux-support, which provides dummy systemd/systemd-libs.
if [[ "$DISTRO_FAMILY" == "arch" && "$(. /etc/os-release; printf '%s' "$ID")" == artix ]] && pacman -Si artix-archlinux-support >/dev/null 2>&1; then
    step "systemd-libs dummy (Artix)"
    sudo pacman -S --needed --noconfirm artix-archlinux-support
    ok "artix-archlinux-support installed"
    log_adapt "Installed artix-archlinux-support before anything else -> avoids the libelogind vs systemd-libs conflict when installing AUR packages built for vanilla Arch (mango, discord, etc.)"
fi

# ---------- AUR helper (Arch family only) ----------
if [[ "$DISTRO_FAMILY" == "arch" ]]; then
if command -v yay >/dev/null 2>&1; then
    AUR_HELPER="yay"
elif command -v paru >/dev/null 2>&1; then
    AUR_HELPER="paru"
else
    step "AUR helper"
    echo "    1) yay"
    echo "    2) paru"
    reply=""
    while [[ "$reply" != "1" && "$reply" != "2" ]]; do
        read -rp "Neither yay nor paru is installed. Which one do you want? [1-2]: " reply
    done
    case "$reply" in
        1) AUR_HELPER="yay" ;;
        2) AUR_HELPER="paru" ;;
    esac
    if confirm "Install $AUR_HELPER now? (needed for mango and other AUR packages)"; then
        sudo pacman -S --needed --noconfirm base-devel git
        TMP_AUR="$(mktemp -d)"
        (
            trap 'rm -rf "$TMP_AUR"' EXIT
            git clone "https://aur.archlinux.org/${AUR_HELPER}.git" "$TMP_AUR/$AUR_HELPER"
            cd "$TMP_AUR/$AUR_HELPER" && makepkg -si --noconfirm
        )
    else
        err "Can't continue without an AUR helper. Aborting."
        exit 1
    fi
fi
ok "Using $AUR_HELPER"
fi

# ---------- packages: Arch family ----------
if [[ "$DISTRO_FAMILY" == "arch" ]]; then
PACKAGES=(
    # compositor
    mangowm-git

    # desktop shell: bar, Control Center, Settings, launcher, clipboard,
    # notifications, OSD and lock screen are Quickshell (config/quickshell);
    # qt6-5compat is needed by the hyprquickpaper wallpaper picker.
    quickshell qt6-5compat
    # Waybar + rofi/fuzzel stay as the fallback bar (scripts/bar-switch.sh).
    # waybar-git, not waybar: the native mango/workspaces + mango/window
    # modules are recent additions upstream, the stable release may not have
    # them yet
    waybar-git rofi fuzzel wmenu
    wl-clipboard cliphist wl-clip-persist

    # terminal, shell
    kitty foot fish fastfetch

    # file manager & misc GUI utilities
    nemo nemo-fileroller pavucontrol nwg-look gtk4-layer-shell python-pillow

    # wallpaper: awww daemon + the vendored hyprquickpaper picker (jq and
    # ImageMagick make its thumbnails; jq also parses mmsg output for the
    # Waybar tags module); wallpapers live in ~/Pictures/Wallpapers
    awww imagemagick jq

    # wallpaper-driven color scheme (wallust) + the two things it re-colors
    wallust cava python python-gobject gtk4
    networkmanager bluez bluez-utils blueman libpulse power-profiles-daemon

    # Spotify theming (needs a one-time manual "spicetify backup apply"
    # after first login — see the summary at the end)

    # screenshots, annotation, screen recording; zenity picks the profile picture
    grim slurp swappy wf-recorder zenity

    # notifications, OSD, idle/lock, polkit
    # Quickshell is the notification daemon, OSD and lock screen; swaync,
    # swayosd and hyprlock are used with the Waybar fallback.
    swaync libnotify
    swayosd brightnessctl pamixer
    hyprlock swaylock-effects swayidle
    xfce-polkit polkit-gnome

    # session / logout, blue light filter
    wlogout wlsunset

    # portals (screen sharing, file picker)
    xdg-desktop-portal xdg-desktop-portal-wlr xdg-desktop-portal-gtk

    # XWayland (legacy X11 app compatibility)
    xorg-xwayland

    # fonts
    ttf-jetbrains-mono-nerd noto-fonts-emoji

    # GTK theming (materia-dark, applied like nwg-look would)
    materia-gtk-theme kvantum kvantum-qt5 kvantum-theme-materia
    xdg-utils xorg-xrdb sway-audio-idle-inhibit-git

    # audio
    pipewire pipewire-pulse pipewire-alsa wireplumber

    # GRUB theme (ultragrub)
    wget
)

# Optional apps are installed one by one afterwards: a failed browser or
# Spotify build is reported instead of stopping the desktop install.
OPTIONAL=()
[[ "$INSTALL_DISCORD" -eq 1 ]] && OPTIONAL+=(discord)
[[ "$INSTALL_SPOTIFY" -eq 1 ]] && OPTIONAL+=(spotify spicetify-cli)
[[ -n "$BROWSER_PACKAGE" ]] && OPTIONAL+=("$BROWSER_PACKAGE")

# seat management: mango (via libseat) needs elogind outside of systemd.
# ly is the display manager on every init system; each one needs its own
# integration package.
case "$INIT_SYSTEM" in
    openrc)  PACKAGES+=(elogind-openrc ly ly-openrc power-profiles-daemon-openrc) ;;
    dinit)   PACKAGES+=(elogind-dinit ly ly-dinit power-profiles-daemon-dinit) ;;
    runit)   PACKAGES+=(elogind-runit ly ly-runit power-profiles-daemon-runit) ;;
    s6)      PACKAGES+=(elogind-s6 ly ly-s6 power-profiles-daemon-s6) ;;
    systemd) PACKAGES+=(ly) ;;
esac

# Rust toolchain for victoria-shell (rustup's or the distro's cargo both work).
if [[ "${INSTALL_RUST:-0}" -eq 1 ]] && ! command -v cargo >/dev/null 2>&1; then
    PACKAGES+=(rust)
fi
[[ "${INSTALL_RUST:-0}" -eq 1 ]] && PACKAGES+=(libxkbcommon pkgconf)

step "Packages (${#PACKAGES[@]} + ${#OPTIONAL[@]} optional)"
info "${PACKAGES[*]}"
[[ "${#OPTIONAL[@]}" -eq 0 ]] || info "Optional: ${OPTIONAL[*]}"
info "Using --noconfirm so this doesn't sit waiting on an easy-to-miss prompt (e.g. picking between multiple providers for the same package)."
if confirm "Install everything now? (builds -git AUR packages, can take a while)"; then
    # --noconfirm answers pacman's "Remove <conflicting package>?" with No and aborts,
    # so packages that replace something already installed get an interactive pass.
    REPLACING=()
    while read -r name conflicts; do
        # -Qq also matches providers; --needed only skips the exact package name.
        [[ "$(pacman -Qq "$name" 2>/dev/null)" == "$name" ]] && continue
        for conflict in $conflicts; do
            conflict="${conflict%%[<>=]*}"
            if [[ "$conflict" != None ]] && pacman -T "$conflict" >/dev/null 2>&1; then
                REPLACING+=("$name")
                break
            fi
        done
    done < <("$AUR_HELPER" -Si "${PACKAGES[@]}" 2>/dev/null | awk -F' *: *' '/^Name/{name=$2} /^Conflicts With/{print name, $2}')
    UNATTENDED=()
    for pkg in "${PACKAGES[@]}"; do
        [[ " ${REPLACING[*]} " == *" $pkg "* ]] || UNATTENDED+=("$pkg")
    done
    run "$AUR_HELPER" -S --needed --noconfirm "${UNATTENDED[@]}"
    if [[ "${#REPLACING[@]}" -gt 0 ]]; then
        warn "These replace packages you already have; answer y when asked to remove the old ones: ${REPLACING[*]}"
        run "$AUR_HELPER" -S --needed "${REPLACING[@]}"
    fi
    ok "Packages installed"
    OPTIONAL_FAILED=()
    for pkg in "${OPTIONAL[@]}"; do
        run "$AUR_HELPER" -S --needed --noconfirm "$pkg" || OPTIONAL_FAILED+=("$pkg")
    done
    if [[ "${#OPTIONAL_FAILED[@]}" -gt 0 ]]; then
        warn "Optional apps not installed: ${OPTIONAL_FAILED[*]} — install them later with $AUR_HELPER -S."
    fi
else
    warn "Skipped. The rest of the script continues, but the environment won't fully work until these are installed manually."
fi

# ---------- seat management (elogind) ----------
if [[ "$INIT_SYSTEM" != "systemd" ]]; then
    step "Enabling elogind ($INIT_SYSTEM)"
    case "$INIT_SYSTEM" in
        openrc)
            sudo rc-update add elogind boot
            sudo rc-service elogind start
            log_adapt "Enabled elogind in the boot runlevel via rc-update (OpenRC) — needed for mango to access DRM/input through libseat"
            ;;
        dinit)
            sudo dinitctl enable elogind
            log_adapt "Enabled elogind via dinitctl (dinit) — needed for mango to access DRM/input through libseat"
            ;;
        runit)
            if [[ -d /etc/runit/sv/elogind ]]; then
                sudo ln -sfn /etc/runit/sv/elogind /run/runit/service/elogind
                log_adapt "Enabled elogind via /run/runit/service/elogind (runit) — needed for mango to access DRM/input through libseat"
            else
                warn "runit service /etc/runit/sv/elogind not found — enable elogind manually."
            fi
            ;;
        s6)
            if [[ -d /etc/s6/sv/elogind ]]; then
                sudo s6-rc-bundle-update add default elogind 2>/dev/null || warn "Enable elogind in your s6 default bundle manually."
                log_adapt "Enabled elogind in s6 default bundle — needed for mango to access DRM/input through libseat"
            else
                warn "s6 service /etc/s6/sv/elogind not found — enable elogind manually."
            fi
            ;;
    esac
    ok "elogind configured (if it was already active, the commands above just confirmed that)"
fi

# ---------- display manager (ly) ----------
step "Display manager (ly)"

write_mango_session
if confirm "Hide all login sessions except Mango (with a backup)?"; then
    strip_other_sessions
fi

case "$INIT_SYSTEM" in
    systemd)
        enable_ly=1
        other_dm=""
        for dm in gdm sddm lightdm lxdm; do
            if systemctl is-enabled "${dm}.service" >/dev/null 2>&1; then
                other_dm="$dm"
                break
            fi
        done

        if [[ -n "$other_dm" ]]; then
            warn "${other_dm}.service is already enabled as your display manager."
            if confirm "Disable ${other_dm} and switch to ly?"; then
                sudo systemctl disable "${other_dm}.service" || true
            else
                enable_ly=0
                warn "Leaving ${other_dm} in place; not enabling ly."
            fi
        fi

        [[ "$enable_ly" -eq 0 ]] || enable_ly_systemd
        ;;

    dinit)
        # Known ly-dinit packaging issue on Artix: its service file uses
        # shares-console instead of pinning ly to its own tty, so it fights
        # the getty on the console dinit itself uses (whatever tty PID 1's
        # stdout points to — tty1 unless the kernel cmdline says otherwise)
        # for control of the VT and crashes in a restart loop ("panic:
        # reached unreachable code"). Fix: free that tty from ACTIVE_CONSOLES.
        CONSOLE_CONF=/etc/dinit.d/config/console.conf
        if [[ -f "$CONSOLE_CONF" ]] && grep -q '^ACTIVE_CONSOLES=' "$CONSOLE_CONF"; then
            dinit_console="$(readlink -f /proc/1/fd/1 2>/dev/null || echo /dev/tty1)"
            if [[ "$dinit_console" != /dev/tty* ]]; then
                cmdline_tty="$(grep -oE 'console=tty[0-9]+' /proc/cmdline 2>/dev/null | head -1 | grep -oE '[0-9]+')"
                dinit_console="/dev/tty${cmdline_tty:-1}"
            fi
            dinit_tty_num="${dinit_console##*tty}"

            consoles=()
            for n in 1 2 3 4 5 6; do
                [[ "$n" == "$dinit_tty_num" ]] && continue
                consoles+=("/dev/tty${n}")
            done
            new_active="${consoles[*]}"

            run sudo sed -i "s|^ACTIVE_CONSOLES=.*|ACTIVE_CONSOLES=\"${new_active}\"|" "$CONSOLE_CONF"
            ok "Freed ${dinit_console} (dinit's own console) from ACTIVE_CONSOLES so ly can use it without fighting a getty"
            log_adapt "dinit: removed ${dinit_console} from $CONSOLE_CONF's ACTIVE_CONSOLES — without this, ly crash-loops with 'panic: reached unreachable code' because it and the getty on that tty fight over VT control. Requires a reboot to take effect."
            REBOOT_NEEDED_FOR_LY=1
        else
            warn "$CONSOLE_CONF not found or not in the expected format — skipping the console fix, check it by hand if ly crash-loops."
        fi

        sudo dinitctl enable ly
        if [[ "${REBOOT_NEEDED_FOR_LY:-0}" -eq 1 ]]; then
            ok "ly enabled (will start after your next reboot, needed for the console change above to take effect)"
        else
            ok "ly enabled; log out or reboot when ready to use it"
        fi
        log_adapt "Installed ly + ly-dinit and enabled it as the display manager"
        ;;

    openrc)
        sudo rc-update add ly default
        ok "ly enabled as the display manager (OpenRC)"
        log_adapt "Installed ly + ly-openrc and enabled it as the display manager"
        info "If ly crash-loops with a VT/console error, it's likely the same kind of getty-vs-ly console conflict as on dinit — check what's running on the tty ly wants (usually tty2) with 'rc-status' and free it up in your getty config."
        ;;

    runit)
        if [[ -d /etc/runit/sv/ly ]]; then
            sudo ln -sfn /etc/runit/sv/ly /run/runit/service/ly
            ok "ly enabled as the display manager (runit)"
            log_adapt "Installed ly + ly-runit and enabled it as the display manager"
        else
            warn "runit service /etc/runit/sv/ly not found — enable ly manually."
        fi
        ;;

    s6)
        if [[ -d /etc/s6/sv/ly ]]; then
            sudo s6-rc-bundle-update add default ly 2>/dev/null || warn "Enable ly in your s6 default bundle manually."
            ok "ly enabled as the display manager (s6)"
            log_adapt "Installed ly + ly-s6 and enabled it as the display manager"
        else
            warn "s6 service /etc/s6/sv/ly not found — enable ly manually."
        fi
        ;;
esac
fi

# ---------- packages: Fedora ----------
if [[ "$DISTRO_FAMILY" == "fedora" ]]; then
    step "Terra repository (mango's package lives here)"
    if ! dnf repolist 2>/dev/null | grep -qi terra; then
        sudo dnf install -y --nogpgcheck --repofrompath \
            'terra,https://repos.fyralabs.com/terra$releasever' terra-release
        ok "Terra repo added"
    else
        ok "Terra repo already enabled"
    fi

    # Best-effort package list: most Wayland-ecosystem tools use the same
    # name in Fedora's repos as in Arch's. A few things are Arch/AUR-only
    # (helium-browser, the AUR "spotify" build, ttf-jetbrains-mono-nerd's
    # Arch-specific bundling) and have no dnf equivalent — those are handled
    # separately below (Flatpak, or a manual note) instead of guessed at.
    FEDORA_PACKAGES=(
        mangowm
        quickshell qt6-qt5compat waybar rofi fuzzel foot kitty fish fastfetch
        nemo pavucontrol nwg-look gtk4-layer-shell python3-pillow
        awww wallust ImageMagick jq swappy wf-recorder zenity cava python3 python3-gobject gtk4
        wl-clipboard cliphist wl-clip-persist
        NetworkManager bluez blueman pulseaudio-utils power-profiles-daemon hyprlock swayidle
        grim slurp
        SwayNotificationCenter libnotify
        swayosd brightnessctl pamixer
        wlogout wlsunset polkit-gnome nemo-fileroller
        xdg-desktop-portal xdg-desktop-portal-wlr xdg-desktop-portal-gtk
        xorg-x11-server-Xwayland
        jetbrains-mono-fonts google-noto-emoji-color-fonts
        pipewire pipewire-pulseaudio wireplumber
        kvantum materia-kde-kvantum
        xdg-utils xrdb
        wget unzip
    )

    [[ "${INSTALL_RUST:-0}" -eq 1 ]] && FEDORA_PACKAGES+=(cargo rust libxkbcommon-devel pulseaudio-libs-devel pkgconf-pkg-config)

    step "Packages (${#FEDORA_PACKAGES[@]})"
    info "${FEDORA_PACKAGES[*]}"
    warn "This list is best-effort: most of these are the same name in Fedora's repos as in Arch's, but it isn't as thoroughly verified as the Arch package list. Anything that fails to install is reported at the end instead of stopping the script."
    FEDORA_FAILED=()
    if confirm "Install everything now?"; then
        for pkg in "${FEDORA_PACKAGES[@]}"; do
            if ! run sudo dnf install -y "$pkg"; then
                FEDORA_FAILED+=("$pkg")
            fi
        done
        if [[ "${#FEDORA_FAILED[@]}" -gt 0 ]]; then
            warn "Couldn't install: ${FEDORA_FAILED[*]} — check the exact package name for your Fedora version and install those by hand."
        else
            ok "All packages installed"
        fi
    else
        warn "Skipped. The rest of the script continues, but the environment won't fully work until these are installed manually."
    fi

    # Fedora has no wallust package (and a third-party one may be too old for the
    # templates): build the tested release with cargo and expose it in ~/.local/bin,
    # where scripts/theme.py also looks when the session PATH doesn't include cargo's.
    wallust_major="$(wallust --version 2>/dev/null | grep -oE '[0-9]+' | head -1 || true)"
    if [[ -z "$wallust_major" || "$wallust_major" -lt 3 ]]; then
        step "Wallust (built with cargo — Fedora has no package)"
        if run sudo dnf install -y cargo && run cargo install wallust --version 3.5.1 --locked; then
            mkdir -p "$HOME/.local/bin"
            ln -sf "$HOME/.cargo/bin/wallust" "$HOME/.local/bin/wallust"
            ok "wallust $(~/.cargo/bin/wallust --version 2>/dev/null | head -1) installed in ~/.cargo/bin"
            log_adapt "Fedora: built wallust 3.5.1 with cargo (no distro package) and linked it into ~/.local/bin"
        else
            warn "Couldn't build wallust with cargo — wallpaper colors stay on the bundled palette. Retry: cargo install wallust --version 3.5.1 --locked"
        fi
    fi

    # Fedora's jetbrains-mono-fonts package is the PLAIN font, not the Nerd
    # Font build — it doesn't have the icon glyphs the Quickshell bar, wlogout and rofi use,
    # so they'd all render as blank boxes. There's no official dnf/COPR
    # package worth depending on here, so grab the real thing straight from
    # the upstream Nerd Fonts releases instead.
    step "Nerd Font icons (bar, launcher and wlogout glyphs)"
    mkdir -p "$HOME/.local/share/fonts"
    NF_ZIP="$(mktemp --suffix=.zip)"
    if run curl -fsSL -o "$NF_ZIP" "https://github.com/ryanoasis/nerd-fonts/releases/latest/download/JetBrainsMono.zip"; then
        mkdir -p "$HOME/.local/share/fonts/JetBrainsMonoNerdFont"
        run unzip -o -q "$NF_ZIP" -d "$HOME/.local/share/fonts/JetBrainsMonoNerdFont"
        run fc-cache -f "$HOME/.local/share/fonts" >/dev/null 2>&1
        rm -f "$NF_ZIP"
        ok "JetBrainsMono Nerd Font installed to ~/.local/share/fonts"
        log_adapt "Fedora's jetbrains-mono-fonts package doesn't include the Nerd Font icon glyphs the Quickshell bar and wlogout use -> downloaded the real Nerd Font build from the upstream GitHub releases instead of guessing at a COPR"
    else
        rm -f "$NF_ZIP"
        warn "Couldn't download the Nerd Font — bar and wlogout icons will show as blank boxes until you install one from https://www.nerdfonts.com"
    fi

    # swaylock-effects conflicts with plain swaylock, so plain swaylock is
    # only the fallback when the COPR build is declined or fails.
    step "swaylock-effects (needs a COPR repo on Fedora)"
    swaylock_effects=0
    if confirm "Enable the eddsalkield/swaylock-effects COPR and install it?"; then
        run sudo dnf copr enable -y eddsalkield/swaylock-effects || true
        if run sudo dnf install -y swaylock-effects; then
            swaylock_effects=1
        else
            warn "swaylock-effects install failed; falling back to plain swaylock."
        fi
    fi
    [[ "$swaylock_effects" -eq 1 ]] || run sudo dnf install -y swaylock || warn "Couldn't install swaylock."

    step "materia-gtk-theme"
    run sudo dnf install -y materia-gtk-theme 2>/dev/null || warn "materia-gtk-theme isn't in Fedora's repos on this release; the GTK settings below will still point to it, install it manually (e.g. from a COPR) if it doesn't show up."

    step "xfce-polkit, wmenu"
    for pkg in xfce4-polkit wmenu; do
        run sudo dnf install -y "$pkg" || warn "$pkg not found under that name in your Fedora repos — search 'dnf search $pkg' and adjust by hand."
    done

    step "ly (display manager)"
    # The session entry is needed by any display manager, with or without ly.
    write_mango_session
    if sudo dnf install -y ly; then
        if confirm "Hide all login sessions except Mango (with a backup)?"; then
            strip_other_sessions
        fi
        other_dm=""
        for dm in gdm sddm lightdm lxdm; do
            if systemctl is-enabled "${dm}.service" >/dev/null 2>&1; then
                other_dm="$dm"
                break
            fi
        done
        enable_ly=1
        if [[ -n "$other_dm" ]]; then
            warn "${other_dm}.service is already enabled as your display manager."
            if confirm "Disable ${other_dm} and switch to ly?"; then
                sudo systemctl disable "${other_dm}.service" || true
            else
                enable_ly=0
            fi
        fi
        [[ "$enable_ly" -eq 0 ]] || enable_ly_systemd
    else
        warn "ly isn't available in your Fedora repos; use GDM/SDDM with the Mango session entry created above, or install ly from source."
    fi

    if [[ "$INSTALL_DISCORD" -eq 1 || "$INSTALL_SPOTIFY" -eq 1 ]]; then
        command -v flatpak >/dev/null 2>&1 || sudo dnf install -y flatpak
        flatpak remote-add --user --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo
        for app in discord spotify; do
            [[ "$app" == discord && "$INSTALL_DISCORD" -eq 0 ]] && continue
            [[ "$app" == spotify && "$INSTALL_SPOTIFY" -eq 0 ]] && continue
            case "$app" in discord) appid=com.discordapp.Discord ;; spotify) appid=com.spotify.Client ;; esac
            flatpak install --user -y flathub "$appid"
            printf '#!/bin/sh\nexec flatpak run %s "$@"\n' "$appid" | sudo tee "/usr/local/bin/$app" >/dev/null
            sudo chmod +x "/usr/local/bin/$app"
        done
    fi
    if [[ "$BROWSER_COMMAND" == firefox ]]; then
        sudo dnf install -y firefox
    elif [[ -n "$BROWSER_COMMAND" ]]; then
        warn "Install $BROWSER_COMMAND manually on Fedora; automatic browser installation is supported on Arch/Artix/CachyOS."
    fi
fi

# ---------- packages: NixOS ----------
if [[ "$DISTRO_FAMILY" == "nixos" ]]; then
    step "NixOS: generating a config snippet instead of installing packages"
    info "NixOS manages packages and services declaratively — this script won't run 'nix-env -i' or 'systemctl enable' behind your back."
    info "It writes a snippet with everything this setup needs; add it to your flake/configuration.nix and rebuild."

    NIX_SNIPPET="$HOME/mango-nixos-snippet.nix"
    cat > "$NIX_SNIPPET" <<'NIXEOF'
# Generated by victoria-mangowm-dotfiles install.sh
# Merge this into your flake.nix / configuration.nix and run nixos-rebuild switch.
#
# 1) flake.nix inputs:
#      mangowm = {
#        url = "github:mangowm/mango";
#        inputs.nixpkgs.follows = "nixpkgs";
#      };
#
# 2) In your NixOS module imports:
#      imports = [ inputs.mangowm.nixosModules.mango ];
#      programs.mango.enable = true;
#
# 3) Login (pick ONE from https://mangowm.github.io/docs/installation#nixos):
#      services.greetd.enable = true;               # TUI greeter, or
#      services.displayManager.defaultSession = "mango";  # with an existing DM (ly/gdm/sddm), or
#      services.getty.autologinUser = "your-username"; environment.loginShellInit = ''[ "$(tty)" = /dev/tty1 ] && exec mango'';
#
# 4) Packages & services (check `nix search nixpkgs <name>` if any package name differs on your channel):
{ pkgs, ... }: {
  environment.systemPackages = with pkgs; [
    quickshell kdePackages.qt5compat waybar rofi fuzzel foot kitty fish fastfetch
    nemo nemo-fileroller pavucontrol nwg-look gtk4-layer-shell
    awww imagemagick jq swappy wf-recorder zenity
    wallust cava (python3.withPackages (ps: [ ps.pygobject3 ps.pillow ]))
    wl-clipboard cliphist wl-clip-persist
    gtk4 gobject-introspection blueman pulseaudio power-profiles-daemon
    grim slurp
    swaynotificationcenter libnotify
    swayosd brightnessctl pamixer swayidle hyprlock swaylock-effects
    xfce.xfce4-polkit polkit_gnome wlogout wlsunset
    xdg-desktop-portal xdg-desktop-portal-wlr xdg-desktop-portal-gtk
    xwayland
    nerd-fonts.jetbrains-mono  # plain jetbrains-mono lacks the bar/launcher icon glyphs
    noto-fonts-color-emoji
    materia-theme materia-kde-theme  # GTK theme; MateriaDark for Kvantum
    kdePackages.qtstyleplugin-kvantum libsForQt5.qtstyleplugin-kvantum
    xdg-utils xorg.xrdb sway-audio-idle-inhibit
    # Rust shell (victoria-shell) build: cargo rustc pkg-config libxkbcommon
    # Add optional Discord/Spotify/browser packages yourself on NixOS.
    wget
  ];

  # Enable desktop services declaratively:
  networking.networkmanager.enable = true;
  hardware.bluetooth.enable = true;
  security.polkit.enable = true;
  services.pipewire = {
    enable = true;
    alsa.enable = true;
    pulse.enable = true;
    wireplumber.enable = true;
  };
}
NIXEOF
    # KB_CONSOLE was validated as [a-zA-Z0-9_-]* in full.sh.
    if [[ -n "${KB_CONSOLE:-}" ]]; then
        sed -i '$ i\
\
  console.keyMap = "'"$KB_CONSOLE"'";' "$NIX_SNIPPET"
    fi
    ok "Wrote $NIX_SNIPPET"
    log_adapt "NixOS: package installation and display-manager setup were NOT done imperatively — a config snippet was written to $NIX_SNIPPET instead. Add it to your flake/configuration.nix and run nixos-rebuild switch."
    warn "The GRUB theme step (ultragrub) is skipped below too — NixOS manages the bootloader declaratively via boot.loader.grub.* and would just overwrite anything ultragrub does to /etc/grub.d on the next rebuild."
    if ! confirm "Continue and deploy the dotfiles to $CONFIG_DIR now? (This part is just files, it's independent of the Nix config above.)"; then
        exit 0
    fi
fi

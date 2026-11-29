#! /usr/bin/env bash


# Copyright (c) 2017 Andrei Shevchuk

set -euo pipefail
IFS=$'\n\t'

GRUB_THEME='ultrakill-grub-theme'
INSTALLER_LANG='English'
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Check dependencies
INSTALLER_DEPENDENCIES=(
    'mktemp'
    'sed'
    'sort'
    'sudo'
    'tee'
    'tr'
)

for i in "${INSTALLER_DEPENDENCIES[@]}"; do
    command -v "$i" > /dev/null 2>&1 || {
        echo >&2 "'$i' command is required, but not available. Aborting.";
        exit 1;
    }
done

# Stage theme files in a temporary directory
tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT
cd "$tmpdir"

# Pre-authorise sudo
sudo -v

# Select language, optional
declare -A INSTALLER_LANGS=(
    [Chinese_simplified]=zh_CN
    [Chinese_traditional]=zh_TW
    [English]=EN
    [French]=FR
    [German]=DE
    [Hungarian]=HU
    [Italian]=IT
    [Korean]=KO
    [Latvian]=LV
    [Norwegian]=NO
    [Polish]=PL
    [Portuguese]=PT
    [Russian]=RU
    [Rusyn]=RUE
    [Spanish]=ES
    [Turkish]=TR
    [Ukrainian]=UA
)

if [[ ${1:-} == "--lang" && -v 2 && -v INSTALLER_LANGS[$2] ]]; then
    INSTALLER_LANG=$2
else
    mapfile -t INSTALLER_LANG_NAMES < <(printf '%s\n' "${!INSTALLER_LANGS[@]}" | sort)

    PS3='Please select language #: '
    select l in "${INSTALLER_LANG_NAMES[@]}"; do
        if [[ -n "${l:-}" && -v INSTALLER_LANGS[$l] ]]; then
            INSTALLER_LANG=$l
            break
        else
            echo 'No such language, try again'
        fi
    done < /dev/tty
fi

echo 'Staging local theme assets'
cp -a "$SCRIPT_DIR/theme.txt" "$SCRIPT_DIR/item" "$SCRIPT_DIR"/*.pf2 "$SCRIPT_DIR"/*.png "$tmpdir/"

if [[ "$INSTALLER_LANG" != "English" ]]; then
    echo "Changing language to ${INSTALLER_LANG}"
    sed -i -r -e '/^\s+# EN$/{n;s/^(\s*)/\1# /}' \
              -e '/^\s+# '"${INSTALLER_LANGS[$INSTALLER_LANG]}"'$/{n;s/^(\s*)#\s*/\1/}' theme.txt
fi

# Detect distro and set GRUB location and update method
GRUB_DIR='grub'
UPDATE_GRUB=()
BOOT_MODE='legacy'

if [[ -d /boot/efi && -d /sys/firmware/efi ]]; then
    BOOT_MODE='UEFI'
fi

echo "Boot mode: ${BOOT_MODE}"

if [[ -e /etc/os-release ]]; then

    ID=""
    ID_LIKE=""
    # shellcheck source=/dev/null
    source /etc/os-release

    if [[ "$ID" =~ (debian|ubuntu|solus|void) || \
          "$ID_LIKE" =~ (debian|ubuntu|void) ]]; then

        UPDATE_GRUB=(update-grub)

    elif [[ "$ID" =~ (arch|gentoo|artix) || \
            "$ID_LIKE" =~ (^arch|gentoo|^artix) ]]; then

        UPDATE_GRUB=(grub-mkconfig -o "/boot/${GRUB_DIR}/grub.cfg")

    elif [[ "$ID" =~ (centos|fedora|opensuse) || \
            "$ID_LIKE" =~ (fedora|rhel|suse) ]]; then

        GRUB_DIR='grub2'
        UPDATE_GRUB=(grub2-mkconfig -o "/boot/${GRUB_DIR}/grub.cfg")

        # BLS entries have 'kernel' class, copy corresponding icon
        if [[ -d /boot/loader/entries && -e "icons/${ID}.png" ]]; then
            cp "icons/${ID}.png" icons/kernel.png
        fi
    fi
fi

echo 'Creating GRUB themes directory'
sudo mkdir -p "/boot/${GRUB_DIR}/themes/${GRUB_THEME}"

echo 'Copying theme to GRUB themes directory'
sudo cp -a "$tmpdir"/. "/boot/${GRUB_DIR}/themes/${GRUB_THEME}/"

echo 'Backing up GRUB config'
sudo cp -a /etc/default/grub "/etc/default/grub.bak.$(date +%Y%m%d%H%M%S)"

echo 'Removing other themes from GRUB config'
sudo sed -i '/^GRUB_THEME=/d' /etc/default/grub

echo 'Making sure GRUB uses graphical output'
sudo sed -i 's/^\(GRUB_TERMINAL_OUTPUT=.*\)/#\1/' /etc/default/grub

echo 'Removing empty lines at the end of GRUB config' # optional
sudo sed -i -e :a -e '/^\n*$/{$d;N;};/\n$/ba' /etc/default/grub

echo 'Adding new line to GRUB config just in case' # optional
echo | sudo tee -a /etc/default/grub >/dev/null

echo 'Adding theme to GRUB config'
echo "GRUB_THEME=/boot/${GRUB_DIR}/themes/${GRUB_THEME}/theme.txt" | sudo tee -a /etc/default/grub >/dev/null

echo 'Updating GRUB'
if (( ${#UPDATE_GRUB[@]} > 0 )); then
    sudo "${UPDATE_GRUB[@]}"
else
    cat << '    EOF'
    --------------------------------------------------------------------------------
    Cannot detect your distro, you will need to run `grub-mkconfig` (as root) manually.

    Common ways:
    - Debian, Ubuntu, Solus and derivatives: `update-grub` or `grub-mkconfig -o /boot/grub/grub.cfg`
    - RHEL, CentOS, Fedora, SUSE and derivatives: `grub2-mkconfig -o /boot/grub2/grub.cfg`
    - Arch, Artix, Gentoo and derivatives: `grub-mkconfig -o /boot/grub/grub.cfg`
    --------------------------------------------------------------------------------
    EOF
fi

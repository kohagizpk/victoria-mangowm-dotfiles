#! /usr/bin/env bash


# Copyright (c) 2017 Andrei Shevchuk

set -euo pipefail
IFS=$'\n\t'

GRUB_THEME='ultrakill-grub-theme'

# Pre-authorise sudo
sudo -v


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
    fi
fi

echo 'Removing GRUB theme directory'
sudo rm -rf "/boot/${GRUB_DIR}/themes/${GRUB_THEME}"

echo 'Backing up and cleaning GRUB config'
sudo cp -a /etc/default/grub "/etc/default/grub.bak.$(date +%Y%m%d%H%M%S)"
sudo sed -i '/^GRUB_THEME=/d' /etc/default/grub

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
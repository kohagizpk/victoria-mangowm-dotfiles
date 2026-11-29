#!/usr/bin/env bash
set -euo pipefail

backup_dir="/etc/grub.d.bak.$(date +%Y%m%d%H%M%S)"
sudo cp -a /etc/grub.d "$backup_dir"
echo "Backup saved to $backup_dir"

os_prober=""
if [[ -f /etc/grub.d/30_os-prober ]]; then
    os_prober="/etc/grub.d/30_os-prober"
elif [[ -f /etc/grub.d/05_os-prober ]]; then
    os_prober="/etc/grub.d/05_os-prober"
fi

if [[ -n "$os_prober" ]]; then
    # Removing the partition names from os-prober entries
    sudo sed -i 's/onstr="$(gettext_printf "(on %s)" "${DEVICE}")"/onstr=""/g' "$os_prober"

    # Use short name for os-prober entries ("Windows" instead of "Windows Boot Manager")
    sudo sed -i 's/LONGNAME="`echo ${OS} | cut -d '"'"':'"'"' -f 2 | tr '"'"'^'"'"' '"'"' '"'"'`"/LONGNAME="`echo ${OS} | cut -d '"'"':'"'"' -f 3 | tr '"'"'^'"'"' '"'"' '"'"'`"/g' "$os_prober"

    # Move os-prober entries before Linux (only if not already moved)
    if [[ "$os_prober" == "/etc/grub.d/30_os-prober" && ! -e /etc/grub.d/05_os-prober ]]; then
        sudo mv /etc/grub.d/30_os-prober /etc/grub.d/05_os-prober
    fi
fi

# Add icon to "Advanced options"
# Change "Advanced options for OS" to "OS Options"
if [[ -f /etc/grub.d/10_linux ]]; then
    sudo sed -i 's/gettext_printf "Advanced options for %s" "\${OS}" | grub_quote)'"'"' /gettext_printf "Options for %s" "\${OS}" | cut -d '"'"' '"'"' -f1,2,3 | grub_quote)'"'"' --class advanced_options /g' /etc/grub.d/10_linux
fi

# Add icon to "UEFI Firmware Settings"
if [[ -f /etc/grub.d/30_uefi-firmware ]]; then
    sudo sed -i 's/menuentry '"'"'$LABEL'"'"' \\\$menuentry_id_option/menuentry '"'"'$LABEL'"'"' --class uefi_firmware_settings \\\$menuentry_id_option/g' /etc/grub.d/30_uefi-firmware
fi

tmp_cfg="$(mktemp)"
trap 'rm -f "$tmp_cfg"' EXIT
sudo grub-mkconfig -o "$tmp_cfg"
if command -v grub-script-check >/dev/null 2>&1; then
    sudo grub-script-check "$tmp_cfg"
fi
sudo cp -a /boot/grub/grub.cfg "/boot/grub/grub.cfg.bak.$(date +%Y%m%d%H%M%S)"
sudo install -m 0644 "$tmp_cfg" /boot/grub/grub.cfg

echo -e "\e[32m\e[1mGRUB entries patched!\e[0m"

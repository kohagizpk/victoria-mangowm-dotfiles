#!/usr/bin/env bash
# Victoria configuration snapshot (architecture section 5).
#
# Creates a fresh, private, checksummed tar snapshot of every path the
# Victoria session writes to, plus a manifest of the paths that were
# absent, so rollback-victoria.sh can remove only what Victoria created.
#
# Usage: backup-victoria.sh [--base DIR] [--quiet] [--extra REL]...
#   --base DIR   snapshot directory (default ~/.local/state/victoria-backups)
#   --extra REL  additional path relative to $HOME to capture (repeatable),
#                e.g. Stow targets the installer is about to touch.
# Prints "Snapshot: <dir>" on success. Exit codes: 0 ok, 2 usage,
# 3 XDG directory outside HOME, 4 unsafe layout, 5 tar/checksum failure.
set -euo pipefail
umask 077

base="${HOME}/.local/state/victoria-backups"
quiet=0
extra=()
while (($#)); do
  case "$1" in
    --base) base=${2:?--base needs a directory}; shift 2 ;;
    --extra) extra+=("${2:?--extra needs a path}"); shift 2 ;;
    --quiet) quiet=1; shift ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    *) printf 'backup-victoria: unknown argument: %s\n' "$1" >&2; exit 2 ;;
  esac
done

die() { printf 'backup-victoria: %s\n' "$2" >&2; exit "$1"; }

home=$(realpath -e -- "$HOME")
mkdir -p -- "$base"
base=$(realpath -e -- "$base")

paths=(.config/mango .local/state/victoria .local/lib/victoria
       .local/lib/victoria-recovery
       .local/bin/victoria-ctl .local/bin/victoria-daemon
       .local/bin/victoria-panels .local/bin/victoria-settings
       .config/wallust .config/wlogout .config/waybar .config/rofi
       .config/fish .config/hypr .config/swaync)

# Custom XDG locations inside HOME are captured at their effective path; one
# outside HOME cannot be restored safely from here, so refuse (exit 3).
xdg_config="${XDG_CONFIG_HOME:-$HOME/.config}"
xdg_state="${XDG_STATE_HOME:-$HOME/.local/state}"
if [[ "$xdg_config" != "$HOME/.config" ]]; then
  real=$(realpath -m -- "$xdg_config")
  [[ "$real" == "$home/"* ]] || die 3 "XDG_CONFIG_HOME is outside HOME ($xdg_config); back it up by hand"
  for name in mango wallust wlogout waybar rofi fish hypr swaync; do paths+=("${real#"$home/"}/$name"); done
fi
if [[ "$xdg_state" != "$HOME/.local/state" ]]; then
  real=$(realpath -m -- "$xdg_state")
  [[ "$real" == "$home/"* ]] || die 3 "XDG_STATE_HOME is outside HOME ($xdg_state); back it up by hand"
  paths+=("${real#"$home/"}/victoria")
fi

# When ~/.config/mango is a symlink (GNU Stow), capture the real tree too:
# tar keeps the link itself as a link, so the target needs its own entry.
if [[ -e "$home/.config/mango" || -L "$home/.config/mango" ]]; then
  if root=$(realpath -e -- "$home/.config/mango" 2>/dev/null); then
    [[ "$root" == "$home/"* ]] || die 4 "~/.config/mango resolves outside HOME: $root"
    [[ "$root" != "$home/.config/mango" ]] && paths+=("${root#"$home/"}")
  fi
fi
for rel in "${extra[@]}"; do
  [[ "$rel" != /* && "/$rel/" != */../* ]] || die 2 "--extra must be relative to HOME without '..': $rel"
  paths+=("$rel")
done

# The snapshot directory must never be inside a captured tree.
for rel in "${paths[@]}"; do
  case "$base/" in "$home/$rel/"*) die 4 "backup base $base is inside captured path $rel" ;; esac
  if [[ -e "$home/$rel" ]]; then
    real=$(realpath -e -- "$home/$rel")
    case "$base/" in "$real/"*) die 4 "backup base $base is inside captured path $rel" ;; esac
  fi
done

tmp=$(mktemp -d -- "$base/.staging.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
: > "$tmp/present.nul"
: > "$tmp/absent.nul"
declare -A seen=()
for rel in "${paths[@]}"; do
  [[ -n "${seen[$rel]:-}" ]] && continue
  seen[$rel]=1
  if [[ -e "$home/$rel" || -L "$home/$rel" ]]; then
    printf '%s\0' "$rel" >> "$tmp/present.nul"
  else
    printf '%s\0' "$rel" >> "$tmp/absent.nul"
  fi
done

tar_opts=()
tar --help 2>/dev/null | grep -q -- '--acls' && tar_opts+=(--acls)
tar --help 2>/dev/null | grep -q -- '--xattrs' && tar_opts+=(--xattrs)
if [[ -s "$tmp/present.nul" ]]; then
  tar "${tar_opts[@]}" -cpf "$tmp/files.tar" -C "$home" --null -T "$tmp/present.nul" \
    || die 5 "tar failed"
else
  tar -cf "$tmp/files.tar" -T /dev/null || die 5 "tar failed"
fi
tar -tf "$tmp/files.tar" >/dev/null || die 5 "tar listing failed"
{
  printf 'format=1\n'
  printf 'created=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  printf 'uid=%s\n' "$(id -u)"
  printf 'home=%s\n' "$home"
  [[ -L "$home/.config/mango" ]] && printf 'mango_link=%s\n' "$(readlink -- "$home/.config/mango")"
} > "$tmp/META"
(cd "$tmp" && sha256sum files.tar present.nul absent.nul META > SHA256SUMS \
  && sha256sum --quiet -c SHA256SUMS) || die 5 "checksum verification failed"

suffix=${tmp##*.}
id="$(date -u +%Y%m%dT%H%M%SZ)-${suffix}"
chmod 0700 -- "$tmp"
mv -T -- "$tmp" "$base/$id"
trap - EXIT
((quiet)) || printf 'Snapshot: %s\n' "$base/$id"
((quiet)) && printf '%s\n' "$base/$id"
exit 0

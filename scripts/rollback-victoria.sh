#!/usr/bin/env bash
# Restore a snapshot made by backup-victoria.sh (architecture section 5).
#
# Works from a plain text console: only bash, coreutils, tar and sha256sum are
# used; no display, D-Bus, Python or Rust. Installed outside the configuration
# tree, in ~/.local/lib/victoria-recovery/, so it still works when
# ~/.config/mango is broken.
#
# Usage:
#   rollback-victoria.sh --list
#   rollback-victoria.sh --check ID
#   rollback-victoria.sh --restore ID [--yes]
#   Options: --base DIR (default ~/.local/state/victoria-backups)
#
# --check validates the snapshot (owner, permissions, SHA256SUMS, manifest
# names, archive members) and extracts it into a private staging directory.
# --restore does the same, takes a rescue snapshot of the current state, then
# puts every captured path back (symlinks stay symlinks) and removes the paths
# that did not exist when the snapshot was taken. Progress is journaled.
#
# Exit codes: 0 ok, 1 cancelled, 2 usage, 3 snapshot not found,
# 4 invalid or unsafe snapshot, 5 checksum failure, 6 restore failed
# (the journal and the rescue snapshot are printed).
set -uo pipefail
umask 077

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
base="${HOME}/.local/state/victoria-backups"
action=""
id=""
assume_yes=0

usage() { sed -n '9,14p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
die() { printf 'rollback-victoria: %s\n' "$2" >&2; exit "$1"; }
say() { printf '%s\n' "$*"; }

while (($#)); do
  case "$1" in
    --list) action=list; shift ;;
    --check|--restore)
      action=${1#--}
      id=${2:-}
      [[ -n "$id" ]] || usage
      shift 2 ;;
    --base) base=${2:?--base needs a directory}; shift 2 ;;
    --yes|-y) assume_yes=1; shift ;;
    -h|--help) usage ;;
    *) printf 'rollback-victoria: unknown argument: %s\n' "$1" >&2; usage ;;
  esac
done
[[ -n "$action" ]] || usage

home=$(realpath -e -- "$HOME") || die 4 "HOME does not exist"
uid=$(id -u)
ID_RE='^[0-9]{8}T[0-9]{6}Z-[A-Za-z0-9]{8}$'
MEMBERS=(files.tar present.nul absent.nul META)

tar_opts=()
tar --help 2>/dev/null | grep -q -- '--acls' && tar_opts+=(--acls)
tar --help 2>/dev/null | grep -q -- '--xattrs' && tar_opts+=(--xattrs)

# A manifest name: relative, no '.', '..' or empty components, no newline.
valid_name() {
  local rel=$1 part
  [[ -n "$rel" && "$rel" != /* && "$rel" != *$'\n'* ]] || return 1
  local IFS=/
  for part in $rel; do
    [[ -n "$part" && "$part" != . && "$part" != .. ]] || return 1
  done
  return 0
}

# The parent of HOME/rel must be reachable without symlinks, inside HOME.
plain_parent() {
  local rel=$1 parent
  parent=$(dirname -- "$rel")
  [[ "$parent" == . ]] && return 0
  [[ "$(realpath -m -- "$home/$parent")" == "$home/$parent" ]]
}

read_list() { # file -> array named by $2
  local -n out=$2
  out=()
  local rel
  while IFS= read -r -d '' rel; do out+=("$rel"); done < "$1"
}

# Every check that does not need extraction. Sets dir, present[], absent[].
verify() {
  [[ "$id" =~ $ID_RE ]] || die 2 "invalid snapshot id: $id"
  [[ -d "$base" && ! -L "$base" ]] || die 3 "no snapshot directory at $base"
  base=$(realpath -e -- "$base")
  dir="$base/$id"
  [[ -e "$dir" || -L "$dir" ]] || die 3 "snapshot not found: $dir"
  [[ -d "$dir" && ! -L "$dir" ]] || die 4 "not a directory: $dir"
  [[ "$(stat -c %u -- "$dir")" == "$uid" ]] || die 4 "snapshot not owned by you: $dir"
  (( (8#$(stat -c %a -- "$dir")) & 8#022 )) && die 4 "snapshot directory is writable by others: $dir"
  local name entry
  for name in "${MEMBERS[@]}" SHA256SUMS; do
    entry="$dir/$name"
    [[ -f "$entry" && ! -L "$entry" ]] || die 4 "missing or not a regular file: $name"
    [[ "$(stat -c %u -- "$entry")" == "$uid" ]] || die 4 "not owned by you: $name"
    (( (8#$(stat -c %a -- "$entry")) & 8#022 )) && die 4 "writable by others: $name"
  done
  # SHA256SUMS must name exactly the four members, nothing else.
  local listed
  listed=$(awk '{ sub(/^\*/, "", $2); print $2 }' "$dir/SHA256SUMS" | sort | tr '\n' ' ')
  [[ "$listed" == "META absent.nul files.tar present.nul " ]] || die 4 "SHA256SUMS does not list exactly the snapshot files"
  awk 'NF != 2 || $1 !~ /^[0-9a-f]{64}$/ { exit 1 }' "$dir/SHA256SUMS" || die 4 "malformed SHA256SUMS"
  (cd -- "$dir" && sha256sum --quiet --strict -c SHA256SUMS) >/dev/null 2>&1 || die 5 "checksum mismatch in $dir"
  grep -qx 'format=1' "$dir/META" || die 4 "unknown snapshot format"
  grep -qx "uid=$uid" "$dir/META" || die 4 "snapshot belongs to another user"
  grep -qxF "home=$home" "$dir/META" || die 4 "snapshot was made for another HOME"
  read_list "$dir/present.nul" present
  read_list "$dir/absent.nul" absent
  local rel
  for rel in "${present[@]}" "${absent[@]}"; do
    valid_name "$rel" || die 4 "unsafe name in manifest: $(printf '%q' "$rel")"
    plain_parent "$rel" || die 4 "a parent of $rel is a symlink now; restore it by hand"
  done
  # Every archive member must belong to a captured path.
  local member ok
  while IFS= read -r member; do
    member=${member%/}
    valid_name "$member" || die 4 "unsafe archive member: $(printf '%q' "$member")"
    ok=0
    for rel in "${present[@]}"; do
      if [[ "$member" == "$rel" || "$member" == "$rel/"* ]]; then ok=1; break; fi
    done
    ((ok)) || die 4 "archive member outside the manifest: $member"
  done < <(tar -tf "$dir/files.tar")
}

extract() { # -> staging
  staging=$(mktemp -d -- "$base/.restore.XXXXXXXX") || die 6 "cannot create staging directory"
  chmod 0700 -- "$staging"
  if ! tar "${tar_opts[@]}" -xpf "$dir/files.tar" -C "$staging" 2>"$staging.err"; then
    local message; message=$(cat -- "$staging.err"); rm -f -- "$staging.err"
    rm -rf -- "$staging"
    die 4 "archive cannot be extracted: $message"
  fi
  rm -f -- "$staging.err"
  local rel
  for rel in "${present[@]}"; do
    [[ -e "$staging/$rel" || -L "$staging/$rel" ]] || { rm -rf -- "$staging"; die 4 "archive lacks $rel"; }
  done
}

summary() {
  local created count_p count_a size
  created=$(sed -n 's/^created=//p' "$1/META" 2>/dev/null)
  count_p=$(tr -cd '\0' < "$1/present.nul" 2>/dev/null | wc -c)
  count_a=$(tr -cd '\0' < "$1/absent.nul" 2>/dev/null | wc -c)
  size=$(du -sh -- "$1" 2>/dev/null | cut -f1)
  printf '%s  %s  %s captured, %s absent, %s' "${1##*/}" "${created:-?}" "$count_p" "$count_a" "${size:-?}"
}

case "$action" in
list)
  [[ -d "$base" ]] || { say "No snapshots in $base"; exit 0; }
  found=0
  while IFS= read -r -d '' entry; do
    name=${entry##*/}
    [[ "$name" =~ $ID_RE ]] || continue
    found=1
    if (cd -- "$entry" 2>/dev/null && sha256sum --quiet --strict -c SHA256SUMS) >/dev/null 2>&1; then
      say "$(summary "$entry")  [ok]"
    else
      say "$name  [damaged]"
    fi
  done < <(find "$base" -mindepth 1 -maxdepth 1 -type d -print0 | sort -z)
  ((found)) || say "No snapshots in $base"
  exit 0 ;;
check)
  verify
  extract
  rm -rf -- "$staging"
  say "Snapshot $id is valid: ${#present[@]} captured, ${#absent[@]} absent paths."
  exit 0 ;;
esac

# ---------- restore ----------
verify
if ((!assume_yes)); then
  say "This replaces these paths under $home with snapshot $id:"
  printf '  %s\n' "${present[@]}"
  ((${#absent[@]})) && { say "and removes these if they exist now:"; printf '  %s\n' "${absent[@]}"; }
  [[ -t 0 ]] || die 1 "not a terminal; rerun with --yes to confirm"
  read -r -p "Type yes to continue: " answer
  [[ "$answer" == yes ]] || die 1 "cancelled"
fi
extract
trap 'rm -rf -- "$staging"' EXIT

# Rescue snapshot of the current state, covering every path about to change.
backup="$here/backup-victoria.sh"
[[ -r "$backup" ]] || die 6 "backup-victoria.sh not found next to this script; refusing to restore without a rescue snapshot"
extras=()
for rel in "${present[@]}" "${absent[@]}"; do extras+=(--extra "$rel"); done
rescue=$(bash "$backup" --quiet --base "$base" "${extras[@]}") || die 6 "rescue snapshot failed; nothing was changed"
say "Rescue snapshot: $rescue"

journal="$base/${id}.restore-$(date -u +%Y%m%dT%H%M%SZ).journal"
log() { printf '%s\t%s\n' "$1" "$2" >> "$journal"; }
fail() {
  log failed "$1"
  printf 'rollback-victoria: restore failed at %s\n  journal: %s\n  rescue snapshot: %s\n' "$1" "$journal" "$rescue" >&2
  exit 6
}
log begin "$id"
log rescue "${rescue##*/}"

# Parents first; a path inside one already restored came back with it.
mapfile -d '' ordered < <(printf '%s\0' "${present[@]}" | awk 'BEGIN { RS = "\0"; ORS = "\0" } { print length($0) "\t" $0 }' | sort -z -n | cut -z -f2-)
done_paths=()
for rel in "${ordered[@]}"; do
  [[ -n "$rel" ]] || continue
  skip=0
  for parent in "${done_paths[@]}"; do
    [[ "$rel" == "$parent/"* ]] && { skip=1; break; }
  done
  if ((skip)); then log covered "$rel"; continue; fi
  target="$home/$rel"
  mkdir -p -- "$(dirname -- "$target")" || fail "$rel"
  aside=""
  if [[ -e "$target" || -L "$target" ]]; then
    aside="$target.victoria-rollback-$$"
    mv -T -- "$target" "$aside" || fail "$rel"
    log aside "$rel"
  fi
  if ! mv -T -- "$staging/$rel" "$target"; then
    [[ -n "$aside" ]] && mv -T -- "$aside" "$target"
    fail "$rel"
  fi
  [[ -n "$aside" ]] && rm -rf -- "$aside"
  log restored "$rel"
  done_paths+=("$rel")
done

for rel in "${absent[@]}"; do
  target="$home/$rel"
  if [[ -e "$target" || -L "$target" ]]; then
    rm -rf -- "$target" || fail "$rel"
    log removed "$rel"
  fi
done
log done "$id"
say "Restored snapshot $id."
say "Journal: $journal"
say "Undo with: $0 --restore ${rescue##*/}"
exit 0

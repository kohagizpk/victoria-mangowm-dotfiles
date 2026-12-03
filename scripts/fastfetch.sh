#!/usr/bin/env bash
# fastfetch with a random image from ~/Pictures/Fastfetch as the logo.
# Drop .png/.jpg/.webp/.gif files there; with none, the bundled instructions
# image shows; delete that too to get the distro's own ASCII logo.
dir="${VICTORIA_FASTFETCH_DIR:-$HOME/Pictures/Fastfetch}"
example="victoria-example.png"
shopt -s nullglob nocaseglob
images=()
for image in "$dir"/*.{png,jpg,jpeg,webp,gif}; do
    [[ "${image##*/}" == "$example" ]] || images+=("$image")
done
(( ${#images[@]} )) || { [[ -f "$dir/$example" ]] && images=("$dir/$example"); }
if (( ${#images[@]} )); then
    exec fastfetch --logo-type kitty --logo "${images[RANDOM % ${#images[@]}]}" "$@"
fi
exec fastfetch --logo-type auto "$@"

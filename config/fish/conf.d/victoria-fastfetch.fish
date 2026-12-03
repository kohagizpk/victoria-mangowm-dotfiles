# Victoria: `fastfetch` shows a random image from ~/Pictures/Fastfetch as the logo.
# Run `command fastfetch` for the plain program.
function fastfetch --wraps fastfetch --description 'fastfetch with an image from ~/Pictures/Fastfetch'
    bash ~/.config/mango/scripts/fastfetch.sh $argv
end

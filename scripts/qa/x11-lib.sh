# x11-lib.sh — source this for the two X11 details that differ between
# distributions: ImageMagick's pixel count and xdotool's function keys.

# ae_pixels A B [DIFF_IMAGE] — print how many pixels differ between two images.
# ImageMagick 6 prints "N" and 7.1 prints "N (fraction)"; either may write a
# large count as 1.024e+06. Prints nothing and returns 2 when the comparison
# itself fails, so that a failure never reads as "no difference".
ae_pixels() {
  local out status=0
  out="$(compare -metric AE "$1" "$2" "${3:-null:}" 2>&1)" || status=$?
  [ "$status" -le 1 ] || return 2
  printf '%s\n' "${out%% *}" |
    awk '/^[0-9]+([.][0-9]+)?([eE][+]?[0-9]+)?$/ { printf "%d\n", $1; ok = 1 }
         END { exit !ok }' || return 2
}

# keycode_of KEYSYM — print the keycode that carries KEYSYM unshifted, to press
# a function key with `xdotool key "ctrl+$(keycode_of F3)"`. By name, xdotool
# adds Alt with newer keyboard data, because F3 is also on the key's higher
# levels, and the X server then takes Ctrl+Alt+F3 as a terminal switch.
keycode_of() {
  xmodmap -pke |
    awk -v want="$1" '$1 == "keycode" && $4 == want && !found { print $2; found = 1 }
                      END { exit !found }'
}

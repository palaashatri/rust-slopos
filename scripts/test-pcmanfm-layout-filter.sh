#!/usr/bin/env bash
# test-pcmanfm-layout-filter.sh — checks the awk filter that start-slopos-i uses to
# drop the old [*] appearance section from PCManFM's desktop layout file.
# The program is read from the script itself, so the test exercises the shipped
# filter, not a copy. It must hold for LF and CRLF files, indented headers, and
# the retained icon sections must come out byte-for-byte.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT="$ROOT/scripts/start-slopos-i"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# Pull the single-quoted awk program out of the line that filters the layout.
program="$(sed -n "s/^ *awk '\(.*\)' \"\\\$pcmanfm_layout\"\$/\1/p" "$SCRIPT")"
if [ -z "$program" ]; then
  echo "FAIL could not find the pcmanfm layout awk filter in $SCRIPT" >&2
  exit 1
fi

failed=0
check() { # check NAME CONDITION...
  local name="$1"; shift
  if "$@"; then echo "PASS $name"; else echo "FAIL $name"; failed=1; fi
}

# Old appearance section followed by two icon sections (as PCManFM writes them).
printf '[*]\nwallpaper=/old/wall.png\ndesktop_bg=#111111\n[Desktop Item 1]\nx=10\ny=20\n[Desktop Item 2]\nx=30\ny=40\n' > "$WORK/lf.conf"
printf '[*]\r\nwallpaper=/old/wall.png\r\ndesktop_bg=#111111\r\n[Desktop Item 1]\r\nx=10\r\ny=20\r\n[Desktop Item 2]\r\nx=30\r\ny=40\r\n' > "$WORK/crlf.conf"
printf '  [*]  \nwallpaper=/old/wall.png\n  [Desktop Item 1]\nx=10\n' > "$WORK/indented.conf"

awk "$program" "$WORK/lf.conf" > "$WORK/lf.out"
awk "$program" "$WORK/crlf.conf" > "$WORK/crlf.out"
awk "$program" "$WORK/indented.conf" > "$WORK/indented.out"

check "LF: the old appearance section is dropped" \
  bash -c "! grep -q 'wallpaper=/old' '$WORK/lf.out'"
check "LF: icon sections are kept unchanged" \
  bash -c "diff <(sed -n '/Desktop Item 1/,\$p' '$WORK/lf.conf') <(sed -n '/Desktop Item 1/,\$p' '$WORK/lf.out') >/dev/null"
check "CRLF: the old appearance section is dropped (regression: [*] with a CR stayed)" \
  bash -c "! grep -q 'wallpaper=/old' '$WORK/crlf.out'"
check "CRLF: icon sections keep their CRLF endings unchanged" \
  bash -c "diff <(sed -n '/Desktop Item 1/,\$p' '$WORK/crlf.conf') <(sed -n '/Desktop Item 1/,\$p' '$WORK/crlf.out') >/dev/null"
check "indented [*] header is treated as the appearance section" \
  bash -c "! grep -q 'wallpaper=/old' '$WORK/indented.out'"

exit "$failed"

# xvfb-lib.sh — source this from a QA harness to get its own X display.
#
#   start_xvfb LOG [EXTRA Xvfb ARGS...]
#
# Xvfb picks a free display number itself and reports it through -displayfd,
# so two harnesses (or two runs of one) never share a server and never send
# pointer events to each other's windows. Sets XVFB (the pid) and exports
# DISPLAY; returns non-zero, with the log printed, when the server did not
# start. The caller owns killing $XVFB.
start_xvfb() {
  local log="$1" dfile
  shift
  dfile="$(mktemp)" || return 1
  Xvfb -displayfd 3 -screen 0 1280x800x24 -nolisten tcp -noreset "$@" \
    3>"$dfile" >"$log" 2>&1 &
  XVFB=$!
  for _ in $(seq 1 100); do
    [ -s "$dfile" ] && break
    kill -0 "$XVFB" 2>/dev/null || break
    sleep 0.1
  done
  if [ ! -s "$dfile" ]; then
    echo "start_xvfb: the X server did not start" >&2
    cat "$log" >&2
    rm -f "$dfile"
    XVFB=
    return 1
  fi
  export DISPLAY=":$(head -n1 "$dfile")"
  rm -f "$dfile"
}

#!/bin/sh
# Streams two periodic signals to one plot until Ctrl-C, to try cursors and the trigger.
#
#   scripts/scope.sh                    build this checkout (release) and stream to it
#   COMPLOT=complot scripts/scope.sh    stream to another binary, e.g. the installed one
#
# Signals, sampled at 1 kHz and sent in 20 ms batches:
#   wave  2 Hz sine plus its 3rd harmonic, with a little noise
#   step  1 Hz square wave through a 20 ms first-order lag, so its edges have a slope
# Right-click on "step" near 0 and choose Trigger: the picture stands still.
# Set "Max points" in the panel to keep memory bounded on long runs.
#
# It only touches its own plot, ztry_scope, and closes it on exit.
set -u
cd "$(dirname "$0")/.." || exit 1

if [ -z "${COMPLOT:-}" ]; then
  cargo build --release || exit 1
  COMPLOT=${CARGO_TARGET_DIR:-target}/release/complot
fi

trap '"$COMPLOT" ztry_scope --close' EXIT
trap 'exit 130' INT TERM

awk 'BEGIN {
  srand()
  pi = atan2(0, -1)
  rate = 1000; batch = 20; lag = exp(-1 / (0.02 * rate)); step = 0
  print "t,wave,step"
  for (i = 0; ; i++) {
    t = i / rate
    wave = sin(2 * pi * 2 * t) + 0.3 * sin(2 * pi * 6 * t) + 0.05 * (rand() - 0.5)
    target = (t - int(t) < 0.5) ? 0.8 : -0.8
    step = lag * step + (1 - lag) * target
    printf "%.3f,%.4f,%.4f\n", t, wave, step
    if (i % batch == batch - 1) { fflush(); system("sleep 0.02") }
  }
}' | "$COMPLOT" ztry_scope --create --aes "x=t y=wave,step" -

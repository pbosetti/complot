#!/bin/sh
# Quick hands-on test of complot: checks a few commands, streams data to some
# plots, then leaves the windows open to play with until you press Enter.
#
#   scripts/try.sh                    build this checkout and test it
#   COMPLOT=complot scripts/try.sh    test another binary, e.g. the installed one
#
# It only touches its own plots, named ztry_*.
set -u
cd "$(dirname "$0")/.." || exit 1

if [ -z "${COMPLOT:-}" ]; then
  cargo build || exit 1
  COMPLOT=${CARGO_TARGET_DIR:-target}/debug/complot
fi

plots="ztry_a ztry_b ztry_aes ztry_text"
failed=0

close_all() {
  for p in $plots; do "$COMPLOT" "$p" --close; done
}
trap close_all EXIT
trap 'exit 130' INT TERM

# check WHAT EXPECTED_STATUS ACTUAL_STATUS
check() {
  if [ "$2" -eq "$3" ]; then
    echo "ok    $1"
  else
    echo "FAIL  $1 (exit status $3, expected $2)"
    failed=1
  fi
}

# About five seconds of live data; `id` is a good column for colour.
stream() {
  awk 'BEGIN {
    print "t,temp,pres,id"
    for (i = 0; i < 100; i++) {
      t = i / 10
      printf "%g,%g,%g,%d\n", t, sin(t), 2 + cos(t / 2), i % 3
      fflush()
      system("sleep 0.05")
    }
  }'
}

echo "streaming to four windows..."
stream | "$COMPLOT" - --create ztry_a: ztry_b: ztry_aes: --aes "x=t y=temp,pres"
check "one stream, three plots" 0 $?

# The default mapping cannot draw a text column, so complot reports an error here.
printf 't,sensor,temp\n0,s1,20\n1,s2,23\n2,s1,21\n3,s2,24\n' |
  "$COMPLOT" ztry_text --create - 2>/dev/null
check "a text column is rejected by default" 1 $?

"$COMPLOT" ztry_missing -y 1 2>/dev/null
check "pushing to a plot that is not open fails" 1 $?

for p in $plots; do
  "$COMPLOT" --list | grep -qx "$p"
  check "$p is open" 0 $?
done

cat <<'END'

Try by hand:
  ztry_a, ztry_b  no --aes: pick x, y, colour (id) and z in the strip above the plot
  ztry_aes        has --aes: no strip
  ztry_text       starts empty: choose "sensor" as the colour to draw it

Press Enter to close these windows.
END
read -r _
exit $failed

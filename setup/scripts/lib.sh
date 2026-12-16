# Helpers for driving the setup window with real input. Sourced inside `hs-rig.sh run -- bash` : start / click / shot / stop helpers for the setup window
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
SHOTS=${SHOTS:-$ROOT/target/setup-shots}; mkdir -p "$SHOTS"
BIN=${BIN:-$ROOT/target/debug/simple-screensharing-setup}
OX=0; OY=0; PID=
start() {   # start ENV=VAL ... : launches the window, finds its origin
  swaymsg focus output HEADLESS-2 >/dev/null
  env "$@" $BIN >$SHOTS/last.log 2>&1 & PID=$!
  sleep 2.5
  read OX OY <<<$(swaymsg -t get_tree | jq -r ".. | objects | select(.pid? == $PID) | \"\(.rect.x) \(.rect.y)\"" | head -1)
}
click() {   # click X Y (window coordinates)
  swaymsg seat - cursor set $((OX+$1)) $((OY+$2)) >/dev/null; sleep 0.15
  swaymsg seat - cursor press button1 >/dev/null; sleep 0.08; swaymsg seat - cursor release button1 >/dev/null; sleep 0.5
}
shot() { grim -g "$OX,$OY 520x576" $SHOTS/$1.png; }
alive() { kill -0 $PID 2>/dev/null && echo "$1: window still open" || echo "$1: window closed"; }
stop() { kill $PID 2>/dev/null; wait $PID 2>/dev/null; }

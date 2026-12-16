#!/usr/bin/env bash
# shots.sh LANG [STATE...] : a screenshot of each state of the setup window (the mockup's 17 states, plus "-d" = Details open)
# in the headless rig. Needs `HS_ONLY_SWAY=1 client/scripts/hs-rig.sh up` and a debug build of the setup program.
#   SCRATCH=<rig scratch> setup/scripts/shots.sh en            -> target/setup-shots/en-<state>.png
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SHOTS=${SHOTS:-$ROOT/target/setup-shots}; mkdir -p "$SHOTS"
L=${1:-en}; shift
STATES=${*:-install downloading downloading-d building building-d permission stop done installed update repairing repairing-d repaired uninstall removing removed running space failed failed-d failed-update failed-update-d stopped}
for s in $STATES; do
  "$ROOT/client/scripts/hs-rig.sh" run -- bash -c '
    swaymsg focus output HEADLESS-2 >/dev/null
    env SSS_SETUP_FAKE=1 SSS_SETUP_SHOW='"$s"' SSS_SETUP_LANG='"$L"' '"$ROOT"'/target/debug/simple-screensharing-setup >/dev/null 2>&1 & P=$!
    sleep 2
    g=$(swaymsg -t get_tree | jq -r ".. | objects | select(.pid? == $P) | \"\(.rect.x),\(.rect.y) \(.rect.width)x\(.rect.height)\"" | head -1)
    grim -g "$g" '"$SHOTS/$L-$s"'.png; kill $P; wait $P 2>/dev/null'
done

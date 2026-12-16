source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
echo "== A: first install, cancel, delete downloads, install to the end"
start SSS_SETUP_FAKE=1 SSS_SETUP_SPEED=1 SSS_SETUP_FAKE_SPEED=1 SSS_SETUP_LANG=en
shot A1-home
click 452 543; sleep 2; shot A2-installing        # Install
click 452 543; sleep 0.5; shot A3-stopq           # Cancel -> question
click 288 359; sleep 1.2; shot A4-stopped         # Stop
click 440 138; sleep 0.8; shot A5-wiped           # "Delete them" (note button, right side)
click 452 543; sleep 14; shot A6-late             # Install again, wait
sleep 6; shot A7-done
alive A7
stop

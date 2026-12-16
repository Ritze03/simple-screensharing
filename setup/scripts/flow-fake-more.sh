source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
echo "== B: installed + update available: shortcuts live, update, done without shortcuts, close"
start SSS_SETUP_FAKE=1 SSS_SETUP_FAKE_INSTALLED=1 SSS_SETUP_FAKE_UPDATE=1 SSS_SETUP_FAKE_SPEED=4 SSS_SETUP_LANG=en
sleep 1; shot B1-installed
click 100 342; sleep 0.8; shot B2-desktop-off
click 100 378; sleep 0.8; shot B3-both-off
click 434 119; sleep 5; shot B4-updated
click 334 543; sleep 1; alive B4; stop
echo "== C: repair fails (build), try again, back, uninstall"
start SSS_SETUP_FAKE=1 SSS_SETUP_FAKE_INSTALLED=1 SSS_SETUP_FAKE_FAIL=build SSS_SETUP_FAKE_SPEED=3 SSS_SETUP_LANG=en
sleep 2; click 435 128; sleep 4; shot C1-repair-failed
click 452 543; sleep 1; shot C2-retry-running
sleep 4; shot C3-failed-again
click 348 543; sleep 1.5; shot C4-back-installed
click 435 194; sleep 0.6; shot C5-ask
click 442 543; sleep 4; shot C6-removed
click 404 543; sleep 1.5; shot C7-install-again-home
stop
echo "== D: window close during work, running, disk"
start SSS_SETUP_FAKE=1 SSS_SETUP_FAKE_INSTALLED=0 SSS_SETUP_FAKE_SPEED=1 SSS_SETUP_LANG=de
click 452 543; sleep 1.5
swaymsg "[pid=$PID] kill" >/dev/null; sleep 1; shot D1-close-question; alive D1
click 392 359; sleep 0.5; shot D2-keep-going
swaymsg "[pid=$PID] kill" >/dev/null; sleep 0.8; click 288 359; sleep 1.5; shot D3-stopped-de; alive D3
stop
start SSS_SETUP_FAKE=1 SSS_SETUP_FAKE_FAIL=running SSS_SETUP_LANG=en
click 452 543; sleep 2; shot D4-running
click 348 543; sleep 1.2; shot D5-back
stop
start SSS_SETUP_FAKE=1 SSS_SETUP_FAKE_FAIL=disk SSS_SETUP_LANG=en
click 452 543; sleep 2; shot D6-space
stop
start SSS_SETUP_FAKE=1 SSS_SETUP_FAKE_FAIL=admin SSS_SETUP_FAKE_SPEED=4 SSS_SETUP_LANG=en
click 452 543; sleep 6; shot D7-admin; sleep 3; shot D8-after-admin
stop

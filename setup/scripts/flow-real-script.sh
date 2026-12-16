source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
R=$HOME/tmp/sss-gui-real   # prepare: mkdir -p $R/srv; copy client/packaging/windows/test-install/mk.sh there; T=$R ./mk.sh a master; T=$R ./mk.sh b master a client/src/m.rs; serve $R/srv on port 8766
REAL="SSS_SETUP_POWERSHELL=$HOME/tmp/pwsh/pwsh SSS_SETUP_SCRIPT=$ROOT/win-install.ps1 DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1 SSS_TEST_FAKE_BUILD=1 TMPDIR=$HOME/tmp SSS_SETUP_LANG=en"
EXTRA="SSS_SETUP_EXTRA_ARGS=-ApiBase http://127.0.0.1:8766/api -CodeloadBase http://127.0.0.1:8766/code -InstallDir $R/inst -ToolsDir $R/tools -StartMenuDir $R/sm -DesktopDir $R/desk"
echo "== E: real script (pwsh, fake GitHub): install, cancel (process tree), install, shortcuts, uninstall"
start $REAL "$EXTRA" SSS_TEST_SLOW=8
shot E1-status
click 452 543; sleep 4; shot E2-running
pgrep -f "$ROOT/win-install.ps1" | sed 's/^/script pid: /'
click 452 543; sleep 0.6; click 288 359; sleep 1.5; shot E3-stopped
echo "after Stop, script processes left:"; pgrep -f "$ROOT/win-install.ps1" | wc -l
ls $R/inst 2>&1 | head -2
stop
echo "-- second run, no slowdown"
start $REAL "$EXTRA"
click 452 543; sleep 6; shot E4-done
echo "installed: $(ls $R/inst)"; echo "sm: $(ls $R/sm) desk: $(ls $R/desk)"; tr -d ' \n' < $R/inst/install.json; echo
stop
echo "-- third start: installed screen from the real -Status, untick desktop, then uninstall"
start $REAL "$EXTRA"
sleep 3; shot E5-installed
click 100 286; sleep 3; shot E6-desktop-off
echo "sm: $(ls $R/sm) desk: [$(ls $R/desk)]"; tr -d ' \n' < $R/inst/install.json; echo
click 435 194; sleep 0.8; click 442 543; sleep 4; shot E7-removed
echo "after uninstall: inst: $(ls $R/inst 2>&1) tools: $(ls $R/tools 2>&1) sm: [$(ls $R/sm)]"
stop

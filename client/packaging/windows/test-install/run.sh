#!/usr/bin/env bash
# Runs win-install.ps1 against a fake GitHub (python http.server) with the fake build, under PowerShell 7 on Linux.
# Usage: run.sh [SCRIPT]   (default: the repo's win-install.ps1). Work dir: $WORK or a fresh dir under ~/tmp (never /tmp).
HERE=$(cd "$(dirname "$0")" && pwd)
export TMPDIR=$HOME/tmp DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1 SSS_TEST_FAKE_BUILD=1
T=${WORK:-$(mktemp -d "$HOME/tmp/sss-install-test.XXXXXX")}; mkdir -p "$T"; export T; cp "$HERE/mk.sh" "$T/mk.sh"; cd "$T"
PW=${PW:-$HOME/tmp/pwsh/pwsh}; S=${1:-$HERE/../../../../win-install.ps1}
rm -rf inst inst.* sm desk tools srv zp; rm -f zp.zip; mkdir -p srv tools/x
python3 -m http.server 8765 -d srv >/dev/null 2>&1 & SP=$!
trap "kill $SP" EXIT; sleep 1
I() { $PW -NoProfile -File $S -ApiBase http://127.0.0.1:8765/api -CodeloadBase http://127.0.0.1:8765/code -InstallDir $T/inst -ToolsDir $T/tools -StartMenuDir $T/sm -DesktopDir $T/desk "$@"; echo "[exit $?]"; }
st() { echo "-- install.json: $(tr -d ' \n' < inst/install.json 2>/dev/null | cut -c1-120) | sm:$(ls sm 2>/dev/null) desk:$(ls desk 2>/dev/null) | siblings:$(ls -d inst.* 2>/dev/null) tools:$(ls tools)"; }
echo "== 0 branch missing and master missing"; I -Branch dev; st
./mk.sh a master; ./mk.sh b dev
echo "== 1 install -Branch dev"; I -Branch dev; st
echo "== 2 rerun, branch from install.json"; I; st
echo "== 3 CheckOnly up to date"; I -CheckOnly
./mk.sh c dev b docs/readme.md CHANGELOG.md; echo "== 4 docs-only commit"; I; st
./mk.sh d dev c client/src/main.rs; rm -f desk/*; echo "== 5 CheckOnly then client commit, desktop lnk was deleted"; I -CheckOnly; I; st
echo "== 6 failed swap + Restart relaunches old"; ./mk.sh e dev d Cargo.lock; rm -f inst/started.log; SSS_TEST_FAIL_SWAP=1 I -Restart; sleep 1; st; cat inst/started.log
echo "== 7 app running"; cp /usr/bin/sleep inst/sleeper; inst/sleeper 40 & AP=$!; sleep 1; I; st
echo "== 8 WaitForPid timeout"; I -WaitForPid $AP -WaitTimeoutSec 2 -NoPause; st
echo "== 9 WaitForPid, app exits, Restart"; rm -f inst/sleeper; (sleep 3; kill $AP) & I -WaitForPid $AP -WaitTimeoutSec 20 -Restart -NoPause; sleep 1; st; cat inst/started.log
echo "== 10 recorded branch deleted -> master"; rm srv/api/repos/Ritze03/simple-screensharing/commits/dev; I; st
echo "== 11 explicit other branch name missing, master still there"; I -Branch nosuch; st
echo "== 12 remove"; I -Remove; st; ls tools 2>&1 | head -2
echo "== 13 scriptblock -Remove + iex"; I >/dev/null; $PW -NoProfile -c "& ([scriptblock]::Create((Get-Content -Raw $S))) -Remove -InstallDir $T/inst -ToolsDir $T/tools -StartMenuDir $T/sm -DesktopDir $T/desk; 'alive after remove'"; st
$PW -NoProfile -c "\$env:LOCALAPPDATA='$T/la'; \$env:SSS_TEST_FAKE_BUILD=''; \$ErrorActionPreference='Continue'; Get-Content -Raw $S | Invoke-Expression; \"alive EAP=\$ErrorActionPreference cwd=\$((Get-Location).Path)\"" 2>&1 | tail -4
echo; echo "######## new switches"; I -Remove >/dev/null; rm -rf sm desk inst.* tools; mkdir -p tools/x; ./mk.sh a master; ./mk.sh b dev
# ---- new switches (win-install.ps1 -Repair / -Shortcuts / -ShortcutsOnly / -Status / -CleanDownloads / -Progress json) ----
IQ() { $PW -NoProfile -File $S -ApiBase ${API:-http://127.0.0.1:8765/api} -CodeloadBase http://127.0.0.1:8765/code -InstallDir $T/inst -ToolsDir $T/tools -StartMenuDir $T/sm -DesktopDir $T/desk "$@"; }   # like I, without the exit line
J() { IQ -Progress json "$@" | python3 -I "$HERE/jsonl.py"; }       # pretty-prints the event stream and checks it is valid
echo "== 14 -Status when nothing is installed"; IQ -Status | python3 -I "$HERE/jsonl.py"
echo "== 15 first install with -Progress json, Start menu only"; J -Branch dev -Shortcuts start; st; cat inst/install.json | tr -d ' \n'; echo
echo "== 16 -Status, installed"; IQ -Status | python3 -I "$HERE/jsonl.py"
echo "== 17 -ShortcutsOnly (desktop,start / none / start)"; J -ShortcutsOnly -Shortcuts desktop,start; st; J -ShortcutsOnly -Shortcuts none; st; J -ShortcutsOnly -Shortcuts start; st
echo "== 18 update without -Shortcuts keeps the unticked desktop one away"; ./mk.sh f dev e client/src/x.rs; J; st
echo "== 19 a user-made desktop shortcut that was ticked off in install.json is removed on update, ticked-on one is kept"; J -ShortcutsOnly -Shortcuts desktop,start >/dev/null; ./mk.sh 1 dev f Cargo.toml; J >/dev/null; st
echo "== 20 old install.json (no shortcut fields): Start menu always, Desktop only where one exists"
python3 - "$T/inst/install.json" <<'EOF'
import json,sys; p=sys.argv[1]; d=json.load(open(p)); d.pop("desktop"); d.pop("start"); json.dump(d,open(p,"w"))
EOF
rm -f sm/*; ./mk.sh 2 dev 1 client/src/y.rs; J >/dev/null; st
python3 - "$T/inst/install.json" <<'EOF'
import json,sys; p=sys.argv[1]; d=json.load(open(p)); d.pop("desktop"); d.pop("start"); json.dump(d,open(p,"w"))
EOF
rm -f desk/*; ./mk.sh 3 dev 2 client/src/z.rs; J >/dev/null; st; echo "(a plain update must not have made a Desktop shortcut)"
echo "== 21 -Repair when up to date builds again"; I -CheckOnly; I -Repair; st; cat inst/install.json | tr -d ' \n'; echo
echo "== 22 app opened during the build: error code running, finished build kept, Retry does not build again"
./mk.sh 4 dev 3 client/src/w.rs; SSS_TEST_START_AT_SWAP=1 J; st; ls tools; IQ -Progress json | grep -c "Using the finished build"; st
echo "== 23 not enough disk: code disk with numbers"; ./mk.sh 5 dev 4 client/src/v.rs; SSS_TEST_FREE_GB=2.5 J; SSS_TEST_FREE_GB=2.5 IQ -Progress json | grep -c '"code":"disk"'
echo "== 24 offline: code network, old version still ok"; API=http://127.0.0.1:1 IQ -Progress json | python3 -I "$HERE/jsonl.py"
echo "== 25 -Status -Check: update yes / no"; IQ -Status -Check | python3 -I "$HERE/jsonl.py"; J >/dev/null; IQ -Status -Check | python3 -I "$HERE/jsonl.py"
echo "== 26 leftover downloads of a stopped first install, then -CleanDownloads"; I -Remove >/dev/null; mkdir -p tools/downloads; head -c 3000000 /dev/zero > tools/downloads/x.part; IQ -Status | python3 -I "$HERE/jsonl.py"; J -CleanDownloads; ls tools
echo "== 27 a swap stopped between its two renames: the next run restores the old version"; I -Branch dev >/dev/null; mv inst inst.old; IQ -Status | python3 -I "$HERE/jsonl.py"; ls -d inst inst.old 2>&1
echo "== 28 paths with a space and non-ASCII letters, json output is pure ASCII"
mv inst "inst x"; mkdir -p "$T/Jörg Müller"; mv "inst x" "$T/Jörg Müller/inst"; ./mk.sh 6 dev 5 client/src/u.rs
$PW -NoProfile -File $S -Progress json -ApiBase http://127.0.0.1:8765/api -CodeloadBase http://127.0.0.1:8765/code -InstallDir "$T/Jörg Müller/inst" -ToolsDir "$T/tools" -StartMenuDir "$T/sm" -DesktopDir "$T/desk" > out28.txt; echo "[exit $?]"; python3 -I "$HERE/jsonl.py" < out28.txt | tail -3; LC_ALL=C grep -c -P '[^\x00-\x7F]' out28.txt; ls "$T/Jörg Müller/inst" | head -3; rm -rf "$T/Jörg Müller"
echo "== 29 a commit that only touches setup/ is not an update"; I -Remove >/dev/null; I -Branch dev >/dev/null; IQ -Status -Check | grep -o "\"update[a-z_]*\":[^,}]*" | sed "s/^/before (no change yet): /"; ./mk.sh 7 dev 6 setup/src/main.rs setup/Cargo.toml; IQ -Status -Check | grep -o "\"update[a-z_]*\":[^,}]*"

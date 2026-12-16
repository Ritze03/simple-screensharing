#!/usr/bin/env bash
# Cross-build the Windows client on Linux (x86_64-pc-windows-gnu) and pack
# dist/simple-screensharing-windows.zip, a test package of the Windows client. Developer tool only:
# users install with win-install.ps1, which builds on their own PC. No Windows machine needed.
#
#   client/packaging/windows/package-from-linux.sh [SOURCE_ZIP]
#
# SOURCE_ZIP is an existing Windows package (default dist/simple-screensharing-windows.zip, made by
# package.ps1 or by an earlier run of this script). Its GStreamer 1.26.9 DLLs are reused: the exe is
# linked against them, and they go into the new package unchanged. The new zip is written to a temp
# name and moved into place last, and it is itself a valid SOURCE_ZIP for the next run.
# Prerequisites: rust target x86_64-pc-windows-gnu, mingw-w64 (gcc, binutils), zip, unzip, pkg-config.
# Scratch lives under target/win-package (never /tmp).
set -euo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
SRC=${1:-$REPO/dist/simple-screensharing-windows.zip}
OUT=$REPO/dist/simple-screensharing-windows.zip
WORK=$REPO/target/win-package
TARGET=x86_64-pc-windows-gnu
# rustc 1.99 crashes (ICE in rustybuzz layout) on this target; 1.96.1 is what the build was proven with.
TOOLCHAIN=${RUST_TOOLCHAIN:-1.96.1}
TARGET_DIR=${CARGO_TARGET_DIR:-$REPO/target}
PLUGINS_TXT=$REPO/client/packaging/windows/windows-plugins.txt

die() { echo "package-from-linux: $*" >&2; exit 1; }
[ -f "$SRC" ] || die "source package not found: $SRC (pass the path of an existing Windows package zip)"
for t in unzip zip x86_64-w64-mingw32-strip x86_64-w64-mingw32-objdump cargo; do
  command -v "$t" >/dev/null || die "missing tool: $t"
done

rm -rf "$WORK"; mkdir -p "$WORK/stage" "$WORK/lib"

# 1. Unpack the old package. Its entries use backslashes (unzip warns, exit status 1: fine) and an
#    empty share/ tree comes out without permissions, so fix those and drop it.
rc=0; unzip -q -o "$SRC" -d "$WORK/stage" || rc=$?
[ "$rc" -le 1 ] || die "unzip failed ($rc) on $SRC"
chmod -R u+rwX "$WORK/stage"
rm -rf "$WORK/stage/share"
rm -f "$WORK/stage/simple-screensharing-client.exe" "$WORK/stage/win-install.ps1"
[ -d "$WORK/stage/gst-plugins" ] || die "$SRC has no gst-plugins/ folder"

# 2. Import libraries for the linker: libX.dll -> X-0.dll (gstreamer-rs asks for -lglib-2.0 etc.;
#    mingw ld links straight against a DLL named libNAME.dll).
for f in "$WORK"/stage/*-0.dll; do
  b=$(basename "$f" -0.dll); ln -sf "$f" "$WORK/lib/lib$b.dll"
done

# 3. Build.
echo "building (this is slow the first time)..."
PKG_CONFIG_ALLOW_CROSS=1 \
CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-L native=$WORK/lib" \
  nice -n 15 cargo "+$TOOLCHAIN" build --locked --release --target $TARGET -j "${JOBS:-6}" \
    --manifest-path "$REPO/Cargo.toml" -p simple-screensharing-client
EXE=$TARGET_DIR/$TARGET/release/simple-screensharing-client.exe
[ -f "$EXE" ] || die "build produced no $EXE"
x86_64-w64-mingw32-strip -o "$WORK/stage/simple-screensharing-client.exe" "$EXE"
# The app's update button runs this installer from inside the package.
cp "$REPO/win-install.ps1" "$WORK/stage/win-install.ps1"

# 4. Checks: every imported DLL is bundled or a Windows system DLL; every curated plugin is there.
SYS='kernel32 user32 gdi32 advapi32 shell32 ole32 oleaut32 ws2_32 bcrypt ntdll msvcrt userenv
 shlwapi comdlg32 comctl32 imm32 winmm dwmapi dxgi d3d11 d3d12 d3d9 d3dcompiler_47 ncrypt crypt32
 secur32 setupapi version propsys uxtheme winspool mfplat mf mfreadwrite mfuuid wtsapi32 iphlpapi
 netapi32 rpcrt4 cfgmgr32 dbghelp psapi shcore opengl32 glu32 avrt mmdevapi dnsapi mswsock
 normaliz bcryptprimitives combase windowsapp runtimeobject ucrtbase dcomp dwrite d2d1 powrprof
 synchronization nvcuda nvml cuda vcruntime140 vcruntime140_1 msvcp140'
missing=0
check_imports() {
  local f=$1 d lc
  while read -r d; do
    lc=${d,,}; lc=${lc%.dll}
    case "$lc" in api-ms-win-*|ext-ms-win-*) continue;; esac
    [[ " $(echo $SYS) " == *" $lc "* ]] && continue
    [ -e "$WORK/stage/$d" ] || [ -e "$WORK/stage/${d,,}" ] && continue
    echo "  missing: $d (imported by $(basename "$f"))" >&2; missing=1
  done < <(x86_64-w64-mingw32-objdump -p "$f" | sed -n 's/^\s*DLL Name: //p')
}
check_imports "$WORK/stage/simple-screensharing-client.exe"
for f in "$WORK"/stage/gst-plugins/*.dll "$WORK/stage/gst-plugin-scanner.exe"; do check_imports "$f"; done
while read -r line; do
  p=$(echo "${line%%#*}" | xargs); [ -n "$p" ] || continue
  [ -f "$WORK/stage/gst-plugins/gst$p.dll" ] || { echo "  missing plugin: gst$p.dll" >&2; missing=1; }
done < "$PLUGINS_TXT"
[ "$missing" = 0 ] || die "the package is incomplete (see above); nothing written"

# 5. Zip with forward-slash paths, to a temp name, then move over the old one.
mkdir -p "$REPO/dist"
TMPZIP=$OUT.new.$$
rm -f "$TMPZIP"
(cd "$WORK/stage" && zip -q -r -X -9 "$TMPZIP" .)
mv -f "$TMPZIP" "$OUT"
echo "wrote $OUT ($(du -h "$OUT" | cut -f1))"

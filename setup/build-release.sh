#!/usr/bin/env bash
# Builds the release exe of the setup program for Windows from Linux and checks that it is one self-contained file.
#   setup/build-release.sh            -> dist/simple-screensharing-setup.exe
# Needs: rustup target x86_64-pc-windows-gnu, MinGW-w64 (x86_64-w64-mingw32-gcc, -windres, -objdump). Nothing else (no
# GStreamer, no PKG_CONFIG): the setup program does not depend on the client.
# The check fails the build when the exe imports a DLL that does not ship with every clean Windows 10/11 (libgcc, libwinpthread,
# libstdc++, a VC++ runtime, WebView2Loader, ...). Run-time loaded DLLs are listed too (they are Windows' own, see the page).
set -euo pipefail
cd "$(dirname "$0")/.."
T=x86_64-pc-windows-gnu
cargo build --locked --profile setup --target "$T" -p simple-screensharing-setup
EXE="${CARGO_TARGET_DIR:-target}/$T/setup/simple-screensharing-setup.exe"
OBJDUMP="${OBJDUMP:-x86_64-w64-mingw32-objdump}"

# DLLs that are part of every Windows 10/11 (System32), plus the API-set stubs of the universal C runtime.
ALLOWED='^(kernel32|user32|gdi32|advapi32|shell32|shlwapi|ole32|oleaut32|ntdll|imm32|dwmapi|uxtheme|bcryptprimitives|bcrypt|shcore|comctl32|comdlg32|dxgi|d3d12|d3dcompiler_47|dcomp|opengl32|winmm|ws2_32|userenv|crypt32|secur32|ncrypt|setupapi|version|msvcrt|api-ms-win-[a-z0-9-]+|ext-ms-win-[a-z0-9-]+)\.dll$'
bad=0
echo "imported DLLs:"
while read -r d; do
  l=$(echo "$d" | tr 'A-Z' 'a-z')
  if [[ "$l" =~ $ALLOWED ]]; then echo "  ok   $d"; else echo "  BAD  $d"; bad=1; fi
done < <("$OBJDUMP" -p "$EXE" | sed -n 's/^\s*DLL Name: //p' | sort -fu)
echo "loaded at run time (strings in the exe, all Windows' own): $(strings -a -e l "$EXE" | grep -ioE '^(d3d12|dxgi|d3dcompiler_47|dcomp|shcore)\.dll$' | sort -fu | tr '\n' ' ')$(strings -a "$EXE" | grep -ioE '^(d3d12|dxgi|d3dcompiler_47|dcomp|shcore)\.dll' | sort -fu | tr '\n' ' ')"
[[ $bad == 0 ]] || { echo "FAILED: the exe needs a DLL that is not part of Windows" >&2; exit 1; }
mkdir -p dist
cp "$EXE" dist/simple-screensharing-setup.exe
ls -l dist/simple-screensharing-setup.exe

# Windows setup program (`setup/`, row 255)

`simple-screensharing-setup.exe`: a small egui window that installs, updates, repairs and uninstalls the Windows
client. It is only a front end: **`win-install.ps1` stays the one installer implementation** (page
[`windows.md`](windows.md), "Installer"), the exe runs it and shows what it reports. A user who pastes the
PowerShell line instead gets the same result.

Code: workspace member `setup/` (binary `simple-screensharing-setup`), modules `app.rs` (screens and state machine),
`ui.rs` (drawing), `backend.rs` (the script process and its event stream, plus the fake backend), `i18n.rs` (English
and German), `widgets.rs` (includes of the client's `theme.rs`, `paint.rs`, `layout.rs`, `controls.rs` by `#[path]`).
Design: an approved mockup of 17 states, content size 520x576, fixed. Not a dependency of the client: no GStreamer.

## One self-contained file

The release exe is one file with no DLL next to it (hard requirement, 2026-12-16): fonts, icon, texts and a fallback
copy of the script (`include_str!("../../win-install.ps1")`) are linked in. `setup/build-release.sh` cross-builds it
(`x86_64-pc-windows-gnu`, profile `setup`: size-optimised, LTO, stripped) into `dist/` and **fails if the import table
has a DLL that is not part of every Windows 10/11** (allow-list in the script: kernel32, user32, ... and the
`api-ms-win-*` stubs of the universal C runtime). Nothing of MinGW (libgcc, libwinpthread, libstdc++) or a VC++
runtime is imported.

Imports (22): advapi32, api-ms-win-core-synch-l1-2-0, api-ms-win-crt-{environment,heap,locale,math,private,runtime,
stdio,string}-l1-1-0, bcryptprimitives, dwmapi, gdi32, imm32, kernel32, ntdll, ole32, oleaut32, shell32, shlwapi,
user32, uxtheme. Loaded at run time (by wgpu): d3d12, dxgi, d3dcompiler_47 (Direct3D 12 and its shader compiler,
Windows' own), shcore, dcomp, and vulkan-1 only if a GPU driver brings it. Under Wine in a fresh prefix, only the exe
in an empty folder and no MinGW directory on the path, the window opens and shows the first screen.

If a run-time DLL is missing (Windows N editions without media features do not matter here): wgpu cannot start a
device, `main` catches the error or panic, shows it in a message box (`MessageBoxW`, text `err.gpu`) and exits 1.
There is no silent exit: the exe has no console.

**Renderer, why:** wgpu with Direct3D 12 on Windows (plus Vulkan when present). Every Windows 10/11 has D3D12 and its
software rasteriser WARP, so the window also works on a VM or a PC without a good GPU driver. OpenGL was rejected:
Windows' own `opengl32` is version 1.1, so glow needs a driver. Under Wine, with its D3D12 (vkd3d) the shader
compiler fails (`FXC D3DCompile error ... resource array`), so the Wine proof runs with `WGPU_BACKEND=vulkan`; real
Windows has the real compiler. **Unproven on real Windows.**

## How it runs the script

- Fetches the current `win-install.ps1` from raw.githubusercontent.com (master, HTTPS) at start through System32
  `curl.exe` (no TLS library in the exe), 12 s limit. It uses the download only if it is a script with
  `# sss-script-api: N` where N >= the embedded copy's, else the embedded copy. Why: the exe may be old, the script is
  what must stay current; the marker lets a newer script that needs a newer exe fall back instead of breaking.
- Starts `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` (5.1, full path) with `-NoProfile
  -ExecutionPolicy Bypass -File <temp copy>` and the arguments as a list (paths with spaces or "ö" stay intact),
  `CREATE_NO_WINDOW` so no console flashes. Temp copy: `%TEMP%\sss-setup-<pid>\`, removed on exit.
- Reads stdout and stderr. Lines that start with `{"sss":1,` are events, anything else is a plain log line (cargo
  output) for the Details box. Unknown events and fields are ignored.
- **Cancel:** the child is put into a Windows job object (`KILL_ON_JOB_CLOSE`); cancelling terminates the job, so the
  whole tree (powershell, cargo, rustc) goes, never by name. The first instants between spawn and assignment are a
  known tiny race. During the final swap Cancel is disabled. Closing the window while working asks the same question.
  The next run copes with a half-finished state (see the script section below).
- Never kills the app: if it runs, the script reports `running`; the window says "The app is open", Retry.

## Script interface added for the setup program

All in `win-install.ps1`, plain `irm | iex` unchanged; `-CheckOnly`, `-WaitForPid`, `-Restart` unchanged
(`client/src/winupdate.rs` uses them). Pure ASCII, Windows PowerShell 5.1.

| Switch | Does |
| --- | --- |
| `-Repair` | rebuilds even when up to date, and brings the newest version |
| `-Shortcuts "desktop,start"` (also `desktop`, `start`, `none`) | which shortcuts to have, remembered in `install.json` (`desktop`, `start`) |
| `-ShortcutsOnly` | with `-Shortcuts`: only change the shortcuts, fast, no download |
| `-Status` (`-Check`) | one `status` event: installed, version, shortcuts, free space, leftover downloads; `-Check` adds whether a newer version exists |
| `-CleanDownloads` | removes kept downloads of a stopped first install |
| `-Progress json` | the event stream below |

`-Shortcuts` takes a list string instead of two switches: one value is easy to pass as one argv element and to extend.

Without `-Shortcuts`: a fresh install gets both; later runs keep the recorded choice, and a desktop shortcut the user
deleted stays deleted; an `install.json` of an older script (no fields) keeps today's behaviour.

Events, one JSON object per line, versioned (`"sss":1`), pure ASCII (`\uXXXX`): `hello` (proto, script_api), `step`
(id, state, mb), `download` (label, got, total), `log`, `admin`, `shortcuts`, `status`, `done` (ok, changed, removed,
branch, commit), `error` (code `running|disk|network|build|swap|other`, text, `old_ok`, and `free_gb`/`need_gb`/`drive`
for `disk`).

Other behaviour: a **finished build is kept** (`<tools>\stage` + `stage.ready`, branch and commit) when the app was
opened during the build, so Retry does not compile again; removed after a successful swap. A swap stopped between its
two renames is **restored** at the next start (`Restore-HalfSwap`). A failed update or repair leaves the old version
working (`old_ok`). Uninstall always deletes the build tools; rooms and settings stay.

A commit that only touches `setup/` is **not an update**: the script's `BuildPaths` are `client/`, `protocol/`,
`framegen/`, `third_party/`, `vendor/` (plus `Cargo.toml`, `Cargo.lock`, which do count). The script builds
`cargo build --locked -p simple-screensharing-client`, so it never compiles `setup`.

## Language

English, or German when the Windows display language is German (`GetUserDefaultUILanguage`), `SSS_SETUP_LANG=de|en`
overrides.

## Testing

- **Script:** `client/packaging/windows/test-install/run.sh` (PowerShell 7 on Linux, a fake GitHub on localhost, the
  fake build `SSS_TEST_FAKE_BUILD=1`). Cases 0-13 are the old script's, 14-29 cover the additions (including a path with
  "ö", pure-ASCII JSON, setup-only commits). `jsonl.py` checks the stream. Script test seams: `SSS_TEST_FAKE_BUILD`,
  `SSS_TEST_FAIL_SWAP`, `SSS_TEST_START_AT_SWAP`, `SSS_TEST_FREE_GB`, `SSS_TEST_SLOW=N`.
- **Window, in the headless rig only:** `HS_ONLY_SWAY=1 client/scripts/hs-rig.sh up` starts just sway and a virtual
  pointer (no build). Debug builds of the exe run on Linux with a fake backend: `SSS_SETUP_FAKE=1` (+
  `SSS_SETUP_FAKE_INSTALLED`, `_UPDATE`, `_FAIL=network|build|disk|running|admin`, `_SPEED`, `_TOOLS`, `_LEFTOVER`),
  `SSS_SETUP_SHOW=<state>[-d]` freezes one mockup state. `SSS_SETUP_POWERSHELL`, `SSS_SETUP_SCRIPT`,
  `SSS_SETUP_EXTRA_ARGS`, `SSS_SETUP_FETCH_URL` run the real script through `pwsh`. Scripts in `setup/scripts/`:
  `shots.sh` (a screenshot of every state, one language), `flow-fake-*.sh` and `flow-real-script.sh` (click-through
  with real pointer input: install, cancel, stop question, fail and retry, repair, shortcuts, uninstall).
- `cargo test -p simple-screensharing-setup -- --skip every_icon_name_used_in_src` (that included theme test scans
  `src/` of the setup crate for icon names and only fits the client).

## Unproven without a real Windows

PowerShell 5.1 itself (tests used 7), child output of the build reaching the redirected pipe (the Details box may lack
cargo lines), the rustup download polling, the job-object assignment race, `curl.exe` fetch, killing `msiexec`, D3D12/WARP
rendering on a PC without GPU, `GetUserDefaultUILanguage`, taskbar icon, the `MessageBoxW` path, SmartScreen on the
downloaded exe (unsigned).

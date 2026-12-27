# Windows client

> **Status (2026-10-14).** The egui client builds and its networking, crypto, capture-encode and
> decode paths run on Windows 11 (verified in a Windows test VM, over SSH only). What is **not**
> verified: the window on a real desktop session and `d3d11screencapturesrc` capture (the VM had
> no interactive session at the time), and every GPU path (the VM has no GPU, see "Verified").
> Windows has no audio capture or sharing; the viewer side plays audio through `autoaudiosink`
> only in principle (untested).

Everything is in the same crate as Linux: `client/`, binary `simple-screensharing-client`. Platform
differences are `#[cfg(windows)]` / `#[cfg(unix)]` gates; the Linux build is unchanged.

## Prerequisites

| What | Version tried | Notes |
| --- | --- | --- |
| Windows | 11 24H2 (10.0.26100), x86_64 | |
| Rust | stable-x86_64-pc-windows-msvc (1.96) | `rustup` default |
| MSVC C++ build tools | VS 2026 Community, MSVC 14.51, Windows SDK 10.0.26100 | the "Desktop development with C++" workload; `link.exe` is found through `vswhere` |
| GStreamer MSVC x86_64 **runtime** and **devel** | 1.26.9 | both, `msiexec /i <msi> /qn /norestart ADDLOCAL=ALL` (a full set of plugins; the devel one has the `.pc`/`.lib` files and its own `pkg-config.exe`) |

The installers put GStreamer in `C:\Program Files\gstreamer\1.0\msvc_x86_64\` and set the machine
variable `GSTREAMER_1_0_ROOT_MSVC_X86_64`. Disk: about 2.4 GB for GStreamer, about 4 GB for a release
target dir; keep the target dir on a local disk.

Why 1.26 and not the 1.28 that Linux hosts run: matches the Linux AppImage (`client/packaging/README.md`),
and `gstreamer-rs` 0.24 builds against both. winget has `gstreamerproject.gstreamer` (1.28.x), but it
fetches the same URL as below and installs only the runtime.

**Getting the MSIs when freedesktop.org is flaky.** On 2026-10-14 `gstreamer.freedesktop.org/data/pkg/windows/`
answered `503 Backend unavailable` for most requests, and a plain download advanced about 1 MB per
minute. Ranged requests in parallel (32 connections, 2 to 4 MB each, retry per part) finished
the 390 MB devel MSI in about 8 minutes: the backend serves what it already has in the cache, and
every part fetched pulls the next one in. `curl.exe -C -` in a retry loop also works, only slowly.

## Build

```powershell
# from the repository root, in PowerShell
powershell -ExecutionPolicy Bypass -File client\packaging\windows\build.ps1 -TargetDir C:\sss-target
# -> C:\sss-target\release\simple-screensharing-client.exe
```

`build.ps1` does what the gstreamer-rs README asks for: `PKG_CONFIG` = GStreamer's own `pkg-config.exe`,
`PKG_CONFIG_PATH` = `...\lib\pkgconfig`, `PATH` gets `...\bin`, then `cargo build --release -p
simple-screensharing-client` (`-Server` adds the relay). Cold: a few minutes on 4 vCPUs (wgpu, quinn);
a rebuild after a source change is under a minute.

Running the exe from a developer build needs GStreamer's `bin` on `PATH`
(`$env:PATH = 'C:\Program Files\gstreamer\1.0\msvc_x86_64\bin;' + $env:PATH`).

### Package (nothing to install on the target machine)

```powershell
powershell -ExecutionPolicy Bypass -File client\packaging\windows\package.ps1
# -> dist\simple-screensharing-windows\ (63 MB) and dist\simple-screensharing-windows.zip (25 MB)
```

The folder holds the exe, 36 GStreamer/GLib/codec DLLs, `gst-plugins\` (the 24 plugins of
`windows-plugins.txt`) and `gst-plugin-scanner.exe`. The exe finds `gst-plugins\` itself
(`main.rs` `use_bundled_gstreamer`), so no launcher script is needed, and it then ignores any GStreamer
on the machine. `package.ps1` computes the DLL closure with `dumpbin /dependents` and finishes by running
`gst-inspect-1.0` for every element in `windows-elements.txt` with the machine's GStreamer off the path:
the build fails if one is missing.

Why curated: GStreamer's `bin\` is 620 MB and its plugins 1 GB; the client needs about 20 plugins.
Same decision as the Linux AppImage.

**No console window (2026-10-15).** The release exe is a Windows GUI-subsystem binary
(`client/src/main.rs`: `#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]`;
check: `dumpbin /headers <exe> | findstr subsystem` says `Windows GUI`). Debug builds stay console
binaries for `cargo run`. Consequences, all handled in `main.rs`:

- stderr no longer exists, so `init_logging` appends the `tracing` log to
  `%LOCALAPPDATA%\simple-screensharing\client.log` (truncated when over 1 MB; stderr if the file cannot be opened).
  A panic hook and an `Err` returned from `main` are written to the same file, since their default output also
  goes to stderr. **A startup failure on a user's machine: read that file.** (Not a logging system: just where
  the existing output lands.) Independently of that file, Settings > Diagnostics > Logs copies/saves the in-memory
  ring (`logbuf.rs`, `ui/SETTINGS.md`), the easier thing to ask a friend for.
- `--help` / bad-argument output: `attach_parent_console` attaches to the launching terminal's console when the
  process has no stdout handle (a plain cmd/PowerShell prompt). With stdout redirected (`> file`, a pipe, ssh) the
  inherited handle is used; attaching in that case replaced the handles and lost the output (seen over SSH).
  Exit codes are unchanged (`--help` 0, bad argument 2). `--gallery` is unaffected.

Why: the project owner double-clicked the exe in the Windows test VM on 2026-10-15 and a black Windows Terminal tab opened next to
the window. A shipped GUI app must not show a console.

Where the output lands for the user: after `package.ps1`, the folder and the zip are also copied to the test VM user's
Desktop so it can be started by double-click; the zip is also copied back to the Linux repo's `dist\` (gitignored).
Exact locations: `.claude/local/windows-vm.md` in the main checkout, if present.

**A missing GStreamer element breaks every share (2026-10-15, task #73).** The first real share in the VM
failed with `failed to construct encode branch bin: ... no element "capssetter"`: the `debug` plugin was not in
`windows-plugins.txt` (the Linux list has it) and `capssetter` was not in `windows-elements.txt`, so
`package.ps1`'s self-check could not catch it. Both are listed now (24 plugins). The codec was never the
problem: `x264enc` (H.264, the only software encoder the client uses) was packaged and the `vah264enc` probe
falls back to it as designed. Lesson: every element `capture.rs`/`decode/` puts in a pipeline string must be in
`windows-elements.txt`; the headless `test_sender` run against the packaged folder (below) exercises the encode
branch and is the check that would have shown it. Why: the user hit it on 2026-10-15 double-clicking the packaged exe.

The window icon is set from `client/assets/icon.png` (see `ui/APP-SHELL.md`); the exe carries `client/assets/icon.ico`
(exported from the root `icon.svg`; `client/build.rs` `windows_icon`, through MinGW's `windres`, so only in `windows-gnu` builds), which Explorer,
the shortcuts and the taskbar show.

The user-facing way to get the app is `win-install.ps1`, which builds it on the user's PC (see "Installer" below); the zip from `package.ps1` is a developer/test artifact.

## What is Windows-specific in the code

| Where | What | Why |
| --- | --- | --- |
| `client/Cargo.toml` | `wgpu` gets the `dx12` feature on Windows only | The shared dependency enables only `vulkan`. A VM's basic display adapter has no Vulkan driver (`Unable to find extension: VK_KHR_surface` in the log), so without `dx12` there is no adapter at all; on real GPUs D3D12 is the better-supported backend anyway. The runtime picks between the two |
| `client/src/main.rs` | the "relaunch with Vsync" fallback used `std::os::unix::process::CommandExt::exec` | does not compile on Windows. There it runs the second instance as a child and exits with its status |
| `client/src/main.rs` | `use_bundled_gstreamer` | see Package |
| `client/src/decode/video.rs` | hardware decoder is `d3d11h264dec` / `d3d11h265dec` / `d3d11av1dec` (const fn `hw`) instead of the VA ones; software AV1 is `dav1ddec` | The same probation logic demotes an unusable hardware decoder to software. The official Windows build has no libaom `av1dec`, only dav1d. D3D11 rather than D3D12 (`d3d12h264dec`): shipped in every 1.2x build, works on every vendor |
| `client/src/rooms.rs`, `session.rs` | config dir = `$SSS_CONFIG_HOME` if set, else `dirs::config_dir()` | `dirs` ignores `XDG_CONFIG_HOME` on Windows (Roaming AppData comes from the shell API), so the unit tests could not be isolated from the real config: 42 tests failed their own safety assertion (good: nothing was overwritten). Also gives scratch runs a way to avoid a user's saved rooms on every platform |
| `client/src/capture.rs` | test source path in gst-launch syntax uses `/` | a backslash is an escape in `gst-launch` syntax, so `filesrc location=C:\dir\...` pointed nowhere (2 orientation tests) |
| `client/src/capture.rs`, `Cargo.toml` | cargo feature `test-source` exposes the `videotestsrc` capture seam | for the headless `test_sender` example, see below |

`capture.rs` has the Windows capture source `CaptureSource::Windows { fragment, token }` (`d3d11screencapturesrc`; the in-app picker below
chooses what it reads, no choice = `monitor-index=0` as before). Encoding is `x264enc` (software):
`vah264enc` is looked up, not found, and the software path is taken, logged at info. Windows hardware encode
(`mfh264enc`, `nvh264enc`, `qsvh264enc`) is the documented fast follow-up, not done.

## Headless tools (no display, no portal, no audio)

`client/examples/test_sender.rs` and `test_viewer.rs`, both on the real `net`, `capture` and `decode` modules:

```text
cargo run --release -p simple-screensharing-client --features test-source --example test_sender -- \
    '<join-link>' --name win-sender --size 1920x1080 --fps 30 --kbps 8000 --pattern smpte --seconds 60
cargo run --release -p simple-screensharing-client --example test_viewer -- \
    '<join-link>' --from win-sender --seconds 15 --dump frame.ppm
```

The viewer prints one line per second (decoder element, codec, decoded fps, received kbit/s). `--from` filters by the
sender's display name: a killed sender leaves a stale stream in the room until the relay times it out, and the
viewer would otherwise pick that one.

## The Windows test VM and syncing the sources (agents; SSH only, never the VM's window)

How to reach the VM (address, login, key, paths, network topology) is local setup: `.claude/local/windows-vm.md` in the
main checkout (not committed; if present). What is generally true:

- The login shell is **cmd.exe**; `tar`, `git` and `scp` are on the VM.
- **Sources**: the VM holds a plain copy of the workspace, **not a git checkout**. Refresh it with
  `tar -cf src.tar client protocol server Cargo.toml Cargo.lock` on Linux (from the repo/worktree root), `scp` it,
  then recreate the source directory from the tar. A single changed file can just be `scp`-ed over its twin.
- **Build and package**: from the source directory run `build.ps1 -TargetDir <target dir>` and `package.ps1` (output
  `dist\` under the source directory). Long commands are easiest as a `.cmd` file `scp`-ed over and run in one `ssh` call
  (quoting through two shells is fragile). Check `tasklist` first: do not overwrite an exe the user is running; build
  into another `-TargetDir` then.
- Do not start the GUI over SSH expecting a window (session 0, no display): it logs to `client.log` and exits 101 at
  swapchain creation (`0x887A0022`), which is also the quickest way to check that logging works.

## Running a relay on Windows

- A VM behind a NAT may not reach the host (a host firewall can drop what arrives from the VM bridge) while the host can
  reach the VM: then the relay runs **inside the VM** and the Linux side connects to it. The topology of the test VM is in
  `.claude/local/windows-vm.md` in the main checkout, if present. Inside the VM the Windows firewall needs an inbound UDP rule
  (`New-NetFirewallRule -Direction Inbound -Protocol UDP -LocalPort 4433 -Action Allow`).
- The relay's TUI needs a console: started through `Win32_Process.Create` (a hidden session 0 console) or a
  scheduled task in the interactive session.
- **The relay builds and works on Windows as it is** (`cargo build --release -p simple-screensharing-server`, or
  `build.ps1 -Server`). Two Windows fixes are in `server/` (tested on Linux, 16 server tests, and in the VM, where
  Linux and Windows clients both connected):
  1. `tokio::signal::unix` in `server/src/main.rs` does not compile on Windows. A `Sigterm` shim (unix: the real
     signal; elsewhere: never fires, Ctrl-C still works) fixes it.
  2. `Endpoint::server` on `[::]` leaves `IPV6_V6ONLY` at the Windows default (on), so **IPv4 clients never connect**
     (`QUIC handshake failed: timed out`; `localhost` works because it resolves to `::1`). `build_endpoint_with` in
     `server/src/relay.rs` now binds the socket with `socket2` and `set_only_v6(false)` first, which fixes it (quinn's own doc: "platform defaults for dual-stack
     sockets vary").

## Windows virtual NIC: UDP send offload loses QUIC datagrams

In the Windows test VM (VirtIO Ethernet adapter, UDP segmentation offload on), a Windows quinn endpoint
that **sends** media to a peer outside the VM loses most datagrams: the relay forwarded a 1080p30 stream to a
Linux viewer at about 1 frame per second instead of 30 (control streams are fine; loopback is fine). Mechanism:
quinn-udp uses `UDP_SEND_MSG_SIZE` (GSO) on Windows and batches same-size datagrams; in this VM the batches
do not survive the NIC. Measured, same relay, same stream, A/B:

| `netsh int udp set global uso=` | Windows relay -> Linux viewer, 300 kbit/s |
| --- | --- |
| `enabled` (default) | 1 to 2 frames received per second, no decode |
| `disabled` | 10/10 frames, 283 kbit/s; 1080p30 at 8 Mbit/s: 30 fps |

Workaround (admin, takes effect for new sockets): `netsh int udp set global uso=disabled`, or turn off
"UDP Segmentation Offload (IPv4)" in the adapter's advanced properties. This matters for the intended use
(a Windows VM sharing to a relay on the internet): the Windows **sender** is the affected side. Not fixed in
code: quinn does not expose a switch for GSO, a fix would mean a custom UDP socket in `net.rs`. To be
confirmed on real Windows hardware (physical NICs are likely unaffected).

## Verified

All numbers from the Windows test VM: Windows 11 24H2, 4 vCPU, 12 GB, VirtIO GPU (no GPU video
decode, no Vulkan), release builds, GStreamer 1.26.9. Linux sender/viewer are the headless examples above on the
host; the relay runs in the VM.

| Check | Result |
| --- | --- |
| `build.ps1` | builds; warnings only (items that are used on Linux only, e.g. `PORTAL_MIN_BUFFERS`) |
| `cargo test --release -p simple-screensharing-client --lib` | **300 passed, 0 failed, 24 ignored** (Linux: 308 passed, 27 ignored; the difference is `#[cfg(unix)]` tests) |
| Linux sender (host, 1080p60 `videotestsrc`, `vah264enc`) -> relay in VM -> **Windows viewer** | `decoder=avdec_h264 codec=H264 hw=false`, 34 to 35 decoded fps = every frame the sender produced (the test pattern generator, not the encoder, limits it to ~35 fps), 158 kbit/s (ball pattern). Log: `H.264 hardware decode unavailable, using software: GStreamer element 'd3d11h264dec' is unavailable` then `H.264 decoding via avdec_h264 (software)` |
| **Windows sender** (`x264enc`, 1080p30 smpte, 8 Mbit/s) -> relay in VM -> **Linux viewer** | `decoder=vah264dec hw=true`, 30.0 decoded fps, 8.0 Mbit/s received, correct SMPTE bars in the dumped frame (needs `uso=disabled`) |
| the packaged folder alone (PATH without GStreamer) | viewer decodes at 34 to 35 fps through `avdec_h264` |
| Windows loopback (sender and viewer both in the VM) | 30 fps at 6 Mbit/s, 720p |
| packaged folder, `test_sender` (1080p60 smpte, 8 Mbit/s, software `x264enc`) + `test_viewer`, relay all in the VM, 2026-10-15 (#73) | encode branch builds (`capture started in the System domain`), viewer `avdec_h264` 37 to 76 decoded fps (sender and viewer share 4 vCPUs, `speed-preset=veryslow`), 5 to 11 Mbit/s. Procedure: copy the package folder, drop `test_sender.exe`/`test_viewer.exe` (built with `--features test-source --example ...`) into it, run with `PATH` = that folder + System32 and `GST_PLUGIN_SYSTEM_PATH_1_0`/`GST_PLUGIN_PATH_1_0`/`GST_PLUGIN_SCANNER_1_0` pointing into it |
| the egui window | **not verified** (no interactive session, see below). In session 0 the client starts, initialises D3D12 and fails only at swapchain creation (`0x887A0022`, no display), as expected |
| `d3d11screencapturesrc` capture, d3d11 decoders, `mfh264enc` | **not verified**: need a desktop session / a GPU. `d3d11screencapturesrc`, `d3d11convert`, `mfh264enc` exist in the plugin set |

Plugin availability in the 1.26.9 runtime (`gst-inspect-1.0`): present `d3d11screencapturesrc`, `d3d11convert`,
`d3d11download`, `avdec_h264`, `avdec_h265`, `dav1ddec`, `x264enc`, `mfh264enc`, `mfh265enc`, `openh264enc`,
`wasapi2src`, `wasapisrc`, `opusenc`, `opusdec`; absent `av1dec`, `mfav1enc`, `dxgiscreencapsrc`; absent in the VM only
(no capable GPU) `d3d11h264dec`, `d3d11h265dec`, `d3d11av1dec`, `d3d12h264dec`, `nvh264enc`, `qsvh264enc`, `amfh264enc`.

## Compile check without a Windows machine (2026-11-04, task I11)

`PKG_CONFIG_ALLOW_CROSS=1 cargo check --target x86_64-pc-windows-gnu --release --workspace --all-targets` (the `x86_64-pc-windows-gnu` rustup target and
`x86_64-w64-mingw32-gcc` installed) compiles the client lib, bin and tests, the server and the protocol crate: `cargo check` does not link, so the host's GStreamer `.pc`
files are enough for the `-sys` build scripts once pkg-config is allowed to cross. It type-checks the `#[cfg(windows)]` / `#[cfg(not(target_os = "linux"))]` paths (audio and
webcam stubs, `CaptureSource::Windows`) but proves nothing about linking, the MSVC toolchain or runtime behaviour. It found one real error on 2026-11-04: a unit test named
`CaptureSource::Webcam`, a Linux-only variant (fixed). On 2026-12-14 (row 231) it found the Settings > Interface > "Window sharing" helpers
(`capture::portal_source_types*`, ashpd types, row 226) and two gamescope/OBS unit tests (`CaptureSource::Gamescope`) not
gated to Unix/Linux, and two irrefutable `if let Runner::Local` warnings from the row-229 decoder helper; all fixed (cfg
gates, `allow` off Linux). Rows 228/229 themselves compiled (the helpers are `#[cfg(target_os = "linux")]`). Remaining warnings on this target are only dead code of Linux-only items (`PORTAL_MIN_BUFFERS`, `STATIC_KEEPALIVE_FPS`, `keepalive_ms`, `gamescope_buffer_problem`, `ctl::REQ_EXPIRED`/`QUEUE_CAP`, and test helpers).

## Driver crashes and process isolation (row 231, open item)

On Linux the VA encoders and decoders run in helper processes (rows 228/229, `features/stream/encoder-isolation.md`,
`features/video/decoder-isolation.md`) because Mesa's amdgpu winsys `abort()`s the process after a VCN reset. On
Windows nothing runs in a helper, and that is left open on purpose:

- **What touches the GPU's video engines on Windows:** only the hardware decoders `d3d11h264dec` / `d3d11h265dec` /
  `d3d11av1dec` (D3D11 video decode -> the vendor's user-mode driver), in the app process. Encoding is software
  (`x264enc`; the VA probe finds no `vah264enc`), capture is `d3d11screencapturesrc` + `d3d11download` (DXGI Desktop
  Duplication, a copy engine/3D job, no video engine).
- **How likely a driver hang kills the app there:** lower than on Linux, unproven. A Windows GPU hang goes through
  WDDM's timeout detection and recovery (TDR): the scheduler resets the engine or the adapter, and the affected D3D
  devices report `DXGI_ERROR_DEVICE_REMOVED` / `DEVICE_RESET` from their next call. User-mode drivers return that
  error; they do not call `abort()` the way Mesa's non-robust contexts do. A `d3d11*dec` error reaches the bus as an
  ordinary decoder failure, and probation/demotion already moves the stream to software decode. What would still kill
  the app: a crash (access violation) inside the vendor's driver DLL, and an adapter-wide reset also loses the wgpu
  D3D12 device of the renderer and the capture's D3D11 device, which a decoder helper would not save.
- **What a port would take:** `--decode-helper` on Windows with `CreateProcess` + inherited anonymous pipes instead of
  the `SOCK_SEQPACKET` socketpair, a named or inherited `CreateFileMapping` section per slot instead of memfd +
  `SCM_RIGHTS` (or `DuplicateHandle` of a section into the parent), the same records and slot state word, and the exit
  status read from the process handle (an access violation is exit code `0xC0000005`, not a signal: `Failure::crashed`
  would need that mapping). Roughly the size of `decode/helper.rs` again, plus a Windows `posix_spawn`-free spawn path.
- **Why not done:** it cannot be tested here. The only Windows machine is the test VM, whose VirtIO display adapter has
  no hardware video decoder (`d3d11h264dec` etc. are not even registered there) and no interactive session over SSH,
  and the cross-compile check below does not link. Shipping untested process plumbing on a platform where the crash it
  guards against has not been seen was judged worse than the open item. Revisit with a real Windows machine with a GPU,
  or when Windows hardware encode (`mfh264enc`, `amfh264enc`, ...) is added.

## Screen and window picker (row 250, 2026-12-16)

Windows has no portal, so the app asks itself: the bar's Share button, the "Share your screen..." entry and every "change source" action
(all go through `App::stage_share`) open `Modal::SourcePick` (`ui/modals.rs` `source_pick`) in place of the portal's picker. Two cards: **Screens**
(`Screen N: W x H`, `(primary)` marked) and **Windows** (title, then the program name), one full-width button each, footer **Refresh** and
**Cancel**; no thumbnails. A choice pushes `UiAction::SourcePicked { room, auto, token }`, which stages the capture exactly as a granted portal does
(Share button: live at once; menu entry: stream-settings modal). Cancel, Escape and x close it with nothing staged: the share state stays Idle, no
toast, like a dismissed portal picker. The list is made when the modal opens and again on Refresh (synchronous: the Win32 calls take milliseconds).
Strings: `ui.modal.source_pick_*` (en, de).

- **Code split.** `client/src/winsource.rs` is platform-neutral and unit-tested on Linux: `Listing`/`Screen`/`Window`, `filter_windows`, the token
  (`Source::token` / `from_token`) and the pipeline fragment (`fragment`). Only `winsource::sys` (EnumDisplayMonitors, GetMonitorInfoW,
  EnumDisplaySettingsW, EnumWindows, GetWindowTextW, DwmGetWindowAttribute(DWMWA_CLOAKED), GetWindowLongW, IsIconic, IsWindow,
  QueryFullProcessImageNameW; windows-sys 0.61 with the features `Win32_Foundation`, `Win32_Graphics_Dwm`, `Win32_Graphics_Gdi`,
  `Win32_System_Threading`, `Win32_UI_WindowsAndMessaging`) is `#[cfg(windows)]`. Off Windows `winsource::list_for_picker()` is `None`, so Linux is
  unchanged; `SSS_UI_FAKE_WINDOW_SOURCES=1` makes it return a fixed sample so the modal can be driven in the headless rig (the rig's way of showing it).
- **Window filter.** Visible, titled, not cloaked (other virtual desktop, suspended UWP), not `WS_EX_TOOLWINDOW` (unless `WS_EX_APPWINDOW`), not
  minimized, not our own process, not the desktop shell (`Progman`), with a size. *Why minimized ones are left out:* Windows Graphics Capture
  delivers no frames from a minimized window; the card says so ("Restore one and press Refresh").
- **Capture.** Screen: `d3d11screencapturesrc monitor-handle=<HMONITOR> show-cursor=true do-timestamp=true` (default API, DXGI duplication with WGC as the
  element's own fallback, as before). Window: `window-handle=<HWND> capture-api=wgc show-cursor=true do-timestamp=true` (the element also forces WGC by itself when
  a window handle is set). Property names and types were checked against the GStreamer 1.26 documentation and `gstd3d11screencapturesrc.cpp`
  (`monitor-handle`, `window-handle`: `guint64`; `capture-api`: `dxgi|wgc`). `show-cursor=true` because the element's default is
  false and Linux shares embed the cursor too (`CursorMode::Embedded`).
- **Restart and recovery.** The choice is the capture's restore token (`win:monitor:\\.\DISPLAY2` or `win:window:<hwnd>`), the same channel
  the portal token and the gamescope token use, so an automatic restart (`start_capture_restoring`) reuses it and never opens the picker. A screen
  is found again by its device name (an `HMONITOR` can change after a display change), a window by its `HWND` (`IsWindow`). A source that is gone is
  an error (`the screen \\.\DISPLAY2 is gone` / `the shared window is gone`) that runs through the existing recovery schedule and ends in the normal
  share-error path; it never falls back to another screen or window (privacy). A capture with no token (tests, `start_sharing`) keeps
  `monitor-index=0`.
- **Odd sizes and resizes (found, row 250).** Windows can be odd-sized and change size while shared. WGC makes the element renegotiate its caps
  (`FLOW_SIZE_CHANGED` in `gstd3d11winrtcapture.cpp`); the existing source-resize path (`CaptureHandle::poll_resize`, `rescale_for_new_source`)
  then swaps the destination branches, the same as for a portal source. Odd sizes were not handled for Native resolution: `size_for_tier` passed
  the source's own size through, and software x264 (all Windows has) refuses odd dimensions. Native now rounds both sides down to even (at most one
  pixel is scaled away), which also covers odd Linux sources.
- **Unproven on real Windows:** that the enumeration lists what the desktop shows (verified to compile for the `x86_64-pc-windows-gnu` target
  only), WGC window capture and `monitor-handle` capture themselves, the resize renegotiation of a real window, and the modal's look in the
  Windows exe.

## Installer: `win-install.ps1` (row 251)

The script also has a GUI front end, the setup program (`windows-setup.md`), and for it the switches `-Repair`,
`-Shortcuts`, `-ShortcutsOnly`, `-Status`, `-CleanDownloads`, `-Progress json`, a kept finished build and half-swap
recovery (row 255); they are described there.

One script in the repo root, for install, update and removal. The user pastes one line in PowerShell and the
script builds the app from source on their own PC:

```powershell
irm https://raw.githubusercontent.com/Ritze03/simple-screensharing/master/win-install.ps1 | iex
# another branch (the line for testing a branch):
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/Ritze03/simple-screensharing/dev/win-install.ps1))) -Branch dev
# uninstall (also deletes the build tools; settings stay):
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/Ritze03/simple-screensharing/master/win-install.ps1))) -Remove
```

Why: **no release binaries are ever shipped**: the user chose building from source on the user's machine (like
`install.sh` on Linux), so there is no release step, no signing and no binary to trust. Why one `.ps1` and no
`.bat` wrapper: the `irm | iex` line is not blocked by the execution policy, which is all a `.bat` would solve.
Must run on the stock Windows PowerShell 5.1 (ASCII only, TLS 1.2 switched on, no `??`, no `-AsHashtable`), needs no admin
rights for the app, and with `iex` never calls `exit` (it would close the user's window) nor leaks preference or
environment changes into the session (everything is set process-scoped and restored in `finally`).

### What it does

1. **Branch and commit.** Branch = `-Branch`, else `$env:SSS_BRANCH`, else the one recorded in `install.json`, else
   `master`. `GET /repos/Ritze03/simple-screensharing/commits/<branch>` with `Accept: application/vnd.github.sha` gives
   the commit; exactly that commit is downloaded as `https://codeload.github.com/<repo>/zip/<sha>` (no git needed).
   **A 404 for the branch** (deleted) prints a note and falls back to `master`; if `master` fails too, the run fails
   changing nothing. The in-app check (row 252) gets this for free: it runs the script's `-CheckOnly`.
2. **Up to date?** `install.json` in the install folder holds `{"branch","commit","checked","built","format":1}`.
   `commit` = the commit that was built, `checked` = the newest commit known to need no rebuild. Rule: with the same
   branch, up to date means `checked == newest`, or `GET /compare/<checked>...<newest>` lists **no changed file** under
   `client/`, `protocol/`, `framegen/`, `third_party/`, `vendor/` and not `Cargo.toml` / `Cargo.lock`. A docs-only commit therefore
   only moves `checked` (rewritten in place), no rebuild. A compare that fails, or lists 300 or more files (the API
   cap), counts as changed. A different `-Branch` than recorded always rebuilds. `-CheckOnly` prints the verdict and
   exits 0 (up to date) or 10 (update available); the app uses that ("In-app update prompt" section).
3. **Refuses when the app runs** from the install folder (asks the user to close it, never kills it), before the
   build and again right before the swap.
4. **Toolchain**, in `%LOCALAPPDATA%\simple-screensharing-build\` (`ToolsDir`; **if that path has a non-ASCII character it is `%ProgramData%\simple-screensharing-build`, then `%SystemDrive%\simple-screensharing-build`**, see "Folders with spaces and non-ASCII names"; `-Remove` cleans every candidate), private, reused: the user's PATH and any
   Rust of theirs are untouched (`RUSTUP_HOME`, `CARGO_HOME` and `PATH` are set only for the child processes).
   `downloads\` cached installers, `mingw64\` (winlibs GCC 16.2.0, UCRT), `rustup\` + `cargo\` (Rust 1.96.1, windows-gnu,
   minimal profile), `gstreamer\bundle` (what ships) and `gstreamer\lib` (link stubs), `src\` (fixed path), `target\`
   (kept, so updates are incremental: dependencies are not rebuilt; the workspace crates are), `tools.ok`.
   The script sets every source file's date to now after unpacking. **Why:** cargo compares dates, and GitHub's zip dates files by commit time in a
   US time zone (about 9 hours behind Germany), so an update soon after the last build recompiled nothing and installed the old exe again
   (found 2026-12-16: "no taskbar icon"). The client's `rebuild-2026-12-16` feature forces one rebuild for installs whose script lacks this.
5. **Build**: `cargo build --locked --release -p simple-screensharing-client`, no `--target` (the gnu toolchain's host is the target).
   `CARGO_INCREMENTAL=1` (off by default in release): an update then reuses the unchanged parts of our own crates. Measured on the Linux cross build,
   6 threads: 32 s without, 30 s the first time with it, 4 s for a small change after that; about 500 MB more in `target\`. It covers workspace
   crates only (no dependency was recompiled when it was switched on), so the trade-off, slightly less optimised code, does not touch the media libraries.
6. **Package** into `<install>.new`: exe (stripped), the DLL closure, `gst-plugins\`, the scanner, `win-install.ps1`
   (the app's update button runs it from there; it is copied to a temp folder first, and the script also moves its own
   location out of the folder it swaps), `install.json`. Every DLL the exe imports must be in the package or a Windows
   DLL, else it fails changing nothing.
7. **Swap with rollback**: rename old to `.old`, `.new` into place, on any failure put `.old` back; delete `.old`.
   After a failed update with `-Restart` the old version is started again.
8. **Shortcuts** ("Simple Screensharing"; the first version of the script named them `simple-screensharing`, those are renamed, also by a run that finds
   the app up to date): Start Menu always; Desktop (`GetFolderPath("DesktopDirectory")`, may be OneDrive-redirected) only on
   the first install, so a deleted one stays deleted. `-Remove` deletes both, the install folder, leftovers and the
   toolchain folder; `%APPDATA%\simple-screensharing` (config) and `%LOCALAPPDATA%\simple-screensharing` (log) are never touched.
9. **VC++ runtime**: if `vcruntime140.dll`, `vcruntime140_1.dll` or `msvcp140.dll` is missing in System32 (the GStreamer
   DLLs need it, the package does not contain it), installs `Microsoft.VCRedist.2015+.x64` with winget (this one step may
   show an admin prompt, the script says so) and otherwise prints `https://aka.ms/vs/17/release/vc_redist.x64.exe`.

### Folders with spaces and non-ASCII names

Both are common in user names and both **fail** with the MinGW toolchain (Wine builds of the real client from `...\John Doe\...`
and from a folder with an accented letter): `ld.exe: cannot find Z:/.../John:` (the path is split at the space, somewhere between
rustc, the gcc driver and ld), and with the accented letter the path arrives in the wrong code page (GNU binutils use the ANSI
code page). Whether real Windows has the same problems is unproven, so the script does not rely on it: the tools folder
(compiler, Rust, GStreamer, source, target, and the stage folder handed to `strip`/`objdump`) must match `^[\x21-\x7E]+$`; if
`%LOCALAPPDATA%\simple-screensharing-build` does not, it is `%ProgramData%\simple-screensharing-build`, then
`%SystemDrive%\simple-screensharing-build`. `-Remove` deletes every candidate. The install folder and the zip in `%TEMP%` can have
spaces and non-ASCII letters (only the app and `Expand-Archive` touch them; the fake-build test ran from such a folder).
Other spaces are handled anyway: arguments to `7zr`/`msiexec` are quoted, and the link flags go in `CARGO_ENCODED_RUSTFLAGS`
(`-L` and `native=<dir>` separated by U+001F, because cargo splits `RUSTFLAGS` on spaces; it also overrides the user's own
`RUSTFLAGS`, which are cleared for the build).

### Parameters for the app (row 252)

`-WaitForPid N [-WaitTimeoutSec 60]` waits for process N to exit, then fails cleanly (nothing changed) on timeout.
`-Restart` starts the app afterwards (the previous version after a failed update). `-NoPause`: in `-WaitForPid` mode an
error ends with "Press Enter to close this window", so the message cannot vanish with a closing window; `-NoPause`
turns that off. Exit codes when run as a file: 0 ok, 1 failure, 10 update available (`-CheckOnly`). Test seams (not for users):
`-ApiBase`, `-CodeloadBase`, `-InstallDir`, `-ToolsDir`, `-StartMenuDir`, `-DesktopDir`, env `SSS_TEST_FAKE_BUILD=1`
(skips toolchain and compiler, installs a stand-in exe) and `SSS_TEST_FAIL_SWAP=1` (fails the swap after the first rename).

### Why this toolchain (evaluated 2026-12-16)

The hard requirement: the `d3d11` plugin must support `capture-api=wgc` with `window-handle` (the window picker, row 250).

| | A: rustup gnu + portable MinGW-w64 + official MSVC GStreamer runtime (chosen) | B: MSYS2 packages |
| --- | --- | --- |
| WGC | official `gstd3d11.dll` contains "Windows Graphics Capture" and `capture-api` (checked) | MSYS2 1.28.8 `libgstd3d11.dll` has `capture-api` and `window-handle` but no "Windows Graphics Capture" string: **no WGC**, so B is out |
| Download | rustup-init 14 MB + Rust 1.96.1 about 145 MB, winlibs 7z 107 MB (+ 7zr 0.6 MB), GStreamer MSI 88 MB: about 350 MB | n/a |
| Disk | rustup 818 MB, cargo home about 480 MB, MinGW 953 MB, GStreamer reduced about 100 MB (+ MSI 88 MB cached), target 1.3 GB: about 4.5 GB; peak +412 MB while the MSI is unpacked | n/a |
| Admin | none (`msiexec /a` is an administrative image, not an install) | needs pacman bootstrap |

Pinned (all SHA-256-checked): rustup-init 1.28.2, Rust 1.96.1 (rustc 1.99 crashes on this target with an ICE in
rustybuzz's layout; 1.96.1 is what was proven), winlibs GCC 16.2.0 `mingw-w64ucrt` r3 without LLVM (same GCC and UCRT flavour as the
Linux cross build that was proven; the exe imports `api-ms-win-crt-*`, like the GStreamer DLLs), 7zr 26.06 (unpacks the `.7z`; PowerShell 5.1 cannot), GStreamer 1.26.9 MSVC runtime MSI.
Only rustup, winlibs, 7-Zip and gstreamer.freedesktop.org are used. Downloads resume (HTTP range) and retry 8 times,
because the GStreamer host is flaky (see Package above); a 4xx other than 408/429 is not retried.

**No devel package, no pkg-config.** The runtime MSI is unpacked (`msiexec /a ... ADDLOCAL=ALL TARGETDIR=...`; without
`ADDLOCAL=ALL` the x264 and libav plugins are missing) and cut down: the closure of `windows-plugins.txt`, the scanner and the
linked libraries is computed with MinGW's `objdump -p` (no `dumpbin`; the same DLLs as `package.ps1`'s closure, plus the unused `gstallocators`), the rest is deleted. For linking, GNU `ld`
links straight against a DLL, so the nine libraries get copies named `libNAME.dll` (from `NAME-0.dll`) in `gstreamer\lib`, and the
gstreamer-rs build scripts are told what to link with `SYSTEM_DEPS_<LIB>_NO_PKG_CONFIG=1`, `_LIB=<name>`,
`_SEARCH_NATIVE=<dir>` (the `system-deps` crate's overrides) instead of `pkg-config`. Note the link names are
`gstbase-1.0`, `gstapp-1.0`, `gstvideo-1.0`, `gstallocators-1.0`, not `gstreamer-base-1.0`.
The GStreamer stage is redone when `windows-plugins.txt` or the MSI pin changes (stamp file).

### Packaging from Linux (developer tool)

`client/packaging/windows/package-from-linux.sh [SOURCE_ZIP]` cross-builds the client with `x86_64-pc-windows-gnu`
and writes a test package `dist/simple-screensharing-windows.zip` without a Windows machine. It takes the GStreamer DLLs from an
existing package zip (default that same path), links against them, strips with `x86_64-w64-mingw32-strip`, adds `win-install.ps1`,
checks that every imported DLL is bundled or a known Windows one and every plugin of `windows-plugins.txt` is present, and zips with
forward-slash paths to a temp name, then `mv`, so the result is itself a valid source for the next run. Scratch is `target/win-package`.
Traps: the old zip has backslash paths (`unzip` exits 1, a warning) and an empty `share\` tree without permissions (chmod, delete);
the toolchain is pinned to `1.96.1` (`RUST_TOOLCHAIN` overrides) because of the rustc 1.99 ICE. Not mentioned to users.

### What was tested, and what was not (2026-12-16)

On Linux: `package-from-linux.sh` ran for real (40 MB zip, exe `--help` prints under Wine); the same build with no `pkg-config`
and the `SYSTEM_DEPS_*` overrides linked fine; under Wine, the **real downloaded** rustup-init (hash checked), Rust 1.96.1 and winlibs
built the real client in about 5 minutes (4 jobs) and that exe's `--help` runs; `msiexec /a ... ADDLOCAL=ALL` under Wine produced the layout
the script searches (`...\bin\gstreamer-1.0-0.dll`, x264 and libav present); the closure code reproduces `package.ps1`'s DLL list (plus `gstallocators`); the whole
script logic (branch resolution, compare rule, up to date, docs-only commit, update, deleted branch fallback, failed swap with
relaunch, app running, wait-for-pid timeout and restart, `-CheckOnly`, remove) ran under PowerShell 7 on Linux against a fake GitHub with the fake build.
**Not proven without real Windows PowerShell 5.1:** 5.1 syntax/behaviour (PowerShell 7 was used), `msiexec /a` without admin on real
Windows, `Start-Process -NoNewWindow -Wait` exit codes, shortcut creation (`WScript.Shell`), `Get-Process .Path`, the real Start-Menu and
OneDrive Desktop folders, winget, the toolchain stages of the script itself (they only ran as manual Wine equivalents), SmartScreen on the
built exe (locally built, no download mark: expected no warning), and a first build on a real PC.

## In-app update prompt (row 252)

An app installed by `win-install.ps1` looks for a newer build once per start and offers **Update** / **Later**
(`client/src/winupdate.rs`, UI in `ui/modals.rs` `update_available`, `ui/mod.rs` `App::poll_update`). **Windows only**:
the Linux build is distributed through ritz-get, the AppImage and Flatpak, so it has no update network code, no prompt
and no Settings row. What compiles everywhere is pure logic (exit-code meaning, argument lists, `may_show`) so Linux
unit tests cover it; the process spawning is `#[cfg(windows)]`.

- **Only when installed by the script**: `install.json` and `win-install.ps1` both lie next to the running exe
  (`installed_script`). A zip or developer build has neither and never checks.
- **The check is the installed script's `-CheckOnly`**, run in the background at start (never delays the window):
  exit 0 = up to date, 10 = update available, anything else (offline, rate limit 60/h per IP, deleted branch with
  master failing too) = nothing shown, one log line. *Why:* the up-to-date rule (branch, recorded commit, compare
  against build-relevant paths, 404 fallback to master) then exists once, in the script. `-CheckOnly` is safe while
  the app runs: it never reads input, never takes the "app is running" refusal (that comes after it), and only rewrites
  `install.json` (`checked`) when a docs-only commit moved the branch, a file the app never reads. The app passes
  `-InstallDir <exe folder>` so the script judges the folder the app really runs from.
- **Process**: `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` by full path, `-NoProfile -NonInteractive
  -ExecutionPolicy Bypass -File <script> -CheckOnly -InstallDir <dir>`, `CREATE_NO_WINDOW`, no stdio, killed after 120 s.
  Every path is its own argument (`Command::args`, never a built string): user names with spaces or non-ASCII
  letters are quoted by Rust.
- **Prompt text** says the app closes, rebuilds on this PC (usually a few minutes) and opens again. There is **no
  version number** (builds follow commits). Shown once per run: Later (or x, Escape) means not again until the next
  start. *Never interrupts*: held back while any room is in the call (also a suspended one), while anything is
  shared or staged or a picker is being prepared, while any modal is open or a text field has focus; polled every 2 s
  and shown at the first quiet moment (so after hang-up).
- **Update**: copies the installed `win-install.ps1` to a fresh temp folder (so the install folder can be swapped) and
  starts it with `-WaitForPid <own pid> -Restart -InstallDir <dir>` in a **visible** console (`CREATE_NEW_CONSOLE |
  CREATE_NEW_PROCESS_GROUP`, stdio inherited so the new console shows progress and errors; the script itself pauses on
  an error), detached, then closes the app through the normal quit path (`ViewportCommand::Close`, so `on_exit` leaves
  the rooms). If starting fails the app keeps running and shows the error toast "Could not start the update."
  The installed copy is used, not a fresh download; the build packages the *new* source's `win-install.ps1` into
  the new install, so the script updates itself for the next time (first update after this feature runs the old
  script, every later one the previous build's).
- **Setting**: Settings > Interface > Updates > "Check for updates at start" (`AppSettings::check_for_updates`,
  default on, `UiAction::SetCheckForUpdates`), shown only on Windows. Applies from the next start.
- **"Check for updates" button** (row 254, same card): runs `winupdate::start_check(manual = true)`, the same background
  check, any number of times, also with the start-up check switched off and after Later. While a check runs (a
  start-up one counts) it is disabled and says "Checking..."; there is never a second one. The answer is one line in
  the card: "You're up to date", "Could not check for updates. Are you online?" (a manual check must not fail
  silently, unlike the start-up one) or "Update available" plus an **Update** button. `Phase` carries it:
  `Checking { manual }`, `Done(Verdict)` (the last answer, also what is left after the prompt), `Waiting` (start-up
  found one, prompt pending; the card shows it too). A manual answer never raises the start-up prompt, and
  clicking the card's Update (`UpdateFromSettings`) marks a pending prompt as handled. With a call or a share running
  that Update opens the same `UpdateAvailable` modal (replacing Settings: no stacking) with the extra line "This ends
  your call and your shares."; otherwise it starts the update at once. Not installed by the script (zip or developer
  build, `winupdate::installed()`): no button, one line "Updates work only for installs made with the Windows
  installer."
- **Debug override**: `SSS_UI_FAKE_UPDATE` (like `SSS_UI_FAKE_WINDOW_SOURCES`): `1` = an update is found 8 s after start
  (late, so a rig can get into a call first), `none` = up to date, `fail` = the check fails, `notinstalled` = not an
  install by the script; a manual check answers after 2 s. It also shows the card on Linux, and Update only logs
  (`update requested (SSS_UI_FAKE_UPDATE): nothing started`) and keeps the app open. Not for users.
- **Tested** (2026-12-16): unit tests (`winupdate::`, settings round trip), the Windows cross-build, `win-install.ps1
  -CheckOnly` under PowerShell 7 against a fake GitHub (docs-only compare: exit 0, `checked` moved; client file
  changed: exit 10; server unreachable: exit 1 without any prompt), and the prompt in the real Linux app in the rig
  (idle shown, held back in a call, shown after hang-up, Later = not again, setting off = no prompt, client without the
  switch = nothing). **Not proven on real Windows**: spawning PowerShell with `CREATE_NO_WINDOW` (no flash), the visible
  console and its detachment from the closing app, argument passing with a non-ASCII user name, Windows PowerShell
  5.1 running `-CheckOnly` from the install folder, a real update ending in the app restarting.

## Known limits

- No Windows audio capture/sharing: the audio capture code is PipeWire-based and nothing starts an audio share off Linux. Only `die_with_parent` in `audio.rs` is cfg-gated (`#[cfg(target_os = "linux")]` / `not`, `audio.rs:765,787`); the rest of the file compiles on Windows.
- **Linux only since 2026-11-04 (stage tasks I7, I8):** **Desktop audio**, the source groups and the exclusion list (all of the audio button: it can only turn on a PipeWire source), audio-only shares, and the **webcam** (`v4l2src`: `capture::webcam::list_cameras` returns nothing off Linux, the bar's Webcam button is disabled with that reason). A Windows client still *receives* all of it: an audio-only sender's Listen tile, a webcam as one more stream, a webcam in picture, emoji avatars and the notification sounds (`sounds.rs` plays through `autoaudiosink`, so they work, unverified on Windows). Compile status of these paths on the Windows target: the last I11 check, below.
- Software H.264 encode only; a full-HD 60 fps Windows share with `x264enc` costs real CPU.
- A `SSS_CONFIG_HOME`-less run uses `%APPDATA%\simple-screensharing\` (`rooms.toml`, `settings.toml`).
- The window needs a real desktop session: over SSH only (session 0) the GUI cannot present. To drive it remotely use a
  one-shot scheduled task with `/IT` for the logged-in user (`schtasks /Create ... /RU <user> /IT`) and take screenshots
  inside the guest (`System.Drawing.CopyFromScreen`).
- Unverified on real hardware: D3D11 hardware decode, D3D12 vs Vulkan choice, the USO finding on a physical NIC.

## Files

| File | Role |
| --- | --- |
| `client/src/winupdate.rs` | the in-app update check and launch (row 252) |
| `setup/` | the setup program (row 255), `windows-setup.md` |
| `client/packaging/windows/test-install/` | the fake-GitHub test suite of `win-install.ps1` (`run.sh`) |
| `client/packaging/windows/build.ps1` | environment + `cargo build --release` |
| `client/packaging/windows/package.ps1` | folder + zip with exe, DLL closure, curated plugins; self-check |
| `client/packaging/windows/windows-plugins.txt`, `windows-elements.txt` | the curated plugin list and the elements the packaged set must resolve |
| `client/examples/test_sender.rs`, `test_viewer.rs` | headless sender (feature `test-source`) and viewer |

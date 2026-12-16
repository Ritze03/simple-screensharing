# simple-screensharing

**Website (watch/share in the browser): https://ritze03.github.io/simple-screensharing/**

Screensharing for a group of friends (Linux and Windows, plus a website that works in the browser): share a screen, your desktop's or one app's audio (alone or with the screen) and a webcam into a room
and everyone with the room's link watches, in low latency and end to end encrypted. The
relay forwards ciphertext and never holds the room key.

This is a monorepo.

| Part | What |
| --- | --- |
| [`client/`](client/README.md) | native desktop app (Rust, egui): capture, hardware encode/decode, GPU rendering |
| [`server/`](server/) | relay: QUIC for native clients, WebTransport for browsers, ratatui admin TUI, self-signed rotating ECDSA cert whose hash rides in the join link |
| [`protocol/`](protocol/) | shared wire-types crate used by client and relay |
| [`setup/`](setup/) | Windows setup program (`simple-screensharing-setup.exe`, egui): a window around `win-install.ps1`; one self-contained exe, built with `setup/build-release.sh` |
| [`docs/`](docs/) | browser client (watch and share), static site for GitHub Pages; `docs/js/core` protocol and media core, `docs/js/ui` UI, `docs/dev` local test harness |
| [`superdoc/`](superdoc/architecture/overview.md) | design docs, protocol spec, feature notes |

## Dependencies

Only for building and running from source on Linux; the AppImage and Flatpak bundle GStreamer, and the Windows
installer fetches everything it needs by itself. The client also needs a
C++ compiler (cargo builds the frame generation library; Arch's `base-devel`, Fedora's `gcc-c++` and Debian/Ubuntu's
`build-essential` bring one). No meson, glslang or Vulkan SDK is needed.

<details>
<summary><b>Arch Linux</b></summary>

```bash
sudo pacman -S --needed rust base-devel pkgconf \
  gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-plugins-ugly gst-libav \
  gst-plugin-pipewire gst-plugin-va libva \
  pipewire pipewire-pulse wireplumber xdg-desktop-portal \
  vulkan-icd-loader libxkbcommon wayland libx11
```

- **Relay only** (`server/`): just `rust` and `base-devel`.
- **Portal backend** matching your compositor (screen capture needs one): `xdg-desktop-portal-wlr` (sway,
  river, ...), `-hyprland`, `-gnome` or `-kde`.
- **GPU drivers**: a Vulkan driver (`vulkan-radeon`, `vulkan-intel` or `nvidia-utils`) for rendering, and a
  VA-API driver for hardware encode/decode: `mesa` (AMD, already includes it) or `intel-media-driver` (Intel).
  Without VA-API the client falls back to software x264/libav, which is too slow for high fps.
- `pw-cli`/`pw-link`/`pw-dump` (per-app audio) come with `pipewire-pulse` / `pipewire`.

</details>

<details>
<summary><b>Fedora / Nobara</b></summary>

```bash
sudo dnf install cargo gcc gcc-c++ pkgconf-pkg-config \
  gstreamer1-devel gstreamer1-plugins-base-devel \
  gstreamer1-plugins-good gstreamer1-plugins-bad-free gstreamer1-plugin-libav \
  pipewire-gstreamer libva \
  pipewire pipewire-utils pipewire-pulseaudio wireplumber xdg-desktop-portal \
  vulkan-loader libxkbcommon libwayland-client libX11
```

- On a stock Nobara 44 (GNOME) install only `gstreamer1-devel` and `gstreamer1-plugins-base-devel` are
  missing; everything else is preinstalled. Rust from [rustup](https://rustup.rs) works in place of `cargo`.
- **Relay only** (`server/`): just `cargo` and `gcc`.
- **Portal backend** matching your compositor (screen capture needs one): `xdg-desktop-portal-gnome`,
  `-kde` or `-wlr` (sway, river, ...).
- **GStreamer plugins**: the VA-API plugin (`vah264enc`, ...) is part of `gstreamer1-plugins-bad-free`. The
  software x264 fallback (`x264enc`) is in `gstreamer1-plugins-ugly`, which is in Nobara's repos and in
  RPM Fusion on Fedora.
- **GPU drivers**: a Vulkan driver for rendering and a VA-API driver for hardware encode/decode. Nobara ships
  Mesa with H.264/H.265 VA-API enabled (`mesa-vulkan-drivers-freeworld`, `mesa-libgallium-freeworld`); Intel
  needs `intel-media-driver`.
- **Stock Fedora (AMD)**: Fedora's Mesa leaves out H.264/H.265 encoding. Without H.264 the app falls back to
  slow software encoding and offers no codec choice (no H.265, no AV1, even if the GPU can encode AV1).
  Install RPM Fusion's driver alongside it (`dnf swap mesa-va-drivers ...` fails when Steam is installed),
  then clear GStreamer's plugin cache so it sees the new encoders:

  ```bash
  sudo dnf install mesa-va-drivers-freeworld
  rm -rf ~/.cache/gstreamer-1.0
  gst-inspect-1.0 vah264enc >/dev/null && echo ok   # prints ok when hardware H.264 works
  ```
- `pw-cli`/`pw-link`/`pw-dump` (per-app audio) come with `pipewire-utils`.

</details>

## Run it

```bash
cargo run -p simple-screensharing-server     # relay, needs a tty for its TUI; UDP port 4433, cert in ./state/
cargo run -p simple-screensharing-client     # desktop app
```

Create a room in the app and copy the join link (`server|room-id|key|certhash`); paste it into
a second client or the browser client. Details: [`client/README.md`](client/README.md).

## Hotkeys

Control a running app from a keyboard shortcut of your desktop: `simple-screensharing --ctl <command>`
acts on every running instance at once, with no confirmation, even when the window is hidden,
minimized or on another workspace. The app shows a short notice ending in "(CTL)" when it did something.

| Command | What it does |
| --- | --- |
| `webcam start` | Webcam on in every room you are in the call in. |
| `webcam stop` | Webcam off everywhere. |
| `webcam toggle` | Off if on (remembering the rooms); if off, on again in those rooms, or in every room in the call when none of them is. |
| `screenshare stop` | Stop every screen or window share, and the audio started with it. |
| `audio stop` | Stop every audio share. |
| `hangup` | Leave the call in every room (rooms stay connected). |
| `kill` | Quit every instance (a stuck one is killed after a few seconds). |

`simple-screensharing --ctl help` prints the same list. Bind one key per command:

- **GNOME**: Settings > Keyboard > View and Customize Shortcuts > Custom Shortcuts, command `simple-screensharing --ctl webcam toggle`.
- **KDE**: System Settings > Keyboard > Shortcuts > Add New > Command or Script, command `simple-screensharing --ctl webcam toggle`.
- **sway**: `bindsym $mod+Shift+w exec simple-screensharing --ctl webcam toggle`
- **Hyprland**: `bind = SUPER SHIFT, W, exec, simple-screensharing --ctl webcam toggle`

From the AppImage use the file instead: `./simple-screensharing-client-x86_64.AppImage --ctl webcam toggle`.
Linux only (normal install and AppImage; not the Flatpak, not Windows).

## Downloads and platforms

- **Linux (recommended):** run `ritz-get install simple-screensharing` (or, without ritz-get, clone this repo and
  run `./install.sh --install`; `./install.sh --remove` uninstalls it again), then start `simple-screensharing`.
  It builds the native client from source and needs PipeWire (incl. `pw-cli`) and the GStreamer
  pipewire/good/bad/libav plugins at runtime. You also need a relay (self-host one from this repo, or use a
  friend's); the app takes a join link.
- **Linux AppImage:** `./build-appimage.sh` builds `dist/simple-screensharing-client-x86_64.AppImage`
  (and a relay tarball) in a Debian 13 container; it bundles GStreamer and uses the host's GPU
  stack, PipeWire and portal. Supported: Fedora 42+, Ubuntu 25.10 / 26.04, Debian 13, Arch
  (Ubuntu 24.04 is not). See [`client/packaging/README.md`](client/packaging/README.md).
- **Linux Flatpak:** `./build-flatpak.sh` builds `dist/simple-screensharing-client.flatpak` (client only);
  install with `flatpak install --user ./simple-screensharing-client.flatpak`, run with
  `flatpak run io.github.ritze03.SimpleScreensharing`. Uses the Freedesktop 25.08 runtime's GStreamer;
  screen capture goes through the portal. See [`client/packaging/README.md`](client/packaging/README.md).
- **Windows (new, not yet tested much on real PCs):** open PowerShell (Start menu, type "PowerShell") and paste this one line. It installs the app, builds it
  on your PC (the first time this downloads about 350 MB, needs about 5 GB of disk and takes several minutes) and puts
  a shortcut on the Start Menu and the Desktop:

  ```powershell
  irm https://raw.githubusercontent.com/Ritze03/simple-screensharing/master/win-install.ps1 | iex
  ```

  After that, start it from the shortcut: the app tells you when there is a new version and updates itself if you agree.
  Running the same line again also updates it; it only rebuilds when the app itself changed. Remove the app and its build tools
  (your settings stay) with:

  ```powershell
  & ([scriptblock]::Create((irm https://raw.githubusercontent.com/Ritze03/simple-screensharing/master/win-install.ps1))) -Remove
  ```

  Close the app before installing, updating or removing. One step, installing Microsoft's Visual C++ runtime, may show a
  Windows permission prompt, and only when that runtime is missing. Because you build the app yourself, Windows SmartScreen
  does not warn about it. On Windows, audio sharing, webcam sharing and frame generation are not available (Linux only),
  and shares are encoded on the processor, not the graphics card, so high resolutions and frame rates cost a lot of CPU.
  Details for developers: [`superdoc/features/windows.md`](superdoc/features/windows.md).
- **Browser:** nothing to install, open https://ritze03.github.io/simple-screensharing/ (served from `docs/` on `master`).
  To run it locally: `node docs/dev/headless.mjs serve --port 8123`, see [`docs/dev/README.md`](docs/dev/README.md).

## Performance

240 fps end to end is reached (measured at 1080p on an AMD GPU): H.265 with VA-API encode and decode; AV1 and the H.264 Gaming
presets get about 240 with the Performance setting.

**Frame generation (Linux):** a streamer can offer motion data (about 2 Mbit/s on top of the stream at 60 fps, up to
about double at 120, and only while someone uses it), and a Linux viewer can turn on frame generation for that stream:
the viewer's app adds pictures in between, so a 60 fps stream looks smooth on a faster display, for a little extra
delay. It works for streams of up to 120 fps, for one stream at a time. Needs the Vsync presentation mode (the Linux
default), a GPU encode on the sharer and a display at least 10 % faster than the stream (about 132 Hz for 120 fps). Details: [`superdoc/features/video/frame-generation.md`](superdoc/features/video/frame-generation.md).

## Contributing / agents

Start at [`CLAUDE.md`](CLAUDE.md) and [`superdoc/architecture/overview.md`](superdoc/architecture/overview.md).

## License

MIT, see [`LICENSE`](LICENSE). The AppImage and the installed Windows app include the GPL-licensed x264 GStreamer plugin and LGPL GStreamer/FFmpeg libraries; those keep their own licenses.

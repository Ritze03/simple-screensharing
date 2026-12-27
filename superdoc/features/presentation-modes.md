# Presentation Modes

What the "Presentation mode" setting does, where it lives, and why it works the way it
does. Lives in `client/` (`rooms.rs`, `main.rs`, `ui/modals.rs`).

## What it does

The client draws through `eframe`'s `wgpu` renderer. The presentation mode is the real
`wgpu::PresentMode` the window surface is configured with. Three modes are offered
(`rooms::PresentationMode`):

| Mode | `wgpu::PresentMode` | Behavior |
| --- | --- | --- |
| Mailbox (default on Windows) | `Mailbox` | No cap, no tearing: presents swap into a single-slot buffer instead of waiting for vblank. Not the default on Linux since 2026-12-15 (below). |
| **Vsync (default on Linux)** | `AutoVsync` | Capped to the display refresh, no tearing. Was the default until 2026-10-14, and is again on Linux. Frame generation needs it. |
| Immediate | `Immediate` | No cap, submits as soon as a frame is ready. May tear. |

`Fifo`/`FifoRelaxed`/`AutoNoVsync` are not offered separately; they would be redundant with
these three.

## Vsync again on Linux: a one-time switch (2026-12-15, row 242)

Frame generation (Linux only, both ends; code in `client/src/decode/fg/`, `client/src/motion/`, `client/src/session/frame_generation.rs`) needs the viewer's paint loop locked to the display refresh: it
shows generated frames in the vblank slots between two real ones and its pacer measures the refresh from paint cadence
(`decode/fg`). With Mailbox or Immediate there is no such rhythm, so `FrameSource::set_frame_generation` refuses with
`FgReason::NeedsVsync`. So on **Linux** the default is Vsync again (`PresentationMode::default`), and an existing install
is moved once.

**The one-time migration** (`rooms::AppSettings::migrate_presentation_at`, called by `main.rs` right after logging starts,
**before** the mode is read, so the very first start after the update already runs on Vsync, no second restart):

- A settings file without `presentation_default_applied = true` is an older one. Its `presentation_mode` becomes `AutoVsync`
  and the marker is written in the same file write. Every later start finds the marker and does nothing, so whatever the user
  picks afterwards (Mailbox, Immediate) is never touched again.
- The marker is its own key in the settings file, not tied to a version or a branch: it works the same when the feature
  ships as a normal release.
- A **fresh install** (no file) needs no write: `AppSettings::default()` is Vsync with the marker set, so its first save
  carries both.
- Linux only (`cfg!(target_os = "linux")`); on Windows nothing changes and Mailbox stays the default and the "(default)" label.
- The file is edited as a TOML table and written through a temporary file plus rename: keys this build does not know survive,
  and a failed write leaves the old file whole.
- A file that **cannot be read or parsed** is left exactly as it is (`PresentationMigration::Skipped`, a warning in the log):
  rewriting it could lose settings. One that **cannot be written** (read-only folder) is also untouched and stays unmarked.
  Neither case decides anything for the user: nothing is applied in memory either, so there is no state in which the mode is
  overridden on every start while a choice cannot be saved. The cost is that such a user is not moved to Vsync; Settings
  warns them (below).
- *Why a one-time switch and not "force Vsync for frame generation":* the user's words: "when updating ... presentation is
  set to vsync once. This way people can still change it. You can then warn in the settings, that vsync is needed for framegen
  to work."

**The warning.** Settings > Interface > Display shows an amber banner whenever the selected mode is not Vsync (Linux only):
"Frame generation needs Vsync. With this mode it stays unavailable. Choose Vsync and restart the app to use it." The viewer's
"Frame generation" item says the same in one line ("Needs Vsync (Settings), then restart") when the run is not on Vsync.
The dropdown lists Vsync first on Linux and labels it "(default)"; Mailbox lost that label there.

**Known drawback.** Vsync is what Mailbox replaced on 2026-10-14 for a reason (next section): with a pop-out window open and a
stream faster than the monitor refresh, the windows starve each other on one thread and the main window can slow down (69 fps
measured then). Users who watch very fast streams in a pop-out can switch back to Mailbox in Settings; they lose frame
generation, and the migration never moves them again. Accepted by the user for frame generation.

### A hidden window stalls every window (GitHub #13, fixed for the popped-out stage)

With Vsync, a window the compositor shows no frames for (another workspace) can stall all of the app's windows. Seen in
the headless rig (sway, Mesa RADV): a popped-out stage dropped from 60 fps to no frames at all with the main window
hidden, the one UI thread blocked in `vkQueuePresentKHR` of the hidden surface, waiting for a frame callback. niri sends
hidden windows about one callback a second, which fits the reported ~5 fps.

- **The fix:** while the stage is popped out, the **main** window presents with Mailbox, so presenting it never waits
  (`stage::show_windows` calls `set_root_mailbox`, a patch in `vendor/egui-wgpu/`, see its `PATCHED.md`). The pop-out
  keeps Vsync, so frame generation still works there. When the stage comes back, the main window returns to Vsync. A
  surface without Mailbox keeps the configured mode. *Why the main window:* while the stage is out it normally shows only
  the "stage is in its own window" note, which needs no Vsync. Anything else it shows meanwhile (another room, settings)
  is also presented with Mailbox, so frame generation in the **main** window is not vsync-paced during that time.
- **Not fixed:** the reverse case (a hidden pop-out stalls the main window) and single-stream pop-outs.
- **Why a patched library:** eframe 0.33.3 has one present mode for every surface, cannot skip the paint of a viewport,
  and Wayland (winit 0.30) reports no "occluded" event. A deferred stage pop-out would not help: single-stream pop-outs
  are deferred and stall the same way, because the hidden main window still repaints itself on the same thread. The user
  approved vendoring the patch (2026-12-27).

## Why Mailbox was the default (2026-10-14; still true on Windows)

eframe presents its viewports **serially on one thread**, and with `Fifo` (what `AutoVsync`
resolves to) every present blocks until *that window's own* vblank. With a pop-out window open
and a stream faster than the monitor's refresh, the windows starve each other: measured on a
120 Hz monitor with a 240 fps stream, the **main window fell to 69 fps**. Mailbox never blocks
on vblank and held **240/240 fps in both windows**, and unlike Immediate it does not tear.
(Pop-outs: `superdoc/features/viewer-window.md`; renderer: `superdoc/features/video/decode-and-display.md`
"Native display".)

Only settings files **without** a stored mode got that default: every save writes the whole
`AppSettings`, so an existing user's stored `AutoVsync` was kept. (On Linux the 2026-12-15 migration above now overrides stored
Mailbox/Immediate once.)

## Where it is stored and applied

- `rooms::AppSettings.presentation_mode`, in the settings TOML
  `$XDG_CONFIG_HOME/simple-screensharing/settings.toml` (`AppSettings::config_path`), next to the
  language. Its own small enum rather than `wgpu::PresentMode`, so the persisted schema survives a
  wgpu upgrade that renames variants.
- `rooms::AppSettings.presentation_default_applied` is the migration's marker (above).
- `main.rs` reads it once at startup (after the migration) and hands `PresentationMode::to_wgpu()` to
  `NativeOptions.wgpu_options` (`wgpu_configuration`).
- **Restart to apply.** The pinned eframe/egui-wgpu (0.33.3, wgpu 27) keeps the surfaces and
  `WgpuConfiguration` private, so the surface can be configured only once, before the window
  exists. Selecting a mode saves immediately (`UiAction::SetPresentationMode`) and the dropdown shows
  a "restart to apply" hint while the selection differs from `launch_presentation_mode`. A real
  dependency limit, not a design preference: if a future eframe exposes surface reconfiguration,
  live switching would be strictly better.

## The dropdown

In the **Settings modal** (`ui/modals.rs`, `PRESENTATION_MODES`, locale keys
`ui.settings.mode_*`), beside the language select. It is a global rendering setting, not per
room or per stream. A mode the surface lacked in a run that fell back to Vsync (below) is not drawn at all (`presentation_choices` in `ui/modals.rs`: "hide what does nothing", user rule 2026-11-01); Vsync, the mode really in use, shows as selected and the stored value is left alone. Labels come from `presentation_label` (the default of the platform says "(default)"), the select order from `PRESENTATION_MODES` (Vsync first on Linux), the warning from `presentation_needs_vsync_warning`; dump keys `presentation`, `presentation_warning`, rect `settings.presentation`. (Before the egui rebuild it was a card on the Settings nav tab; see
`superdoc/ui/APP-SHELL.md` for the current shell.)

## If the mode is unsupported: relaunch with Vsync

An earlier version of this page claimed wgpu falls back to Fifo for an unsupported
`Immediate`/`Mailbox`. **wgpu 27 does not**: it fails fatally with `UnsupportedPresentMode` at
surface configure. So for any mode except `AutoVsync`, `main.rs`'s adapter selector checks
`surface.get_capabilities(adapter).present_modes` while choosing the adapter (mirroring wgpu's own
power-preference ranking), sets `PRESENT_MODE_UNSUPPORTED` and fails the setup if the mode is
missing. `main` then **relaunches itself** (`exec`, because winit cannot build a second event loop
in one process) with `SSS_PRESENT_MODE_FALLBACK=1`, which forces `AutoVsync` for that run. The
stored setting is left alone.

## Repaint cadence is not the same thing

Removing the vsync ceiling means nothing throttles repaints any more, so the shell caps idle
polling itself: `request_repaint_after` of 50 ms focused / 500 ms unfocused
(`IDLE_REPAINT_INTERVAL` / `UNFOCUSED_REPAINT_INTERVAL`, `ui/mod.rs`). Video repaints are separate
and frame-driven (a waker thread per view, `video/decode-and-display.md` "Native display"), so a backgrounded
window with no video does not spin the GPU in any mode. `decode::PacingState` is unrelated: it
decides *which frame* is shown, not how fast the surface can present, and it is not on the display
path today.

## Related docs

- `superdoc/ui/STYLING-GUIDE.md` and `superdoc/ui/APP-SHELL.md`: the modal and its widgets.
- `superdoc/architecture/overview.md`: module map.

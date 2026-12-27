# Patched egui-wgpu 0.33.3

The crates.io source of `egui-wgpu` 0.33.3 (upstream commit in `.cargo_vcs_info.json`) with one change,
used through `[patch.crates-io]` in the root `Cargo.toml`. The licence files are upstream's.

**What changed** (all in `src/winit.rs`, marked `PATCH`): a new `pub fn set_root_mailbox(on: bool)`.
While on, the **root** viewport's surface is configured with `Mailbox` (if the surface supports it,
else the configured mode stays); every other surface keeps the configured present mode.

**Why** (GitHub #13): eframe paints all viewports one after another on one thread, and with `Fifo`
(Vsync) presenting a window the compositor shows no frames for blocks that thread. With the stage
popped out, a hidden main window stalled the pop-out. eframe's API cannot set a present mode per
window or skip a paint. The app sets the flag while the stage is popped out
(`client/src/ui/stage/mod.rs::show_windows`). Details: `superdoc/features/presentation-modes.md`.

**On an eframe upgrade:** re-apply this to the matching `egui-wgpu` version, or drop the vendored
crate if upstream skips presenting hidden windows.

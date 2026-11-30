# Resolution of a share (Native, 1440p, 1080p, 720p)

The sharer picks the size the picture is sent at: **Native** (the source's own size) or a **tier**, a target
height of 1440, 1080 or 720 pixels. Native client, 2026-11-30. The browser client has the identical rule
([`../website/stream-resolution.md`](../website/stream-resolution.md)), so a share reads the same on both.

Part of the Stream Control reference, hub: `superdoc/features/stream-control.md`. UI: `ui/SHARE-FLOW.md`
"Resolution row", `ui/STAGE.md` "Share menu".

## The rule

- A tier is a **target height**. The width follows the **source's aspect ratio**, both rounded to even numbers
  (the encoders and scalers want that): `capture::destination::size_for_tier`. 2560x1440 at 720p is 1280x720,
  3440x1440 at 1080p is 2580x1080.
- **Never upscale.** A tier whose height is not smaller than the source's is *not effective*
  (`capture::destination::tier_is_effective`) and the stream goes out Native. Before a share has a source (the
  menu of an idle room) every tier is on offer; once the source is known the share menu and the modal show a
  not-effective tier **disabled** with the tooltip "The source isn't larger", and a stored choice of such a tier
  shows **Native** lit, because that is what is sent. The stored choice itself is untouched: it applies again to a
  larger source.
- The LIVE header of the share menu shows the size **actually sent** (`Destination::live_params`), not the
  source's, so a 720p share on a 1080p screen reads `1280x720 · H.264 · ...`.
- Resolution is **not part of a preset**: Text, Quality and Gaming set FPS, encoding and keyframe interval only,
  and `EncoderPreset::detect` ignores the resolution. *Why:* the user picks it independently, and a preset that
  also moved the size would surprise someone who chose 720p for bandwidth and then tapped Gaming for the FPS.

## How it reaches the encoder (no new mechanism)

The per-destination size already existed: `VideoParams::width/height`, served by each tee branch's own
`vapostproc` (GPU) or `videoscale` (System) and capsfilter (`capture::branch::add_branch`). Only the *chooser* was
missing: `DestEdit::scale_percent` (a share of the source) was never set by any UI and is gone. In its place:

| Piece | Where |
| --- | --- |
| Tier of an edit buffer | `session::DestEdit::resolution_height` (0 = Native) |
| Tier to size | `DestEdit::edited_params` -> `destination::size_for_tier(source, tier)` |
| Live switch | `AppState::edit_destination` -> `apply_destination_edit` -> `CaptureHandle::change_destination` -> `classify_change`: width/height differ -> **`ChangeTier::BranchSwap`** (tier 2, make-before-break, the viewer sees no gap; `stream/go-live-and-destinations.md` "Editing a live destination") |
| Start | `AppState::go_live` builds the first destination's `VideoParams` with `size_for_tier(source, AppState::resolution_height)`; `add_destination` does the same when it has no sibling to copy |
| Edit buffer of a new destination | `destination::tier_of(params, source, stored)`: the destination's own height when smaller than the source, else the stored choice when that is not effective on this source (so an FPS edit later does not drop it), else Native |

A source that changes size under a live share (monitor mode, rotation) is still carried over by
`rescale_for_new_source`, which keeps the destination's *share of the source*, not the tier; the next settings edit
resolves the tier against the new source again. Left alone on purpose: a rotation to portrait makes "720p" ambiguous
anyway, and the rescale path is shared with the resize recovery (`stream/capture-sources.md`).

## Remembered like the other stream settings

`rooms::StartStreamDefaults::resolution_height` (`#[serde(default)]`, so an older `settings.toml` loads as Native),
live copy `AppState::resolution_height`, carried by `ui::NextStream::resolution_height`. Saved at Go live, on every
edit of a live share (`apply_destination_edit`, from the edit buffer) and loaded by `apply_start_stream_defaults`
before each share, like FPS and the rest (`stream/encoder-tuning.md` "Start-stream defaults").

**The idle share menu saves at once** (`ui/apply.rs` `save_next_stream_unless_staged`): a pick made while no share is
staged is written to the saved defaults immediately. *Why:* the menu entry and the bar's button both start a share
with `apply_start_stream_defaults`, which reloads the saved values over the live fields, so an unsaved pick (this
also held for the FPS and Preset picks of that menu) was silently overwritten at the click. While a share is staged
the modal is the editor and Go live saves, as before (user, 2026-11-05: "not saved on every keystroke").

## Where it is offered

- **Share menu** (the bar's Share arrow), a section **Resolution** (DE "Auflösung") directly under FPS, same
  segmented control: `Native | 1440p | 1080p | 720p`. Visible off and live; live it switches the running share
  through the same action as the FPS row (`EditDestination`).
- **Stream settings modal**, Video card, after FPS (order: Preset, FPS, Resolution, Encoding, Keyframe, caption).
- The bar's main Share button is unchanged: picker, then live at once with the saved choice, **no extra question**.

*Why this shape (user, 2026-11-30):* "Beim Screenshare einstellen können, in welcher Qualität und Auflösung man
streamt. Es soll nicht penetrant sein." So no dialog before the picker and no new button on the bar: the choice sits
in the menu people already open for FPS and Preset, and is remembered so it is asked once, not on every share.

Tests: `capture::destination::tests` (tier math, never upscale, even widths, `tier_of`, a tier switch is a
`BranchSwap`), `session::ui_ops_tests::an_edit_resolves_its_resolution_tier_against_the_source`,
`rooms::tests::a_file_without_a_resolution_tier_loads_as_native`,
`ui::tests::the_resolution_pick_of_the_idle_share_menu_is_saved_but_a_staged_one_waits_for_go_live`.

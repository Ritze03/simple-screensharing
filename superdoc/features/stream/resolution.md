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
  menu of an idle room) every tier is on offer and Native reads plain "Native". Once the source is known
  (`share::resolution_segments`) the not-effective tiers are **not shown at all** and Native reads "Native · 1440p"
  (the source's own height with a `p`, DE "Nativ · 1440p"; a 1080p source: `[Native · 1080p] [720p]`, a 720p one:
  `[Native · 720p]`, an odd height such as 1600 is shown as is). A stored choice of a hidden tier shows **Native**
  lit, because that is what is sent. The stored choice itself is untouched: it applies again to a larger source.
  *Why (user, 2026-11-30, after trying it on a 1440p screen, where Native was lit and 1440p greyed):* "bei Auflösung
  ist ausgegraut, was ich jetzt gerade standardmäßig in Benutzung habe, weil ich halt auf 1440p streame. Vielleicht
  könntest du das irgendwie lösen, dass das markiert ist." A greyed tier that equals what you send read as broken, so
  the tier is dropped and Native carries the number instead (the former tooltip `ui.stream.res_not_larger` is gone).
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

`tier_of` only reads a height back as a tier when it *is* one (`RESOLUTION_TIERS`). After a source resize the
recovery re-add takes the proportional size of `rescale_for_new_source` (720p on a 1080p source that became 1440p is
1706x960): that height is no tier, so `tier_of` keeps the stored tier instead, and the row still lights 720p and the
next edit does not save a stray 960.

A source that changes size under a live share (monitor mode, rotation) is still carried over by
`rescale_for_new_source`, which keeps the destination's *share of the source*, not the tier; the next settings edit
resolves the tier against the new source again. Left alone on purpose: a rotation to portrait makes "720p" ambiguous
anyway, and the rescale path is shared with the resize recovery (`stream/capture-sources.md`).

## Remembered like the other stream settings

`rooms::StartStreamDefaults::resolution_height` (`#[serde(default)]`, so an older `settings.toml` loads as Native),
live copy `AppState::resolution_height`, carried by `ui::NextStream::resolution_height`. Saved at Go live, on every
edit of a live share (`apply_destination_edit`, from the edit buffer) and loaded by `apply_start_stream_defaults`
before each share, like FPS and the rest (`stream/encoder-tuning.md` "Start-stream defaults").

**Loaded at startup.** `AppState::default()` seeds the next-stream fields (FPS, bitrate, tune, quality, keyframe
interval, codec, resolution) from `settings.toml [start_stream_defaults]`, not from hardcoded values. *Why:* the idle
share menu shows these fields and saves them **whole**, so with hardcoded starting values the first click after a
restart (say Resolution 1080p) would have replaced a saved Gaming / 144 fps / AV1 / 720p with 60 fps / H.264. Seeding in
`default()` (which already reads the settings) was preferred over calling `apply_start_stream_defaults` once at app
start: one place, no second step to forget. `apply_start_stream_defaults` still reloads before each share.

**A hand-edited resolution is clamped.** `StartStreamDefaults::sanitized` (applied when seeding and by
`AppState::start_stream_defaults`) turns anything that is neither 0 nor in `RESOLUTION_TIERS` into Native
(`destination::clamp_tier`), so `resolution_height = 900` cannot start a 900p stream.

**The idle share menu saves at once** (`ui/apply.rs` `save_next_stream_unless_staged`): a pick made while no share is
staged is written to the saved defaults immediately. *Why:* the menu entry and the bar's button both start a share
with `apply_start_stream_defaults`, which reloads the saved values over the live fields, so an unsaved pick (this
also held for the FPS and Preset picks of that menu) was silently overwritten at the click. While a share is staged
the modal is the editor and Go live saves, as before (user, 2026-11-05: "not saved on every keystroke").

## Where it is offered

- **Share menu** (the bar's Share arrow), a section **Resolution** (DE "Auflösung") at the **top**, directly under the
  header line and above Preset: `Native | 1440p | 1080p | 720p` (fewer once the source is known, see "The rule").
  Visible off and live; live it switches the running share through the same action as the FPS row (`EditDestination`).
- **Stream settings modal**, **Source** card (DE "Quelle"), the row directly under Screen and above Audio. The Video
  card (Preset, FPS, Encoding, Keyframe, caption) no longer has it.
- hs-drive dump rects `res.0..` are the segments **as shown**, Native always `res.0`; with a 1080p source `res.1` is
  720p and there is no `res.2`/`res.3`.

*Why it sits with the source, not the preset (user, 2026-11-30):* "unterhalb von Preset macht es keinen Sinn, weil es
nicht zum Preset dazugehört … bei Source würde es mehr Sinn machen." Resolution is not part of a preset (above), so
it goes where the picture's origin is (menu: first section; modal: Source card), not under the preset buttons.
- The bar's main Share button is unchanged: picker, then live at once with the saved choice, **no extra question**.

*Why this shape (user, 2026-11-30):* "Beim Screenshare einstellen können, in welcher Qualität und Auflösung man
streamt. Es soll nicht penetrant sein." So no dialog before the picker and no new button on the bar: the choice sits
in the menu people already open for FPS and Preset, and is remembered so it is asked once, not on every share.

Tests: `capture::destination::tests` (tier math, never upscale, even widths, `tier_of` incl. a stray height,
`clamp_tier`, a tier switch is a `BranchSwap`), `rooms::tests::a_hand_edited_resolution_that_is_no_tier_is_clamped_to_native`,
`session::ui_ops_tests::a_fresh_app_starts_from_the_saved_stream_settings_and_an_idle_pick_keeps_the_rest`,
`...::a_hand_edited_resolution_starts_as_native`,
`ui::tests::saved_stream_settings_survive_a_restart_and_an_idle_pick_of_another_field`, `session::ui_ops_tests::an_edit_resolves_its_resolution_tier_against_the_source`,
`rooms::tests::a_file_without_a_resolution_tier_loads_as_native`,
`ui::tests::the_resolution_pick_of_the_idle_share_menu_is_saved_but_a_staged_one_waits_for_go_live`,
`ui::share::tests::the_resolution_row_hides_tiers_the_source_does_not_exceed_and_names_the_source_height`.

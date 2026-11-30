# Website: the sharer's resolution choice (2026-11-30)

The browser sharer picks the resolution that is encoded and sent: **Native / 1440p / 1080p / 720p**, in the Share menu's popover and in "All stream settings". Part of the
browser client, see `superdoc/features/website.md`. The native client has the same choice, same rules ([`../stream/resolution.md`](../stream/resolution.md)). User request (German): *"Beim Screenshare einstellen
koennen, in welcher Qualitaet und Aufloesung man streamt. Es soll nicht penetrant sein."*

## What the user sees

- **Share menu** (the arrow next to the Share button, `menus.js` `shareMenu`): a section **Resolution** (DE **Auflösung**) at the **top**, directly under the header line (resolution · codec · bitrate)
  and *before* Preset, FPS and the actions: header, RESOLUTION, PRESET (+ caption), FPS, share/source actions. The same dense segmented control as FPS (`menus.js` `resOptions`). Shown OFF (next share),
  staged and LIVE.
- **All stream settings** (`app.js` `renderStreamModal`): the same row in the **Source** card, directly under the screen row and above Audio, screen shares only. It is no longer in the Video card.
- **Tiers are target heights.** *Native* = the source's size. 1440p / 1080p / 720p set the height; the width follows the **source aspect ratio**, rounded to an even number
  (`video-tx.js` `fitSize`; 2560x1440 -> 720p = 1280x720, a 21:9 3440x1440 -> 1080p = 2580x1080).
- **Never upscale, so larger tiers are not shown.** With no source yet (menu OFF, before the picker) all four are offered and Native reads plain "Native" / "Nativ". As soon as the source is
  known, staged or LIVE (`sourceSize(cap)`), every tier whose height is **not below the source's** is left out, and Native shows the source height: "Native · 1440p" / "Nativ · 1440p"
  (`ui.stream.res_native_h`, the real height for a non-standard source: 1600 -> "Native · 1600p"). 1080 source -> [Native · 1080p] [720p]; 720 or smaller -> only [Native · <h>p]. A stored tier that is
  not effective (stored 1440p, 1080p screen) lights **Native**, what is really sent (`menus.js` `resCur`, used by the menu and `renderStreamModal`); the stored value is untouched and applies
  again on a larger source. On the wire `fitSize` returns the source size when `h <= maxHeight`.
  *Why (parity with the native app; user, German, 2026-11-30):* first "nur anbieten bzw. wirksam, wenn kleiner als die Quelle"; then, seeing a 2560x1440 source with Native lit and 1440p greyed:
  "bei Auflösung ist ausgegraut, was ich gerade standardmäßig in Benutzung habe, weil ich auf 1440p streame … dass das markiert ist". A greyed tier equal to what you send looked wrong, so
  the larger tiers are hidden and Native carries the source height instead (the lit button *is* the 1440p you stream).
  *Why the placement:* "unterhalb von Preset macht es keinen Sinn, weil es nicht zum Preset dazugehört … bei Source würde es mehr Sinn machen." A preset ignores resolution (below), so the row
  belongs with the source: first in the popover, in the Source card in the modal.
- **The LIVE header shows what is actually sent**, not the source: `capture.js` `captureRes(c, d)` reads the running encoder's size (`d.share.sender.width/height`), falling back to the
  source scaled by the destination's choice. The same number is on the own tile's hover card and the tile menu. The "Source" card of the settings modal still shows the source's size.
- **Not pushy.** The main Share button is unchanged: straight to `getDisplayMedia`, then live at once with the remembered settings, **no extra question**. The menu's
  "Share your screen…" path starts the modal with the menu's choice, like preset and FPS. *Why (user: "nicht penetrant"):* the choice lives where FPS and preset already live, as one
  more row in a menu people only open when they want to tune; it is never a dialog in the way of "just share".

## Remembered, like the other stream settings

`settings.stream.resHeight` in the `sss.settings.v1` localStorage object (`store.js` `loadSettings` / `normalizeStream`, `RES_TIERS = [0, 1440, 1080, 720]`): **0 = Native** (the
default). Settings saved before it existed have no key, anything not in `RES_TIERS` (900, "720", null) loads as Native. It travels with every destination (`capture.js` `encCfg`,
so Go live, Add here, Move here and a restart keep it) and, like FPS, every edit of a live screen share is stored too (`editDest`). **Not part of a preset:** `presetOf`,
`presetPatch` and `litPreset` ignore it, so picking a preset never changes the resolution and a resolution never unlights a preset.

## A live switch = the FPS code path

A running WebCodecs share cannot change its size, so `editDest` restarts the destination exactly as for an FPS change: the new share starts first, then the old one retires; viewers
see the stream end and start again (the viewer's resume re-watches it by `stableKey`). The modal's restart note names resolution.

## How it is downscaled (`video-tx.js`, `room-client.js`)

`startShare({ maxHeight })` -> `VideoSender({ maxHeight })`. The encoder is **configured at the target size** (`fitSize(frameW, frameH, maxHeight)`), and each captured `VideoFrame` is
passed to `encode()` unchanged: **Chromium's `VideoEncoder` scales a frame of another size to the configured size itself**. The H.264 level is chosen from the *target* size
(`encoderCandidates`), the announced stream size (`AnnounceStream` width/height, what viewers lay the tile out with before the first frame) is the target size too, and a source resize
that does not change the target (cap below both sizes) causes no reconfigure; one that does (different aspect) reconfigures and forces a keyframe, as before.

*Why this and not the alternatives:* `track.applyConstraints({ height })` on a display-capture track is browser-dependent, may be ignored or change the aspect, and would also shrink the
own-tile preview and every other destination sharing the same capture (each destination has its own clone and its own tier). Scaling each frame in script (OffscreenCanvas /
`createImageBitmap` resize) costs a copy and a GPU/CPU round trip per frame at 60-240 fps. The encoder's own scaling is free of both and needs no wire change.
Verified 2026-11-30 (headless Chromium 153, software OpenH264): the viewer decodes exactly 1280x720 from a 1920x1080 source, the whole picture scaled, not cropped.

*Browser caveat:* only Chromium is a sharer (Firefox cannot encode, `docs/dev/README.md`), so the scaling rests on Chromium's behaviour; another engine whose `VideoEncoder`
rejected frames of a different size would need a canvas scale step in `VideoSender#handleFrame`.

## Tests

- `docs/dev/tests.js`: `fitSize` (cap, aspect, even, never upscale, native untouched) and the stored choice (default Native, old file, garbage dropped, preset unaffected).
- `docs/dev/tests.js` also: `resOptions` (all four and plain Native with no source; larger tiers left out and "Native · <h>p" with a source, incl. 1600 and <= 720) and `resCur`.
- `docs/dev/e2e/resolution.mjs` (real site UI, headless Chromium, a real relay, a second browser as viewer, video only): popover OFF (RESOLUTION first, before PRESET and FPS and directly under the header,
  four options, plain Native, default Native), 720p then "Share your screen…" -> the modal shows `Native · 1080p`, `720p*` in the Source card under the screen row -> Go live -> the viewer receives
  1280x720 and keeps decoding; LIVE header shows 1280×720 and the popover [Native · 1080p] [720p*] at the top; live switch to Native (viewer 1920x1080) and back; the modal's row live; stored 1440p survives a
  reload, the main button goes live with no dialog and sends native 1920x1080, with Native lit, 1440p not shown and the stored value still 1440; a 2560x1440 source with 1080p sends 1920x1080 and shows
  [Native · 1440p] [1080p*] [720p].

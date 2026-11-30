# Website: the sharer's resolution choice (2026-11-30)

The browser sharer picks the resolution that is encoded and sent: **Native / 1440p / 1080p / 720p**, in the Share menu's popover and in "All stream settings". Part of the
browser client, see `superdoc/features/website.md`. The native client has the same choice, same rules ([`../stream/resolution.md`](../stream/resolution.md)). User request (German): *"Beim Screenshare einstellen
koennen, in welcher Qualitaet und Aufloesung man streamt. Es soll nicht penetrant sein."*

## What the user sees

- **Share menu** (the arrow next to the Share button, `menus.js` `shareMenu`): a section **Resolution** (DE **Auflösung**) directly under FPS, the same dense segmented control as FPS
  (`menus.js` `resOptions`). Shown OFF (next share), staged and LIVE.
- **All stream settings** (`app.js` `renderStreamModal`, Video card, under FPS): the same row, screen shares only. Same disabling as the menu.
- **Tiers are target heights.** *Native* = the source's size. 1440p / 1080p / 720p set the height; the width follows the **source aspect ratio**, rounded to an even number
  (`video-tx.js` `fitSize`; 2560x1440 -> 720p = 1280x720, a 21:9 3440x1440 -> 1080p = 2580x1080).
- **Never upscale.** With no source yet (menu OFF, before the picker) all four are offered. As soon as the source is known, staged or LIVE (`sourceSize(cap)`), a tier whose height is **not below the source's** is disabled
  with the tooltip "The source isn't larger" / "Die Quelle ist nicht größer" (`ui.stream.res_not_larger`). A stored tier that is not effective (stored 1440p, 1080p screen) lights **Native**, what is
  really sent (`menus.js` `resCur`, used by the menu and `renderStreamModal`); the stored value is untouched and applies again on a larger source. On the wire `fitSize` returns the source size when `h <= maxHeight`.
  *Why:* parity with the native app, user rule "nur anbieten bzw. wirksam, wenn kleiner als die Quelle".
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
- `docs/dev/e2e/resolution.mjs` (real site UI, headless Chromium, a real relay, a second browser as viewer, video only): popover OFF (row under FPS, four options enabled, default
  Native), 720p then "Share your screen…" -> the modal shows 720p -> Go live -> the viewer receives 1280x720 and keeps decoding; LIVE header shows 1280×720; 1440p and 1080p disabled
  with the tooltip on a 1080p source; live switch to Native (viewer 1920x1080) and back; the modal's row live and staged with a known source (tiers disabled); stored 1440p survives a reload, the main button goes live with no dialog
  and sends native 1920x1080, with Native lit and 1440p disabled; a 2560x1440 source with 1080p sends 1920x1080 with only 1440p disabled.

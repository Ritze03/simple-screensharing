# Video: frame generation

A Linux viewer adds pictures between the real ones of a stream so that a 60 fps share looks smooth on a 120 Hz or faster display.
The sharer helps by sending *motion data* (the block motion of every pair of consecutive streamed frames); the viewer's GPU
synthesises the in-between pictures from it. Part of the video pipeline hub (`superdoc/features/video-pipeline.md`). Wire format:
`architecture/protocol-spec.md` §4.1.2 (capability and handshake) and §6.8 (payload). Row 241 (sharer, wire), row 242 (viewer, UI,
presentation mode), 2026-12-15, on branch `dev-test-framegen`.

## What it is, in one paragraph

The library is the V3.5 "Hybrid" interpolator of the `frame-gen-ritz` project, vendored in `third_party/frame-gen-ritz/` and wrapped by
the `framegen/` crate (`Viewer`, `Pacer`, `Sender`, `Field`). The **sharer** runs the library's motion search (`Sender`) on the
frames the encoder is given and sends the result as a second relay stream of kind `Motion` next to the video. The **viewer** subscribes
to it only while Frame generation is on for that stream, matches each packet to the two decoded frames it belongs to, and lets the
library synthesise `t` between them (`Viewer`) at every display refresh, paced by the library's pacer (`Pacer`, Smoothness priority).
Nothing is estimated or uploaded while nobody uses it.

## What the user decided (and why)

Everything below is the user's call of 2026-12-15 unless marked otherwise.

- **Two switches, both opt-in.** The streamer turns on "Offer motion data" per stream (stream settings modal, "Frame generation" card);
  a viewer then switches on "Frame generation" for that stream in its `...` menu. Only then does the relay send the motion data.
  *Why:* the streamer pays the upload (about 2 Mbit/s, on top of the stream's bitrate limit, label "about 2 Mbit/s extra"), the viewer
  pays the GPU and the delay; each decides for themselves. A stream that does not offer it has the switch disabled with the reason.
- **Linux desktop client only, both ends.** No browser, no Windows (both still build and behave as before; the crate is an empty
  library there, `ui::framegen::SUPPORTED` is false). Old clients, browsers and old relays must not notice anything (capabilities, below).
- **Library mode is fixed:** V3.5 Hybrid, Fluidity, Performance: algorithm V3, `v3Motion` 1, `v3Blend` 1 (`kV3BlendFluidity`), flow
  scale 4, no subpixel, V3 guard off, UI protection "Whole screen V2" (own section below), static HUD protection as strong as the library allows ("Strong": `hudBonus`
  2.5 instead of its default 1.0, in `framegen/csrc` for the local search, the import and the sender). *Why no knobs:* the user judges
  quality live and wanted one good setting, not a settings page.
- **Pacing priority Smoothness, output up to the display refresh.**
- **Motion data is not a video feature of the stream:** unavailable on a stream without it. A dev aid for A/B (`SSS_FG_SOURCE=local`)
  runs the library's own search on the decoded frames, also on streams without motion data.
- **One framegen stream per viewer at a time (v1).** A hand-switched stream keeps it; a second asks and gets "Already on for another
  stream". A stream that got it through the remembered choice gives way to a click elsewhere.
- **The viewer's choice is remembered** (`AppSettings::frame_generation`, default off): streams watched after a click on start with it by
  themselves and wait silently for the sharer's motion data. *Why:* the user: "future streams automatically use it, when he used it
  once". Only a click changes it, never a failure or a stopping sharer. Rules for several streams, webcams, a manual off and GPU errors:
  module docs of `client/src/session/frame_generation.rs`.
- **The overlay shows "60 → 120 fps"** (real → shown) in every presentation, in a tile on hover even with Show stats off (`ui/STAGE.md`).
  A display less than 10 % faster than the stream gets nothing generated; the menu says so (`ui::framegen::display_too_slow`).
- **Needs Vsync presentation.** The migration that moves existing installs to Vsync once, and why, is in
  `features/presentation-modes.md`; the Settings warning says "Frame generation needs Vsync".
- **HUD evidence is not sent** (decision after measurement): the sender leaves the HUD plane empty and the viewer treats every block as
  HUD before the import; the measured loss is at most 0.02 dB. The wire format keeps the plane (`HUD_BITS`), so it can be switched on
  later without a version change of the relay.

- **"Whole screen V2" for HUDs and crosshairs**, found on the streamer's side, always on with frame generation, no setting (section below).

## Whole screen V2: HUD and crosshair protection

The library's `CrosshairV2` with the box set to the whole frame: a pixel that stands still (at most 3.5 levels of change) and is contrasty (20
levels against its 7x7 surroundings) for 8 frames is *interface*; it stops being that after 4 changed frames. In a generated picture interface pixels are
taken from the newer real frame instead of being moved, and the motion of the scene does not smear them.

- **Found on the streamer's frames, sent with the motion** (`framegen::Sender::ui_mask`, one bit per pixel). *Why:* the stillness test compares
  consecutive frames by a few levels, which clean frames pass and compressed ones do not reliably, and the user preferred it there.
  **On brightness only** (a flag in the vendored `ui_v2_update.comp`): NV12 has one colour sample per 2x2 pixels, so at the edge of a still
  element it holds the moving background too; with colour a thin crosshair lost a fifth of its pixels.
- **A pixel that changed in the pair is not in that pair's mask**, and the viewer never holds a pixel the streamer took away: pasting a wrong pixel is
  worse than not protecting one. The rest of the design follows from that rule: `protocol/src/motion/ui.rs` module docs (changed tiles, a rolling refresh
  within 60 packets, clearing after a loss, a byte budget).
- **Viewer:** `MotionInbox` keeps the mask in PTS order; `Viewer::import_ui` turns it into the library's masks before each pair's estimate. The mask is
  grown by 1 px there; such a rim pixel is taken from the real frame only if it hardly changed between the two decoded frames (`RIM_THRESHOLD`).
- `SSS_FG_SOURCE=local` has no streamer's mask: the viewer searches its decoded frames itself (`Viewer::observe`, threshold 8 levels, chosen and not measured).
- **What stays unprotected:** parts of the HUD that change (a running digit, a minimap, a health bar's end) for the frames they change in and up to 15
  packets after; see-through elements over a moving scene; flat areas inside an element (not contrasty, but nothing to see there either); an element that
  differs from its background in colour only; the first 8 to 23 frames after an element appears or a viewer joins (up to a second then). Interface pixels
  step once per real frame, as without frame generation. While more than 60 % of the picture stands still, nothing new is sent.
- **Cost** (RDNA3 card shared with another program, crate tests): streamer GPU 0.7 ms per frame at 1080p, 1.4 ms at 1440p, 33 / 59 MB of memory (16 bytes per
  pixel), about 0.4 ms of CPU per packet; viewer GPU 0.1 to 0.5 ms per pair, CPU 0.2 ms. Upload 17 kbit/s at 60 fps for a still HUD, 33 with a running timer and
  a panel that opens and closes, never more than the budget (800 bytes per packet, 0.38 Mbit/s at 60 fps).
- **Proof:** `framegen/tests/ui.rs` (a HUD and a crosshair over a fast pan, with noise on the viewer's frames: 0 % of the HUD pixels broken, 58 % without
  protection), `protocol/src/motion/ui/tests.rs` (loss, joins, late and damaged packets). No real game was compared: the user does that (`SSS_FG_UI=off`).

## Data flow

```text
SHARER                                                         RELAY                     VIEWER
capture tee -> encoder (VA, helper process)  --video-->        forwards  --video-->      decode -> latest-only slot (always)
                 |  enc_helper.rs send_frame                                                       \-> FrameFifo (cap 6, only with FG on)
                 v  tap (exactly the encoder's frames, NV12 DMA-BUF)                              decode/fg/run.rs (paint time, UI thread)
        motion/tap.rs -> motion/estimator.rs (own Vulkan device,                                   NV12->RGBA, MediaClock, Pacer, Viewer
          framegen::Sender: motion search only) -> Field                                           synth(prev, curr, t) on wgpu's device
        motion/packet.rs (protocol/src/motion.rs encode)                                                      ^
        motion/pairs.rs: wire PTS of prev/curr                                                       MotionInbox (decode/fg/inbox.rs) <- motion/wire.rs
        net.rs: Motion stream (kind 2, label = video label,   --motion-->   forwards only to     <-- session/frame_generation.rs MotionLink
                 width = video stream id), no NACK, no cache                 CAP_MOTION clients       (subscribe, decrypt, push off the UI thread)
```

**Sharer** (`client/src/motion/`):

- `dest::MotionDest` per video destination: the switch (`set_offer`, default off; `SSS_MOTION_OFFER=1` turns it on at start), the
  state (`state::OfferState` Off / NotPossible(Blocker) / Starting / Offered / Active{viewers}), the encoder tap, the estimator worker,
  the pair matching and the sending. `session/frame_generation.rs` `AppState::apply_motion_offers` brings every destination in line with
  the share's switch on every frame (level-triggered, so it holds after a capture restart, branch swap, fan-out, transfer or
  reconnect without a hook at any of them).
- The tap, the input PTS and the buffer release: `features/stream/capture-pipeline.md` "Frame generation: the encoder tap".
- The estimator has its own Vulkan device on the GPU that encodes (`SSS_MOTION_RENDER_NODE` overrides the render node) and imports the
  frames' planes through dup'ed fds, copies them into images of its own and releases the buffer at once. It releases its GPU device after
  20 s without a viewer.
- `ctl.rs` announces the Motion stream only after the relay acked (`MOTION_TAG_HELLO` / `MOTION_TAG_ACK`) and stops it with the video
  stream. With 0 subscribers (`SubscriberCount`) nothing is estimated or sent.
- Motion packets bypass the video pacing and the NACK ring and are *skipped* (not queued) while the connection's datagram queue is half
  full (`ctl::ClientSink`): quinn evicts the OLDEST queued datagram when full, which would be a video fragment.

**Relay** (`server/src/relay.rs`, `room.rs`): see §4.1.2. It never decodes a Motion packet; it shows the stream only to clients with
`CAP_MOTION`, sends no keyframe request on a Motion subscribe, keeps no fragment cache. `SSSHARE_MOTION=0` is the kill switch.

**Viewer** (`client/src/decode/fg/`, `session/frame_generation.rs`):

- The switch is a *wish* per watched stream; `RoomSession::sync_frame_generation` makes the wish, what is possible and what is applied
  agree every frame (`fg_target`, pure). Turning on = `FrameSource::set_frame_generation(true)` plus a `MotionLink` (a task that subscribes
  to the Motion stream and a thread that pushes each packet into the stream's `MotionInbox`). Off, unwatch, stream end or the Motion
  stream disappearing undoes both. The wish rides in `WantedStream`, so a reconnect or the sharer restarting its share switches it on
  again by itself (the new stream gets its own Motion stream). Hang up / unwatch drops the wish.
- `decode/fg/run.rs` runs at paint time from `render.rs`: drains the FIFO, converts due frames NV12 -> RGBA (compute, ring of 3), asks
  the pacer what to show at this vblank (a real frame, or `synth(prev, curr, t)`), records the library, repaints at the next vblank while
  the stream runs. The pair is matched to motion by the exact PTS of both frames (`MotionInbox::lookup`).
- **On wgpu's own VkDevice**, not a second one (a second device would need a cross-device copy of every frame). Rules that make it correct
  are in `decode/fg/gpu.rs`; two decisions changed from the first plan: wgpu-core 27 records its passes only at `finish()`, while
  `as_hal_mut` records at once, so recording the library into egui's encoder ran it BEFORE the conversion. Conversion + a 1-texel "touch"
  storage pass (keeps wgpu's layout tracking true: every image the library uses is GENERAL) go into one encoder of our own, the library
  into a second, submitted in that order inside `prepare` (so they also run when egui drops the paint, e.g. a resize).
- **One driver viewport per stream.** A stream shown in two windows has one pacer: the window that last prepared it drives; the others draw
  what it last produced. Pop-out works (measured).
- **The refresh rate is measured** from the paint cadence (`refresh.rs`), not asked: eframe 0.33 gives callbacks no monitor handle, and
  measuring also follows a window moved to another monitor. `SSS_FG_REFRESH_HZ` overrides it.
- **The stream's clock** (`media.rs`): `PTS + offset` is the moment a frame is shown; the offset moves slowly (a 98th-percentile late end
  plus a margin) so content runs at the sender's pace whatever the network does to single frames. *Why not the library's own arrival
  timing:* it recomputes its delay from the spread at every frame and stepped the content 10 ms then 6 ms where every step should be 8.
- **The delay is bounded** (`media.rs` `MAX_DELAY`, 90 ms behind the normal decode time) and a late frame is not taken for a new timeline.
  *Why:* a nearly still AV1 share sends 15 to 33 frames per second and one keyframe of 0.5 to 1 MB per second, which arrives 100 to
  480 ms late with everything queued behind it. The clock followed that (live logs: 250 to 1151 ms, for minutes, the audio with it) and
  the content time lay before every frame still held, so nothing was generated. Now a late keyframe is shown late or skipped, the
  clock keeps its place, and an excess is taken back at a tenth of real time. The test replays such a link. After a pause the waiting
  frames are kept: a share with less than one frame per 300 ms lost every one of them.
- **No driver calls during `exit()`** (`framegen::DriverWork`): the library is dropped only after the device went idle for everything
  submitted while it was alive; a size change re-creates it.
- A capture `GstBuffer` is never given to a second VA element in the same process; our own stream ids stay below 200 (Motion ids are
  200..=255).

## Pacing and the delay shown ("+37 ms")

Generated pictures need the NEXT real frame, so the picture is held back: the pair `(prev, curr)` is shown once `curr` is decoded, the
first generated picture due at `prev`'s time. The viewer adds that hold to the audio's picture reference (`AvSync`, `decode.rs`
`note_video` via `FrameSource::fg_delay_us`), smoothed at 40 ms/s, so lip sync follows.

**What the number is.** `FgStats::delay_ms`, shown in the menu ("On · 60 → 124 fps · +37 ms"), in the tooltip line and logged as `delay`.
Since the end-to-end proof it is the delay frame generation really adds between the decoder and the screen compared with the normal
path, as an estimate: **the pacer's hold + 1.5 refresh intervals** (0.5 for the paint grid, 1.0 for the Vsync queue), or **1 refresh
interval** on a display no faster than the stream, where nothing is generated and the picture is shown at once. Before, it was the
pacer's hold only, which understated the real figure by about 12 ms at 120 Hz.
*Evidence* (release, rig, 60 fps stream, the paint trace `SSS_FG_TRACE` joined with the compositor's frame callbacks of the client's
surface): decoded -> paint was the hold plus 4.2 ms at 120 Hz and plus 1.4 ms at 240 Hz (about half a refresh: the paint grid), and
paint -> screen was 15.6 ms at 120 Hz and 7.7 ms at 240 Hz, 1.9 refreshes at both, because the paint loop repaints at every vblank so
the Vsync queue stays full, one refresh more than the normal path, which paints only when a frame is new into an empty queue. The
audio uses the same number (`set_target_delay_us`). The 1.5 factor is a calibration from two refresh rates on one compositor; on a real
compositor the queue depth is the driver's `max frame latency` (wgpu default 2), so treat the figure as "about".
The hold itself grows with a slow stream (a 30 fps stream: about 41 ms hold, shown about 54 ms at 120 Hz) because a pair spans one frame
interval.

**Normal path comparison.** A 60 fps stream on a 60 Hz display has nothing to generate (`too_slow`: the display is under 1.1 x the
stream's rate): the newest frame is shown at once; measured 58.2 of 59.8 frames per second shown (frames that decode within one refresh
of each other merge, as on the normal path) and +16 ms. The user can leave the switch off there.

## Limits

- **Streamer:** 120 fps or less (`motion::state::MAX_FPS`; it was 75 until the user asked for 120). A frame comes every 8.3 ms then and a pair takes 1 to 3 ms,
  single ones up to about 8 under a game's load: two frames may wait above 75 fps (`dest::frame_slots`), so a slow pair costs nothing. An estimator that
  cannot keep up skips frames, then takes frames in a row again (a pair needs two), and the viewer shows real ones in the holes; the encoder never waits.
  GPU time, CPU time and upload per second are about twice those at 60 fps. The DMA-BUF
  helper path must be in use (hardware encoder in the helper process; the software encoder, the system-memory capture and the
  in-process encoder give `Blocker::NoDmabufPath`); a relay that acked (`RelayUnsupported` otherwise). The streamer's switch can be
  flipped while something blocks it; the reason is shown under it and the offer starts when the blocker goes away.
- **The display must be at least 1.1 x the stream's rate:** about 132 Hz for a 120 fps stream. Below that (120 fps on a 120 Hz display) there is nothing to
  generate: real frames, as without it, plus about one refresh of delay. Once it decided so, it needs 1.15 x to start again (`run.rs` `too_slow`).
- **Viewer:** the Vulkan device must allow it (`FgReason::NotVulkan | CreateFailed | Unsupported`), the picture must not be tiny
  (`TooSmall`), Vsync presentation (`NeedsVsync`), one stream at a time (`InUse`). Stream sizes and grids that differ from the
  motion packet's give real frames for that pair and one warning.
- Not generated for a pair whose motion packet is late or lost (the next real frame is shown at its time, never a wait that would judder);
  motion packets have no NACK, so loss shows as a few real-only pairs (2.2 % of pairs at 2 % loss).
- A paused or hidden window drops queued frames (FIFO cap 6, oldest out) and resumes; the library is released after 30 s of no painting.

## Failure behaviour

Everything falls back to the normal path and says so once in the log; the tile keeps showing the latest real frame.

- Viewer: any library error withdraws the wish with a reason (`FgStatus::Unavailable`); repeated GPU errors stop it ("Stopped after
  graphics errors", turn it on again to retry).
- Sharer: an estimator error or crash only turns motion data off for that share (`EstimatorFailed`, "switch it off and on to try
  again"); the video stream, the encoder fallback ladder and the stall recovery never see it. `SSS_MOTION_FAIL=<n>` forces it.
- The sharer's capture or encoder restarts (also a codec change): the Motion stream is announced again; a viewer with the switch on
  follows by itself. The relay stopping a video stream stops its Motion streams with it.
- Viewers that cannot see it: old clients, old relays (never acked: the switch is off with "This room's server is too old for it"), and
  browsers see no difference at all, byte for byte (§4.1.2).

## Environment switches (dev aids)

| Variable | Where | Effect |
| --- | --- | --- |
| `SSS_FG_SOURCE=local` | viewer | library's own search on the decoded frames; turns frame generation on for the first painted stream without UI |
| `SSS_FG_UI=off` | both | no interface protection, to compare: the viewer ignores the mask / the streamer neither searches nor sends it |
| `SSS_FG_REFRESH_HZ=<hz>` | viewer | fixed refresh rate for the pacer |
| `SSS_FG_FAKE_MOTION=1` | viewer | zero-motion packet per decoded pair pushed into the inbox: the import path and PTS pairing without a sender |
| `SSS_FG_DUMP=<dir>` | viewer | writes the first 60 output frames as `.ppm` |
| `SSS_FG_TRACE=<file>` | viewer | one line per taken frame (`frame <decoded us> <pts us>`) and per paint (`paint <now us> <content us> g\|r`), the normal path writes the same lines |
| `SSS_MOTION_OFFER=1` | sharer | the offer switch is on at the start |
| `SSS_MOTION_VERIFY=1` | sharer | estimate without subscribers and compare the DMA-BUF import with a CPU download |
| `SSS_MOTION_FAIL=<n>` | sharer | the estimator fails on its n-th frame (0 = at creation) |
| `SSS_MOTION_TRACE=1` | sharer | first PTS pairs of the tap and the pump |
| `SSS_MOTION_RENDER_NODE=<path>` | sharer | DRM render node for the estimator |
| `SSSHARE_MOTION=0` | relay | acts like a relay from before Motion |

## Measured (rig, release; an RDNA3 card, 1080p60 unless stated)

- **Sharer:** about 1.5-2.2 ms per pair estimated (2.1 ms at 1440p), video stays at 60.0 fps, motion packets 1.8 KB on average
  (0.9 Mbit/s at 60 fps and 0.4 at 30 fps on the rig's cube; the lab's real content gave 1.1-2.3 Mbit/s mean, p95 about 3), 2.7 KB at 1440p. Sharer CPU 4.5 -> 7.3 %
  of a core with motion data on and a viewer using it.
- **Viewer:** 60 in, about 124 out at a 120 Hz output (the headless output measures 123.5 Hz), library 0.16 ms per pair plus 0.24 ms per
  output at 1080p (0.22 / 0.40 at 1440p); CPU 5.8 -> 12 % of a core at 120 Hz. VRAM about 190-225 MB for an app that shares and watches.
  A 35 minute soak was clean.
- **Codecs and sizes** (end-to-end proof, 2026-12-15): H.264, H.265 and AV1 at 60 and 30 fps at 1080p; AV1 30 and H.264 60 at 1440p;
  a live codec change keeps frame generation on; one share to two rooms offers motion data in both (the second room's viewer
  watches normally and is told "Already on for another stream").
- **Switched off, nothing different from before:** with the switch never used, a share of the build with frame generation and one of the
  build before it, same session, both on Vsync: sharer 4 % and viewer 11 % of a core, 60 fps. Same on Mailbox.
- **Loss** (a user-space UDP proxy between the viewer and the relay): at 1 % and at 2 % loss both ways with frame generation on, no freeze,
  real in 59-60/s and out 119-124/s, NACK recovers the video as without it, 0 errors; the hold sometimes jumps from 38 to about 80 ms for a
  window while retransmitted frames arrive late.

## Building

The client needs a C++17 compiler (`framegen/build.rs` compiles the library with the `cc` crate); the SPIR-V is committed
(`third_party/frame-gen-ritz/spv/`, regenerate with `regen-spirv.sh`, which needs `glslangValidator`), so no meson, glslang or Vulkan
SDK is needed, and `libvulkan` is not linked (the estimator loads it at run time). The relay needs no C++ compiler. A makepkg build with
`lto` needs `-ffat-lto-objects` (already in `build.rs`). Packaging and licences: `client/packaging/README.md`. The Windows target builds
(`superdoc/features/windows.md`); `framegen` is an empty library there. Updating the vendored library: `third_party/frame-gen-ritz/README.md`.

## Untested or open

- Real displays other than the headless rig: VRR, 144 / 165 Hz, a pop-out on another monitor, a window that stays hidden for over 30 s.
- A real compositor's present latency (the 1.5-refresh estimate of the delay is calibrated on sway headless).
- NVIDIA and Intel GPUs: only an RDNA3 card (RADV) was used. Software Vulkan is not expected to be fast enough.
- The German texts; the failure reasons "driver not supported", "too small" and "stopped after graphics errors" were never shown in the rig.
- The Windows build runs none of it (`cargo check` passes with `PKG_CONFIG_ALLOW_CROSS=1`).
- Content quality: fast rotation on a small area (the rig's cube) shows visible smearing in generated frames; the user judges this live.

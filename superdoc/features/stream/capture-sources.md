# Capture sources

What a capture can point at (portal pick, gamescope, a window, an idle monitor), what happens when the source resizes or errors, and how those failures are reported.

Part of the Stream Control reference, hub: `superdoc/features/stream-control.md`. The text moved here verbatim from that page: "above", "below" and "this page" in it may point at a section that now lives in a sibling page of this folder (the hub lists them).

## Sharing gamescope directly (2026-11-05, row 142)

**Brief.** The user, with a screenshot of the PipeWire graph (node `gamescope-<name>`, subtitle `gamescope`, output port `capture_1`): "if
this capture is detected, first ask if the user wants to stream his screen or gamescope directly". Native client, Linux only.

**Detection** (`capture::gamescope`, `nodes_in` is the pure part): `pw-dump` (the audio module's parser, `audio::run_pw_dump`), a node with
`media.class == "Video/Source"` whose `node.name` or `media.name` contains "gamescope", ignoring case. Stock gamescope is `gamescope`, the
user's build `gamescope-<name>`; the same-named audio nodes and the webcam (`v4l2_input...`) do not match. *Why a look-up per Share click and
no cached list:* a cached "no gamescope" would hide a game started a minute ago, and `pw-dump` is ~30 ms off the UI thread (2 s timeout,
then "none"), so without gamescope the click reaches the portal as before.

**Flow.** Share main button (`ShareNow`) and menu entry (`StageShare`) both go through `App::stage_share`, which starts the look-up; `poll_staged`
finishes it: none = today's flow, found = `Modal::SharePick` ("Screen" / "Gamescope", plus "OBS Virtual Camera" since row 173, see below). Screen = `SharePicked { node: None }` = the portal picker;
Gamescope = `stage_gamescope_share_with_saved_defaults(node)`: no portal, the main button goes live at once, the menu path opens the Stream
settings modal. The decision is `ui::share_after_probe` (tested).

**Capture.** `CaptureSource::Gamescope(Node)`: `pipewiresrc target-object="<object.serial, else node.name>" do-timestamp=true keepalive-time=.. min-buffers=..`
(the portal's fragment without `fd`/`path`: it connects to the default PipeWire daemon). Same pipeline after the source: the GPU domain
(DMA-BUF, `vapostproc`) with the CPU fallback on a failed start, `SizeWatch`, preview, encoder choice. The share is labelled `Gamescope` on the
wire (any non-`Webcam` label is a screen to every viewer). The xdpw start-up workarounds (`decoupled_source` queue, the 30 ms pause, `repair_portal_start`) also run
because they key on `pipewiresrc`; they are harmless here (the first-buffer wait is at most 200 ms).
*Why keepalive and silence = loss as for the portal:* gamescope repaints when the game does, so a still game sends nothing; the keepalive resend is the
heartbeat, and with it a silent tee means the node is gone.

**The node dies.** `pipewiresrc` reports `stream error: target not found` on the bus (measured, rig): the capture is marked lost and the session's
recovery runs (`CAPTURE_RESTART_DELAYS`: 0, 2, 5, 10, 30 s). The "restore token" of a gamescope capture is
`node:<serial>:<floor>:<node.name>` (`gamescope::Wanted`; the numbers may be empty; the older `node:<name>` still parses), and
`start_capture_restoring` answers it with `start_gamescope_capture`, which runs `pw-dump` again each attempt (the node id changes), never the
portal. A game back within the schedule is picked up (measured: attempt 4 attached to the new node); otherwise the share ends with
`capture lost: the gamescope capture "gamescope" is gone`.

**Several gamescope sessions of one game (row 252, 2026-12-16).** Two sessions have the **same** `node.name` (`gamescope-ritz`) and
`media.name`; only `object.serial` (and `application.process.id`, gamescope's own pid) differ. The picker listed both, but the capture
targeted the name and PipeWire took the first, so the second choice showed the first game. Now the chosen node's `object.serial` is the
`target-object` (a node without a serial falls back to the name), and the token carries it, so a resize restart stays on the chosen session.
*Why a floor:* when the chosen serial is gone, a relaunch of the same game may be adopted (as before), but never a session that was already
running, even one started after the share began: closing game A must not start showing game B (privacy). `object.serial` only grows, so the
session takes the highest serial of any PipeWire object right when the capture is lost (`session.rs` `serial_floor_of`, a `pw-dump` in the
background; a failed one is the highest line possible: nothing is adopted) and writes it into the token (`Wanted::with_floor`); `Wanted::pick`
adopts only a same-named node above it, the oldest of those. Without a floor nothing is adopted. Tokens live only in memory (the recovery
record), none is persisted. Picker rows: when more than one gamescope is listed each reads `<game>` (`Gamescope` alone otherwise), the game being the first
non-wrapper descendant process of gamescope's pid (`/proc/<pid>/task/<pid>/children`, `comm`), else `pid <n>` (a node carrying no process id of its own is looked up through its PipeWire client), else `#<serial>`.

**Measured (rig, 2026-11-05, release).** Real `gamescope --backend headless -W 1280 -H 720 -- vkcube` inside the rig's sway and private PipeWire:
node `gamescope`, capture started in the Gpu domain, viewer decodes 1280x720 30 fps H.264 via `vah264dec`, 6 Mbps. Main button and menu path
both worked, "Screen" went to the portal, killing gamescope mid-share gave the give-up error after 5 attempts and no picker. A fake `pipewiresink`
`Video/Source` (`videotestsrc`, BGRx) behaved the same, including the quick-return recovery. Not measured then: a node that changes size
(the headless gamescope cannot be resized and the fake node did not renegotiate). Measured since (2026-11-19, row 215, nested gamescope): it
does change size, and the in-place swap of row 141 does not survive it; see "A gamescope size change restarts the capture" below.

**Why** (the user's wording above): ask first rather than guess, because a gamescope node exists whenever a game session runs, even while the user
means to share the desktop.


### A gamescope size change restarts the capture (2026-11-19, row 215)

**Brief.** The user: "Checkout why gamescope direct shares keep freezing on size changes. I would honestly be fine, if we always stream at the
nested resolution of gamescope and just scale the image accordingly. But handling resolution changes should be robust and a non-issue. Right now it
usually just breaks". (The "one fixed encode size + scaling" variant was NOT built: it cannot help, the stall below is upstream of any scaler.)

**What was measured** (nested gamescope 3.17, `--backend wayland` in the rig's sway, PipeWire 1.6, software x264 on both clients):
- The stream size is gamescope's OUTPUT size, not the game's nested `-w/-h`: resizing gamescope's window and toggling fullscreen change it.
  A game changing its own resolution should not (source reading only, not tested).
- After the renegotiation gamescope gives about 1 s of buffers and then stalls upstream of the consumer (`pipewire: warning: out of buffers`, the
  node still `running`, the link `active`, no error). A bare `pipewiresrc ! identity ! fakesink` stalls too: about 12 % of resizes with a moving
  picture, every one with a still picture. It ends only at the next size change or when the consumer reconnects.
- `keepalive-time` hides it: the held buffer is resent at 60/s with one PTS, so `SOURCE_GAP_LOST` never fires and `poll_resize` saw the source "alive"
  at settle time. The swap then failed (`encode branch produced no IDR within 5s`); the viewer stayed frozen 6-24 s on a resize, until the next
  change or the watchdog.
- A FRESH `pipewiresrc` connection after a resize negotiated the new size and delivered 14 of 14 times.
- Pinning a size in the consumer's caps does NOT work and must never be tried behind the gamescope `pipewiresrc`: the first resize gives `stream
  error: no more input formats` + EOS and once killed gamescope's PipeWire thread for good (node gone until gamescope restarts). gamescope only
  scales into a size for consumers that set its own `SPA_FORMAT_VIDEO_requested_size`, which stock `pipewiresrc` cannot.
- A fresh consumer on a STILL gamescope picture gets no frame until gamescope repaints, and gamescope only renegotiates when it pushes a frame.

**What changed.**
- `capture.rs:CaptureSource::restarts_on_resize` (a `Kind::Gamescope` node; not the OBS camera, the portal or the test source) is stored in
  `CaptureHandle::restart_on_resize`; `CaptureHandle::poll_resize` then marks the capture lost with `SOURCE_RESIZED_TEXT` the moment the size has settled
  and returns no swap. The session's existing restart does the rest (position 0, no backoff for a restart that comes out at another size,
  `finish_recovery` re-adds the destinations at the new shape). No new state machine. *Why:* the renegotiated stream is not trustworthy, a fresh
  connection is, so the reliable way out is the restart the portal already uses.
- The settle for such a source is `GAMESCOPE_RESIZE_SETTLE_MS` (1.5 s, `SizeWatch::settle`) instead of 600 ms. *Why:* a reconnect that is followed
  within about half a second by another size change gets a buffer smaller than its caps from gamescope and the conversion reads past the end of the
  shared memory: SIGBUS in a `queue:src` thread (core dump: the `orcexec` code reading `/dev/shm/gamescope-pw-...`, mapped larger than the file).
  With the 600 ms settle that killed the client in 4 of about 10 runs with sizes changing 0.2-1.5 s apart (about 1 per 70 restarts); with 1.5 s,
  none in about 270 changes (5 bursts, 2 seeded stresses, 22 singles). The stock swap path never crashed in about 90 bursty changes (it froze 12-23 s instead). Not a cure for the gamescope
  bug (a size change landing right after ANY consumer's connect), only keeps our reconnects out of bursts.
- `CaptureHandle::expect_frames` does nothing for such a source: no `FIRST_FRAME_LOST` (20 s). *Why:* see "A still picture" below.

**A still picture.** Before this change, a restart on a still gamescope picture produced no frame, `FIRST_FRAME_LOST` declared the restarted capture
lost every 20 s, and the restart schedule climbed (positions 0..3 in 95 s, `CAPTURE_RESTART_DELAYS` has 5 slots) towards the give-up that ends the
share. Now the restarted capture stays connected, the destination waits (`the capture source has produced no frame in 3.0s: an idle monitor only
delivers a frame once something on it changes; waiting rather than failing`, as for the portal's idle monitor) and shows the picture at the next
repaint. The restart itself takes about 5 s on a still picture (it waits for a first buffer), and the viewer keeps the last picture, at the old
aspect, until gamescope repaints. A share STARTED on a still picture already stayed on air (the first capture is exempt, and gamescope pushes a frame at
the first connect); it ran 95 s with no restart.

**Measured** (rig, software encoder on both clients, release, `client/scripts/hs-gamescope.sh`; "freeze" = longest run of an unchanged picture in
the viewer tile, sampled about 8 times a second):

| scenario | result |
|---|---|
| before, one resize (stock swap) | 6.2 s, 8.1 s (scout: 7.5-24 s), then the watchdog; bursts 12-23 s, one `share error` |
| after, 22 single changes 3-8 s apart (16:9, 4:3, 800x600, 640x480, fullscreen on/off) | every one recovered, typical 1.4-2.4 s, worst 4.1 s (a change 3 s after the previous restart); live, viewer aspect right |
| after, bursts of 5-8 changes 0.2-1.5 s apart (20, 26, 38 changes) | live at the final size and aspect every time; 3.9-5.3 s longest freeze, about 3.5 s after the last change of a burst |
| after, 180 s seeded stress (48 changes, 16:9, 4:3, tiny, wide, fullscreen) | live at the end, no `share error`, no give-up; longest freeze 3.2 s |
| after, still picture, resize then 95 s still then repaint | on air the whole time, no restart storm, the new picture shows after the repaint at the right aspect |
| after, share started on a still picture | on air 95 s, repaint shows |
| portal path, one output mode change (software) | unchanged, 1.3 s (the row 141 table says about 1.5 s) |

Why 3.5 s after the last change of a burst and not 2 s: the settle (1.5 s) plus the restart (0.5 s) plus the first picture of a fresh encode
branch (1-1.5 s, longer at big sizes); the portal needs no settle of that length because it never crashes there.

**Rerun:** `client/scripts/hs-gamescope.sh run single|burst|stress|still|startstill ...` (usage in the script and `client/scripts/README.md`): starts its own
nested gamescope in the rig, shares it (`SHARE_PICK=gamescope`), changes its size, prints one `RESULT` line, stops only its own PIDs. Software
encoding only (`CLIENT_ENV_1/2="LIBVA_DRIVERS_PATH=/nonexistent SSS_CAPTURE_PATH=system"`). Unit test:
`session::ui_ops_tests::a_resized_gamescope_source_is_restarted_not_swapped`.

**Not verified (as of row 215; settled by the 2026-11-30 section above).** The GPU / DMA-BUF domain (not run through a resize, by the safety rule: the restart on a VA encoder is the same path that faulted
in row 148; the SIGBUS above was seen in the System domain only); the user's own gamescope build (`gamescope-<name>`); a game changing its own
resolution; a size change landing right after a connect still crashes the client with some (now small) probability, it is a gamescope buffer bug
that every consumer shares.

### The gamescope read is guarded against SIGBUS (2026-11-30, rows 224 and 225)

**Brief.** A real crash (release build, GPU domain, AV1 via VA): leaving and re-entering fullscreen in a game killed the client with SIGBUS, no
log line after the restart began. Core dump: `memcpy` <- `gst_video_frame_copy` <- `libgstva` (vapostproc copying its input into a VA surface),
thread `portal_queue:src`. Reproduced on purpose on 2026-11-30 (user-approved VA run, `GS_ALLOW_VA=1 hs-gamescope.sh run toggle`): same stack,
at the third fullscreen change, with the 1.5 s restart floor below already active.

**Root cause.**
- Gamescope hands out **memfd buffers (system memory), never DMA-BUF**: with a VA `vapostproc` downstream, `pipewiresrc` negotiates plain
  `video/x-raw, format=NV12` (static probe, nested gamescope; the sharer log of the VA run shows the same `GPU stage input caps`, no `memory:DMABuf`),
  and a forced `video/x-raw(memory:DMABuf)[,format=DMA_DRM[,drm-format=..]]` fails with `No supported formats found` / `no more input formats`
  (and such a failed negotiation kills gamescope's PipeWire thread until gamescope restarts). So the "GPU domain" for a gamescope node still
  CPU-copies each frame (`vapostproc` maps the memfd, copies it into a VA surface). Not measurable against the user's own gamescope build, but the
  user's core dump has the same CPU copy in its stack.
- The mapping `gst_fd_memory` makes is as large as the memory claims (`maxsize`). When gamescope resizes it truncates or reallocates the memfd: a
  buffer can be smaller than its caps (the "wrong format" warning, `gst_video_frame_map` fails) or its file shorter than the claimed memory
  (map succeeds, the copy touches pages past EOF: BUS_ADRERR). SIGBUS is a signal, not a GStreamer error, so nothing can report it.
- Any CPU reader at any size change is exposed, not only a reconnect inside a burst: the VA run restarted cleanly 1.5 s after the error and still
  died at the next change. Row 215's 1-in-70 System-domain SIGBUS is the same bug.

**Fix.** `capture::guard_gamescope_buffers`, both domains, direct gamescope nodes only (`CaptureSource::restarts_on_resize`): a pad probe on the
gamescope `pipewiresrc`'s src pad checks every buffer with `gamescope_buffer_problem` (pure, unit tested): buffer size >= the negotiated caps' frame
size, and for each fd-backed memory `fstat(fd).st_size >= maxsize` (`gst_fd_memory_get_fd` from libgstallocators, already linked by gstreamer-video).
A buffer that fails is dropped (never read) and one warning is logged per episode (`capture: dropping a buffer ... from the gamescope source (not
read, would be SIGBUS)`); the silence that follows is the existing resize / loss handling's cue to restart.
*Why a probe and not DMA-BUF caps:* gamescope will not negotiate DMA-BUF (above), and the GPU domain's SHM read is then the unsafe part, so the
bad buffer is stopped before it. *Why not `pipewiresrc always-copy`:* the copy would run in the source's own thread and fault there instead.
*Known gap:* check-then-read race, gamescope can truncate between our `fstat` and the copy (microseconds instead of a buffer's whole life); a
race-free read would need our own SIGBUS handling or a DMA-BUF path, neither exists. Unit test: `capture::tests::gamescope_buffers_that_would_fault_are_rejected`.

**Installed when the pipeline is built, before any state change** (`build_pipeline_from_description`, recognised by `GAMESCOPE_SOURCE_PREFIX`).
*Why:* the first version installed it after the start returned, and the VA run still died with the same stack: a restarted pipeline that had not
finished starting (no `capture started` line yet) was already pushing gamescope's buffers into `vapostproc` when the next size change came.
**Verified on VA (2026-11-30, `GS_ALLOW_VA=1 hs-gamescope.sh run toggle 3`):** without the guard, and with the late guard, SIGBUS at the third
change (2 of 2 runs); with the guard installed at build, PASS, no core dump, share live, and the log shows `dropping a buffer whose shared
memory is smaller than it claims` at that third change (126 buffers dropped over the run). So the file-shorter-than-claimed case is the one that
crashed. One run each; the race below was not seen.

**The restart floor (row 224) stays.** `session::restart_floor`: a gamescope capture lost on an error (not `SOURCE_RESIZED_TEXT`) waits at least
`capture::GAMESCOPE_ERROR_RESTART_MIN` (1.5 s) before the first restart attempt; `begin_recovery` logs `restart scheduled in N ms (gamescope floor M ms[,
raised the delay])`. Harmless, shown working in the VA run (`restart scheduled in 1500 ms ... raised the delay`), keeps the reconnect out of a burst;
by itself it did not stop the crash.

**Measured (rig, software encoder on both clients).** `run toggle 5` (10 changes) and `run burst 4 7` (23 changes): share live, no core dump, viewer
follows the final size; the guard dropped a buffer smaller than the negotiated frame 3 times in these 33 changes (one warning each), every one a
read that would have gone past a short buffer. Not measured: the guard on the VA path (final VA run by the lead), the user's own gamescope build.

## The OBS virtual camera as a share source (2026-11-10, row 173)

**Brief.** The user: "When sharing a screen, like gamescope, it should be able to detect the OBS virtual camera." Native client, Linux only.

**Detection** (`capture::gamescope::obs_cameras_in`, pure; `find_all` feeds it `webcam::list_cameras()`): a camera whose name contains
"OBS Virtual Camera", ignoring case, in its biggest mode. The Share click's probe (`gamescope_probe`) now returns every gamescope node and OBS
camera; any hit raises `Modal::SharePick`, which shows "Screen" plus one button per hit (`share_pick.node<i>` in the dump). `gamescope::Node` has a
`Kind` (`Gamescope`, `ObsCamera`) and, for the camera, the webcam `Spec`. Listing the cameras opens each device, so it runs off the UI thread with a 3 s timeout
beside the `pw-dump` look-up.

Why `list_cameras` shows hidden providers (`set_show_all_devices(true)`): PipeWire's device provider hides GStreamer's v4l2 one, and PipeWire
makes no node for a v4l2loopback device that was output-only when WirePlumber enumerated it, so OBS Virtual Camera (e.g. 5760x1080 YUY2 @ 120) only
exists in the v4l2 provider. A real webcam then appears in both; PipeWire's entry sorts first and the per-path dedupe keeps it. The `videorate`
downstream of the tee drops the 120 fps to the share's rate.

**Capture.** `CaptureSource::Gamescope(Node)` with `Kind::ObsCamera` launches `webcam::source_fragment(spec)` (`v4l2src`, pinned to the mode)
into the ordinary System-domain pipeline (`videoconvert` takes any raw format). The share is **not** a webcam: label `OBS Virtual Camera`
(`gamescope::OBS_LABEL`, no `Webcam` prefix), so every viewer shows it as a screen. Restart token `obs:OBS Virtual Camera` (`Kind::from_token`):
the card name, not the `/dev/videoN` number, which can change; `start_gamescope_capture(kind, name)` looks the camera up again. Always the CPU
domain (GPU is for real gamescope only).

**Why not PipeWire like gamescope.** First tried as a `Video/Source` node, then checked on the user's machine: WirePlumber enumerates a v4l2loopback
device while it is still output-only (before OBS writes), so PipeWire has only a `Video/Device` for it and never creates the source node. The
device only reports Video Capture once OBS writes, which is what `list_cameras` needs (so: "OBS camera started" is the detection condition). Its mode
is OBS's canvas (e.g. YUYV 5760x1080), arbitrary.

**Verified** (rig, release): `SSS_FAKE_CAMERA=1 SSS_FAKE_CAMERA_NAME=OBS_Virtual_Camera` (a rig seam; underscores read as spaces) lists the fake
ball camera under that name; the modal offered Screen + "OBS Virtual Camera", the pick staged "OBS Virtual Camera 1280x720", the viewer showed
"client-1 - OBS Virtual Camera" at 30 fps with the ball. **Not verified:** a real v4l2loopback device (needs root to load the module); the real `v4l2src`
negotiation of a wide YUYV canvas.

---

## The source changes size: a window resized, a mode change, a game changing resolution (2026-11-05, row 141)

**Brief.** While a share is live the source can change size. Before this, nothing noticed: `source_caps()` cached the first size for
good and the only way out was the dead-source route below, which waited for the silence watchdog (3 s without an encoded frame, 2 s
more) and then restarted: about 6 s frozen.

**Measured in the rig (stock xdpw 0.8.4, `swaymsg output HEADLESS-1 resolution ...`, `client/scripts/hs-resize.sh`).** The portal
cannot follow a size change in place. Three outcomes were seen, run to run, at every codec: (a) `xdpw.log` `ext: frame capture failed:
buffer constraint mismatch`, then `out of buffers` / `unable to export buffer` for ever; `pipewiresrc` renegotiates and pushes the new
size as a caps event, but delivers 0 fresh buffers (a bare `pipewiresrc ! queue ! fakesink` probe does the same, so it is not our
pipeline); (b) the same without any caps event; (c) the node is destroyed (`stream error: target not found`). A burst of 16 buffers
sometimes arrives seconds later and nothing after it. So an in-place fix (rewriting caps, swapping branches) cannot help against this
portal, and the restart (new portal session, restore token, ~0.5 s) stays the answer for it. Window capture was not testable: the rig's
xdpw shares outputs only (`chooser_type=none`).

**What changed.**
- `SizeWatch` (a probe on the tee's sink pad, `capture.rs`): the live frame size from the caps events, when it last changed, buffers
  since, and the newest buffer's time. `source_caps()` stays the size the destinations were built for (the basis `rescale_for_new_source`
  and `edited_params` work from); the live size is separate.
- `CaptureHandle::poll_resize` (called per frame from `AppState::poll_capture_recovery_at`, step 0):
  1. the size must stay put for `RESIZE_SETTLE` (600 ms; a direct gamescope source uses 1.5 s, `GAMESCOPE_RESIZE_SETTLE_MS`, see the row-215 block above), so a drag with many sizes per second acts once;
  2. settled and **fresh** buffers arrived (`RESIZE_ALIVE_FRAMES` = 3 distinct `GstBuffer`s, because `pipewiresrc`'s keepalive resends the
     held buffer and must not read as alive): every destination gets `rescale_for_new_source(params, old, new)` through
     `change_destination`, the ordinary tier-2 branch swap (build alongside, first IDR, flip). The new size becomes `source_caps()`.
     Viewers keep the stream id; the decoder reconfigures on the new parameter sets and the stage re-lays out from the decoded size
     (the relay's announced `width`/`height` are not updated, nothing reads them once a frame decoded);
  3. settled and no fresh buffer: the capture is marked lost at once (`SOURCE_RESIZED_TEXT`) and the session restarts it, instead of
     waiting for the 5 s watchdog;
  4. no buffer at the tee for `SOURCE_GAP_LOST` (2 s) on a keepalive source: lost too, for outcome (b), which has no caps event.
  The pumps' watchdog holds off `SourceDead` while the size is still changing (`CaptureErrors::size.resizing`).
- `finish_recovery`: a restart that comes out at another size does not walk the restart backoff (`recovery_history`). A drag with a portal
  that cannot follow it restarts once per settled size, each time at position 0 (before: +2 s, +5 s, ... after the second resize).
- `rescale_for_new_source` moved to `capture::destination` (re-exported by `session`); the per-mille share is rounded and 99.5 % counts as
  the whole source (truncation drifted 1920x1080 to 1916x1076 over three restarts).

**Why:** a branch has fixed encode caps; scaling into them keeps the stream alive but distorts the aspect, and an encoder cannot take new
parameters mid-stream, so the branch swap is the one honest way to a new size. It is debounced because every swap is an encoder build.
The restart is kept, not replaced, because the measured portal needs it.

**Measured (rig, release, 60 fps, stock xdpw, viewer = client 2):**

| Scenario | Before | After |
| --- | --- | --- |
| one mode change 1920x1080 -> 1280x720, H.264 / H.265 | source declared lost 5.7 s later, ~6.3 s frozen | lost 1.1 s after the change, recovered 0.5 s later: ~1.6 s, viewer at the new size and aspect |
| burst of 14 sizes in 1.2 s, ending 1600x900 | (not run; schedule +2 s, +5 s each) | one or two restarts at position 0, picture back ~2.7-3 s after the first change, correct size |
| size change with no caps event (outcome b) | ~5.7 s | 2 s gap rule + 0.5 s restart: ~2.6 s |
| live source that survives (test source 1280x720 -> five sizes in 500 ms -> 640x480) | not handled | one swap, viewer decodes 640x480, no gap over 3 s (`end_to_end_test::a_source_that_changes_size_keeps_the_viewer_decoding_at_the_new_aspect`) |

**Known ceilings (`ponytail:` in code).** A destination whose swap is already in flight when the size settles answers `Err` and keeps
the old size until the next change. The 2 s gap rule restarts a capture that stalls 2 s for any reason (the watchdog's 5 s before).
One H.265 run hit `ring vcn_unified_1 timeout` (only that ring was reset, `Ring reset succeeded`, the client process died with `amdgpu: The
CS has cancelled because the context is lost`): the encoder was busy while the old capture was torn down. Not reproduced in two more runs.

**For a direct `pipewiresrc` of a `Video/Source` node (gamescope, row 142):** `SizeWatch` hangs on the tee and works unchanged for any
source, but such a node does NOT take path 2 (swap): it renegotiates, gives about a second of buffers and then stalls upstream, with the
keepalive resending the held buffer so it looks alive. It takes the restart, at once when its size settles (row 215, the section above:
`CaptureSource::restarts_on_resize`). The original assumption here ("renegotiates in place, so it swaps") was wrong, measured.

### Resize recovery verified on software, one silent share death fixed, VA still faults on a gentle window resize (2026-11-07, row 148)

**Why this was done.** The user: "Frequent resolution changes (for example, when sharing a window), kills the screenshare (stalls). Make the
recovery reliable. Right now it sometimes trips out and just stalls forever", then "Push and test it (crashes shouldnt happen anymore)".
The code under test is the row-148 WIP: `poll_resize` reshape retries (`RESHAPE_RETRY`/`RESHAPE_TRIES`), `FIRST_FRAME_LOST`,
`Watchdog` (rebuild, restart the capture, fail; 20 s per step, `WATCHDOG_AFTER`), `RESTART_ATTEMPT_MAX`, `MIN_ENCODE_DIM` = 144
(`clamp_to_source` raises each axis to 144, so a sliver window is stretched on that axis only; the VA encoders refuse to link below 128/144).

**What was exercised.** Real window share: `HS_PATTERN=window` puts a floating `vkcube` window on the captured output, xdpw 0.8.4 picks it
with `chooser_type=dmenu` (`grep -m1 '^Window: vkcube'`), the sharer runs with `SSS_PORTAL_SOURCES=window` (test knob in
`portal_source_types`; since row 226 the product has the Settings > Interface > Window sharing toggle for the same thing, see "Window sharing toggle" below), `hs-resize.sh winstress|ostress` resize it with `swaymsg resize`. Also the output
mode change (`hs-resize.sh ostress` without `RESIZE_TARGET=win`). Software = `LIBVA_DRIVERS_PATH=/nonexistent SSS_CAPTURE_PATH=system` in
`CLIENT_ENV_1` and `_2` (the log then says `VAAPI encoder element 'vah264enc' is not available`, `capture started in the System domain`, the
viewer `H.264 decoding via avdec_h264 (software)`).

**Finding 1: stock xdpw never follows a resize in place, for a window too.** Every settled window size ends in `the capture source delivers
nothing since it changed size`, a portal restart (about 0.5 s, up to 3 s when the start-up flap repair runs) and a fresh branch. So against this
portal the `poll_resize` branch-swap path (the in-place one) is almost never taken; the restart path carries the load. The swap path is
covered by `end_to_end_test::a_window_resized_at_random_keeps_streaming` (test source, software, 40 s: 69 sizes, 13 swap rounds, longest gap
2.0 s, final aspect right). Run: `E2E_FORCE_BACKEND=software SSS_STRESS_SECS=40 SSSHARE_SERVER_BIN=... cargo test -p simple-screensharing-client
--lib --release -- --ignored a_window_resized_at_random --nocapture`.

**Finding 2 (bug, fixed): a destination that failed to come up during a restart ended the share silently.** A restart re-adds the
destinations on the new capture (`finish_recovery`), the bring-up takes up to 5 s (`no IDR within 5s`), and a window dragged again meanwhile
kills the new source under it. `poll_pending_destinations` treated that `Err` as the user's problem: `forget_destination`, a toast, and a
capture that "recovered" with zero destinations (UI `Not sharing`, portal session left running, nothing ever retried). Two orderings were
caught in 120 s window stresses (seeds 11 and 21, each one in about three runs): the error arrives while the recovery runs (fixed: the
destination stays in the capture, `finish_recovery` re-adds it, log `failed to come up while its capture is being restarted`), and it arrives
0.5 s before the 2 s silence rule notices the dead source (fixed: a destination added by a restart carries `PendingDestination::from_recovery`,
its failure calls `CaptureHandle::declare_lost`, the next restart re-adds it, log `restarting the capture again`; the restart schedule
bounds the loop and ends in a visible failure). Without a restart and without `from_recovery` the old behaviour stands (the user's own
Go live failing is still an error). Test: `session::ui_ops_tests::a_destination_that_fails_during_a_capture_restart_is_kept_for_the_restart`
(the first ordering; the second needs a real capture and is covered by the stress runs).

**Software stress results (x264, rig, release, 30 fps, viewer = client 2; viewer evidence = hash of the viewer tile's pixels every 0.2 s and
the tile aspect from `SSS_UI_DUMP`):**

| Run | Sizes | Longest frozen picture | End state |
| --- | --- | --- | --- |
| output mode changes, one at a time (1280x720, 640x360, 1920x1080) | 3 | 1.5 s | live |
| output, 180 changes in 90 s down to 40x30, bursts of 6 at 80-160 ms | 180 | 3.7 s | live at 1280x720 (`Decoded 30 fps, 0 dropped`) |
| window, `winstress` 90 s seed 5 (40x30 up to 1800x1000, bursts of 3-8 every 60-250 ms) | 159 | 4.8 s | live, aspect of 1000x600 |
| window, 120 s seed 11, before the fix | 185 | **61.9 s and never ended**: share gone (finding 2) | `Not sharing` |
| window, 120 s seeds 21 (before fix: 76.5 s, never ended; after: 7.3 s), 11 and 33 (after) | 219 / 204 / 195 | 7.6 s / 7.3 s / 10.1 s | live every time |

The longest freezes sit inside bursts (each settled size is a restart); after the last change every run showed a moving picture again within
about 2 s, no `StartFailed`, no watchdog step (`watchdog 1/3` never logged: the faster paths always won), no `share error`.

**Finding 3: VA, window share, gentle sizes: the GPU faulted on the second change (HARD STOP, run ended).** Stage B (VA encoder `vah264enc`
60 fps, `vapostproc` GPU capture, viewer `vah264dec`, window sizes >= 640x360, one change every 3-6 s): the 4th change (858x977, 3.5 s after the
previous one) was followed within 1.5 s by `amdgpu: [mmhub] page fault (src_id:0 ring:56 vmid:15 pasid:1402) ... in page starting at address
0x0000000000000000 from client 18 ... Faulty UTCL2 client ID: VCN0` in the sharer's encoder thread (`simple-scr:cs0`), then `ring vcn_unified_0
timeout`, `Starting vcn_unified_0 ring reset`, `Ring vcn_unified_0 reset succeeded` (no full GPU reset this time). The client log shows what
ran: the previous restart's VA branch torn down (`capture pipeline did not reach EOS within 1s; forcing it to Null anyway`) while the next
restart built a new VA encoder; two such restarts 2.1 s apart. Stages B and C were stopped there and nothing more ran on the GPU.
So even sizes of 640x360 and up at one change per 3 s are not safe on this machine's VA encoder when each change is a capture restart
(the only kind this portal gives). Untested: whether `MIN_ENCODE_DIM` matters (the fault came at a normal size), whether the odd height 977
is the trigger (the clamp does not round to even), and whether slower changes or a longer EOS wait avoid it. Candidate fixes (not done, they
need GPU runs that this machine cannot take safely): wait for the old pipeline's real EOS or Null before building the next VA encoder, and
space restarts further apart.

---

## Cancelling the screen picker is silent (2026-10-14)

Dismissing the portal's picker (Esc, Cancel, or the picker being killed) used to surface
as `screencast portal 'Start' request failed: ... Invalid session`. Measured against the
real `xdg-desktop-portal-wlr-patched` + `wlr-share-picker`: the `Start` call itself fails,
~1 s after the dismissal, with `org.freedesktop.DBus.Error.AccessDenied: Invalid session`
(not a `Response` code). `capture::is_portal_user_cancel` classifies that, plus the
standard `ResponseError::Cancelled` and `PortalError::Cancelled`, as a dismissal;
everything else (`Failed`, `NotFound`, any other D-Bus error, missing portal) is still a
real failure. A dismissal becomes `capture::PickerCancelled` (find it with
`is_picker_cancelled`), which `session` turns into `SHARE_START_CANCELLED`: the capture is
removed and `share_error` stays empty.

---

## Idle monitors: a capture can go without a first frame (2026-10-14)

**Symptom:** sharing an idle monitor (nothing repainting) through the real portal ended
with `VAAPI encode branch ... produced no IDR (... within 5s); retrying on software`, then
`encode branch did not drain to EOS within 5s; removing it anyway`, and the share vanished.
A monitor that repaints worked.

**Root cause (measured, not inferred):** `xdg-desktop-portal-wlr` captures with
`wlr-screencopy`'s `copy_with_damage`, and the compositor only answers when the output
commits a new frame. On a monitor where nothing repaints it doesn't answer even the
*first* request, so `pipewiresrc` never receives a buffer. `GST_DEBUG=pipewiresrc:6` on
idle output: stream reaches `streaming`, two buffers allocated, then `popped buffer (nil)`
forever; 0.0 fps at the tee for 20 s. One pointer movement onto the monitor produced a
frame, and from then on `keepalive-time` held ~29 fps with the pointer gone, for as long
as it was watched (60 s). So `keepalive-time` is correct but can only *repeat* a buffer it
already has — it cannot supply the first one. (Side effect seen in the same trace: with
`keepalive-time` set and no buffer ever received, `pipewiresrc` spins on a nil pop instead
of sleeping — ~500k log lines/s at `pipewiresrc:6`. Not fixable from here.)

**What the old code did with that:** built the first destination's encode branch against a
silent tee, burned the hardware encoder's 5 s IDR deadline, burned another 5 s on the
software retry, and reported the *encoder* as the failure. The drain-to-EOS warning was a
second bug: `remove_branch` injected its EOS from a `BLOCK_DOWNSTREAM` probe that only fires
when a buffer is pushed, so on a silent source every removal waited out its full 5 s.

**The fix:**

- `branch::wait_for_source_frame` — before any branch is built, wait for the `tee` to see a
  buffer (a one-shot `BUFFER` probe on its sink pad). `branch::add_branch_live_waiting`
  takes a `SourceWait`: `Indefinite` for a destination's first branch and for
  `rebuild_after_source_restart` (idle is a normal state there, and a stalled destination's
  viewers are fed the cached IDR meanwhile); `Bounded(SOURCE_FRAME_TIMEOUT)` for tier-2
  swaps (`add_branch_live`), where the old branch is still running and a dead source should
  fail back to it. The wait ends with an error if the pipeline goes to `Null`, so a stopped
  capture never leaves a task parked. The encoder's 5 s IDR deadline now only ever measures
  the encoder.
- `remove_branch` also installs an `IDLE` probe, so EOS is injected even when no buffer is
  in flight.
- `CaptureHandle::awaiting_first_frame` / `AppState::capture_awaiting_first_frame` expose
  "this capture has never produced a frame" so a UI can say *why* a destination is still
  `Starting` ("waiting for the shared screen to change"). Rendered by `ui/share.rs` (`awaiting_first_frame`, `waiting_hint`) and `ui/stream_settings.rs`.
- `session::poll_pending_destinations` no longer raises `share_error` for a destination
  whose capture/destination the user already stopped, and stops (instead of adopting) a
  destination that finishes coming up after it was cancelled. Both windows used to be ~5 s
  and are now unbounded on an idle monitor.

**What the user sees:** sharing an idle monitor does not fail. The destination stays
`Starting` until anything on that monitor changes (pointer onto it, a window, a clock),
then comes up in ~0.2 s. Verified for real: waited 7.2 s, nudge at 7.0 s, viewer's first
frame 185 ms after subscribing, 24.5–28.4 media fps over the next 60 s untouched
(`capture::tests::real_portal_idle_monitor_share_reaches_a_viewer_and_stays_alive`).

`Why not get the first frame some other way:` it needs a compositor repaint, which a
client can't ask for through the portal. A one-shot `wlr-screencopy` `copy` (no damage)
would return immediately but bypasses the portal's consent flow; a tiny layer-shell surface
on the captured output would force a commit but is invasive. Both are options if "starts
only after the first repaint" turns out not to be good enough in practice.

### Silence watchdog (the stall protocol's other entry)

Until now only a *deliberate* source restart ever entered `Stalled`. A source that simply
went quiet left the viewer with nothing. `DestinationRuntime::stall_if_silent` (driven by
the pump's 500 ms ticker; threshold `destination::silence_threshold`, ≥3 s) now moves a
`Live`, un-paused destination to `Stalled(SourceLost)` after that much silence, so the
cached-IDR keepalive starts; the first frame back also forces an IDR (a delta can't end a
stall). With `keepalive-time` a healthy static screen never trips it. The silence clock is
restarted on resume-from-pause and after a swap so those gaps don't count.

---

## Capture source errors lead the share error (2026-10-15, #76)

**Symptom (a user's AppImage build on a Hyprland desktop):** `Share error: failed to bring up the encode branch
for stream 0: software fallback encode branch produced no IDR either`, while the terminal
had the real cause: `capture pipeline error from .../GstPipeWireSrc:pipewiresrcN: stream
error: unhandled format`. The root cause of *that* error is packaging, see
`client/packaging/README.md` "the bundled `pipewiresrc` is a patched build".

**Why the message was wrong:** a source that dies right after its first frame(s) leaves the
encode branch without input, and `branch::add_branch_live_waiting` can only observe "no IDR
within 5 s" (twice: hardware, then the software retry). The capture pipeline's bus error was
consumed by `capture_loop` and only logged, so the user-facing error blamed the encoder.

**Fix (smallest one):** `capture_loop` now also records the *first* bus error in the
capture's `CaptureErrors` (`CaptureHandle::capture_errors`, shared with the loop through an
`Arc<Mutex<Option<String>>>`; later errors are consequences, so they are dropped).
`spawn_destination` passes a failed bring-up through `blame_the_source`: with a recorded
error the result reads `screen capture failed: pipewiresrc17: stream error: unhandled
format: failed to bring up the encode branch for stream 0: software fallback encode branch
produced no IDR either: encode branch produced no IDR within 5s` (the encoder's own chain
stays at the end for diagnosis); without one it is unchanged. Covered by
`capture::tests::a_source_error_on_the_bus_is_blamed_when_the_branch_fails`.

`Why post-hoc and not cancel the wait on a source error:` `add_branch_live_waiting` may be
mid-way through building a branch; dropping its future there could leave an orphan branch
on the tee (its failure arms do the cleanup explicitly). The 5 s IDR deadline bounds the
delay.

**Known gap:** a source that errors *before its very first frame* never reaches the IDR
stage: `wait_for_source_frame(Indefinite)` keeps waiting (the destination stays `Starting`)
and the recorded error is not surfaced until something fails. A source that dies that early
is normally caught by `start_pipeline_bounded` (its bus poll), so it has not been seen.

## Window sharing toggle (2026-12-12, row 226)

Settings > Interface > **Window sharing** ("Offer windows in the share picker", `AppSettings::offer_window_sharing`, default off,
`UiAction::SetOfferWindowSharing`). `capture::portal_source_types` asks the portal for monitors always, plus windows when the setting is on
**or** `SSS_PORTAL_SOURCES` contains `window` (the old test knob still works). The setting is read from `settings.toml` at each portal request,
so it applies to the next share with no restart and flipping it never touches a running share (a restore token only matters for the next picker).
Whether the picker then lists windows is up to the portal backend.

Why: user request 2026-12-12; MangoWC (xdg-desktop-portal-wlr) users want to share a single window. Off by default because a window resize
restarts the share (see "Resize recovery verified" above) and that is the open row-148 problem.

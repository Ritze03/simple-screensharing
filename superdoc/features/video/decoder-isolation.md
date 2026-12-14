# Decoder isolation: VA decoders in a helper process (row 229, 2026-12-14)

On Linux every hardware video decoder (`vah264dec` / `vah265dec` / `vaav1dec`) of the native viewer runs in a
**helper process**: the same binary started with `--decode-helper` (`client/src/decode/helper.rs`). When the driver
kills the helper, the app lives on: that stream is rebuilt on the software decoder (`avdec_h264` / `avdec_h265` /
`av1dec`), the codec decodes in software for the rest of the session, and a toast says so. The encoder side is
`features/stream/encoder-isolation.md` (row 228); this page is its decoder twin.

## Why

After a VCN ring reset Mesa's amdgpu `cs0` thread calls `abort()` for the context that ran the hung job (the guilty
context). That context can be a decoder's as well as an encoder's: the kernel does not care which VA user hung the ring.
A second user's report (Navi31, Mesa 26.2.8, a build before row 228) shows several `ring vcn_unified_0 timeout` + `reset
succeeded` lines and the app dumping core 2 s after the last one, while two other timeouts on another day did not kill
the app: whichever context was guilty died, and nobody knows whether it was an encoder or the decoder
(`testing/gpu-safety-incidents.md`). Nothing in-process can catch the abort (see encoder-isolation "Why"), so the decoders
got the same process boundary.

## Shape

```text
parent decoder thread --stdin pipe: records (config, access units)--> helper: appsrc ! parse ! va*dec ! video/x-raw,NV12 ! appsink
parent reader thread  <--stdout SOCK_SEQPACKET: ready, caps, taken, frame records + memfds-- helper
```

- **Same elements and caps** as the in-process hardware pipeline (`video.rs` `chain`, passed in `helper::Config`).
- **Decoded frames cross in shared memory.** The helper owns 6 memfd slots; it copies each frame's Y and UV planes into a
  free slot and sends the slot number with the layout (strides, plane sizes, crop rectangle, PTS); the memfd itself goes
  along (`SCM_RIGHTS`) the first time and when a bigger frame needs a bigger slot. The parent maps it and wraps it in a
  `GstBuffer` with a `GstVideoMeta` (+ `GstVideoCropMeta`), so `DecodedFrame` and the renderer are unchanged
  (`video.rs` `publish_decoded` serves both paths). A slot's first page holds an atomic state word: the parent frees it
  when the last reference to that frame drops, no message. No free slot = the helper drops that frame (logged).
- **Backpressure** (`APPSRC_MAX_QUEUED`): the helper reports how many access units have left its `appsrc` (a pad probe,
  record `T`); `DecodeHelper::queued` = sent - taken, so the parent's backlog and `trim_backlog` work as before.
- **Access units go through a writer thread** with a 16-deep queue: the decoder thread never blocks on the pipe. A full
  queue (helper stuck) drops access units; recovery L1/L2 then acts as for a wedged in-process decoder.
- **Probation, replay and per-codec demotion are unchanged** (`Worker`): the helper's frames count in
  `Shared::decoded_total`, its pipeline errors end it with exit code 3, and an exit code is a plain decoder failure
  (software fallback, as an in-process bus error).
- **Stopping**: dropping the handle closes the helper's stdin (it stops its pipeline itself) and kills it after 2 s if
  it is stuck. The helper sets `RLIMIT_CORE=0` itself (no `pre_exec`, so `posix_spawn` is used: spawning takes
  0.1-0.2 ms and copies nothing of the app's page tables).

`Why a copy into shared memory and not DMA-BUF:` the renderer uploads system-memory NV12 with `queue.write_texture`, and
the in-process VA decoder already downloads each surface to system memory (the caps filter asks for plain
`video/x-raw`). A DMA-BUF would have to be imported into wgpu (no API for it) or read by the CPU straight from VRAM
(uncached). One `memcpy` in the helper is the whole extra cost (measured below).

## When the helper dies

1. The reader thread sees the socket close and reads the exit status (`enc_helper::wait_for_exit`). Death **by a
   signal** = crash (`Failure::crashed`); an exit code = ordinary failure; an exit before its `R` (ready) record, not by
   a signal = the helper cannot start (`Failure::unusable`).
2. Crash: `Worker::poll_bus` logs `the H.264 hardware decoder crashed (...); this stream goes on with software
   decoding`, records it (`video.rs` `note_decoder_crash`, a per-codec bit like the encoders' `VA_CRASHED_CODECS`), queues
   `DecoderNotice::CrashFallback` (UI toast `ui.toast.decoder_crashed`, once per codec) and falls back to software.
3. Picture: during probation the pushed access units are replayed into the software pipeline; after it the pipeline
   waits for a keyframe and sets `needs_keyframe`, which viewer recovery turns into an L1 keyframe request
   (`Reason::DecoderNeedsKeyframe`). In the rig the software decoder's first frame came 87 ms after the abort.
4. Every later pipeline of that codec, on any stream, starts in software (`Worker::start` checks `decoder_crashed`).
   Session-only, for the encoders' reason (a saved flag would outlive a driver fix).
5. Unusable helper (e.g. a broken binary): `HELPER_UNUSABLE` is set, `enabled()` is false from then on, and the same VA
   decoder is rebuilt **in process** with the replayed access units (`Worker::rebuild(.., false)`). `Why:` without it a
   helper that could not start demoted every stream to software decoding (tested with `SSS_DEC_HELPER_EXE=/bin/false`).
   A helper that cannot even be spawned (`ENOENT`) falls back in process at once (`build`).

## Measured (2026-12-14, headless rig and decode bench, real GPU)

- **Throughput ceiling** (`examples/decode_bench --no-sw --passes 3`, 1080p zone-plate, 30 Mbit/s, VA encoders of
  the sharer running in the rig at the same time): H.264 429 fps in process vs **350** with the helper, H.265 407 vs
  **366**, AV1 90 vs 90 (AV1 was capped at 90 in both modes in this run, not by the helper). Both stay above the
  240 fps target; the cost is the per-frame copy and the two extra records on the helper's streaming thread.
- **Rig, 1080p H.264 at the sharer's ~125-148 fps**: the same frame rate at the viewer with and without the helper
  (1478 vs 1478 frames per 10 s); `decode_ms` p50 2.5-2.9 ms with the helper vs 2.0-2.3 ms in process (about +0.5 ms
  per frame, one 3 MB copy); `late_ms` within run-to-run noise. CPU: app 16-17 % + helper 15 % of one core vs 27-37 %
  in process (noise of the same size as the difference). Helper memory: RSS 81 MB, PSS 25 MB (17 MB private).
- Unit tests through the helper (`SSS_DEC_HELPER_EXE=<release binary>`): `decode::video_tests::{h264,h265,av1}_hardware_preferred`
  pass (SMPTE bars checked), and the ignored `a_crashed_decoder_helper_falls_back_to_software` (fault after 10 frames:
  software takes over, the crash is remembered, the notice is queued, a second decoder starts in software).
- **Injected abort in the rig** (`SSS_DEC_HELPER_FAULT=any:600`, viewer): the helper died of SIGABRT (`coredumpctl`:
  `COREFILE none`), the app lived, the stream went on in `avdec_h264` at the full rate (1255 frames per 10 s) and the
  toast showed. The same fault with the helper off (`SSS_DEC_HELPER=0`, the code path before row 229) killed the app
  with SIGABRT and a core (`present`).

## Test hooks

`SSS_DEC_HELPER=0` (decoders in process), `SSS_DEC_HELPER_EXE=<path>` (the binary run as the helper; unit tests need it,
the test harness has no `--decode-helper`), `SSS_DEC_HELPER_FAULT=<h264|h265|av1|any>:<N>` (the hardware decoder aborts
after N decoded frames: in the helper with the helper on, in the app with `SSS_DEC_HELPER=0`).

## Not covered

- Windows (`d3d11*dec`) decodes in process as before; the helper is Linux-only. Why that is left open:
  `features/windows.md` "Driver crashes and process isolation (row 231)".
- One helper per watched hardware-decoded stream: each costs ~25 MB PSS.
- No natural VCN hang was reproduced (see `testing/gpu-safety-incidents.md`); every crash proof is injected.
- ~~The capture side's `vapostproc` still runs in the app process (unproven that it is safe).~~ Proven safe for a
  VCN per-ring reset (row 231, Mesa/kernel source + CS logging in the rig): `features/stream/encoder-isolation.md`
  "In-process VA users".

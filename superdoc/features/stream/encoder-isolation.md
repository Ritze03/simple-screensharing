# Encoder isolation: VA encoders in a helper process (row 228, 2026-12-14)

On Linux every VA encode branch runs its encoder (`vah264enc` / `vah265enc` / `vaav1enc`) in a **helper process**: the
same binary started with `--encode-helper` (`client/src/enc_helper.rs`). When the driver kills the helper, the app
lives on, rebuilds that destination on H.264 and tells the user with a toast.

## Why

A VCN hang during VA AV1 encoding (kernel: `Starting vcn_unified_0 ring reset`, `regUVD_POWER_STATUS failed to reach
value`, `Ring vcn_unified_0 reset succeeded`, `device wedged, but no recovery needed`) killed the whole app with
SIGABRT (`testing/gpu-safety-incidents.md`, 2026-12-14). The desktop survived. The aborting thread is Mesa's amdgpu
command-submission queue thread (`<name>:cs0`). After a GPU reset its context is "guilty", and Mesa calls `abort()`
for a context that is not robust (`amdgpu: The CS has cancelled because the context is lost. This context is guilty of
a hard recovery.`).

**Why not an in-process watchdog or a SIGABRT handler (option b):** that one cs thread submits for every VA user in the
process and holds driver locks while it does. Parking or longjmp-ing it would freeze all VA work, including the
decoders. It also blocks nearly every signal (`SigBlk fffffffe3ffbfaff`), so a SIGABRT sent at that thread stays
pending. Only a process boundary contains an `abort()` in the driver.

## Shape

```text
parent bin: queue(leaky) ! valve[RateCap] ! vapostproc ! video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=<encoder's NV12> ! appsink(helper_in)
            appsrc(helper_out, block=true max-buffers=2) ! <output caps> ! appsink(branch)       ← the same appsink the pump reads
helper:     appsrc ! vapostproc ! VAMemory NV12 ! va*enc ! <output caps> ! appsink
```

- **Frames cross as DMA-BUF fds** (zero copy) over a `SOCK_SEQPACKET` socketpair (the helper's stdin), with
  `SCM_RIGHTS`, the memory layout and the raw `GstVideoMeta`. Access units come back on a pipe (the helper's stdout)
  as records, and a reader thread pushes them into `helper_out`. The helper's stderr goes to the app log
  (`encoder helper <pid> (<label>): ...`).
- **The parent keeps each frame alive** until an access unit with PTS >= that frame's PTS comes back
  (`MAX_IN_FLIGHT` = 6). Otherwise `vapostproc` could reuse the surface while the helper still encodes it. A frame that
  arrives when 6 are out is dropped before it is encoded, so the backlog stays as small as the in-process branch's.
- **Force-keyframe events** on `helper_out` are caught and forwarded, and bitrate changes too
  (`EncodeBranch::set_bitrate_kbps` → `HelperGuard::set_bitrate_kbps`).
- **The encoder element is picked from the sink template** (`dmabuf_nv12_format`: the first `NV12:<modifier>` of its
  `memory:DMABuf` caps). If an encoder takes no DMA-BUF NV12, or the helper cannot be spawned, the branch is built in
  process as before (warn log).
- **Ready handshake (row 229):** the helper writes an `R` record once GStreamer is up and its configuration is read. A
  helper that ends *before* it, not by a signal, cannot start at all (`HelperGuard::unusable`): `HELPER_UNUSABLE` turns
  `enabled()` off for the session and the first-keyframe retry (`add_branch_live_waiting`) rebuilds the *same* VA encoder
  in process. `Why:` tested with `SSS_ENC_HELPER_EXE=/bin/false`, such a helper failed the branch like a broken encoder and
  the share went to software x264 at 1080p240.
- `SSS_ENC_HELPER=0` turns the helper off. Unit tests have it off unless `SSS_ENC_HELPER_EXE` names the app binary,
  because the test harness binary has no `--encode-helper`.

## When the helper dies

1. Its reader thread sees the pipe close and reads the exit status. A death **by a signal** we did not send is a
   crash (`HelperGuard::crash`). The thread logs `the encoder process ended (killed by signal 6 SIGABRT); N frames sent`
   and fails the branch (`BranchFailure::record`).
2. The destination pump sees `EncodeBranch::encoder_crash()` and calls `note_encoder_crash(codec)`. It then rebuilds
   with `after_encoder_crashes`: AV1/H.265 → **VA H.264** (in a fresh helper), and VA H.264 → **software x264**. It logs
   `the Av1 hardware encoder crashed (...); the share goes on with H264 via Vaapi` and queues
   `EncoderNotice::CrashFallback`. The UI turns that into a 6 s warning toast (`ui.toast.encoder_crashed`).
3. The new branch starts with an IDR, and viewers sniff the codec change (`codec changed AV1 -> H.264; rebuilding
   decoder`). The room, the share and its destination stay as they are.
4. The crashed codec is **remembered for the session** (`VA_CRASHED_CODECS`): every later destination
   (`spawn_destination`) and branch (`add_branch`) gets the fallback straight away.

**Why session-only and not persisted:** the hang depends on the driver and kernel version and on load. A saved
"AV1 is broken" flag would outlive the driver fix, and nothing would ever clear it. The cost is one more crash and
fallback in the next session.

**Why the helper's input never fails the flow:** if `new_sample` returned an error when a send failed, the branch
failure reached the pump before the reader thread had read the exit status. The pump then rebuilt on the same codec
with the ordinary failure ladder (seen in the rig). Only the reader thread reports a helper's death.

## Traps found on the way

- `vapostproc` refuses DMA-BUF output unless the downstream allocation query offers `GstVideoMeta`
  ("DMABuf caps negotiated without the mandatory support of VideoMeta"). A `QUERY_DOWNSTREAM` probe on `helper_in`
  adds it.
- An appsink that is not PAUSED/PLAYING reports `is_eos() == true`. The helper's writer thread therefore starts only
  after the pipeline is Playing; otherwise it sends EOS at once.
- **Feeding imported DMA-BUFs straight into `va*enc` fails after about 5 frames** ("Failed to create the reconstruct
  picture"): every imported memory creates a new VA surface, and the encoder runs out. A `vapostproc` in the helper
  copies each frame into its own pool first (a GPU copy).
- `PR_SET_PDEATHSIG` fires when the *thread* that forked exits (tokio blocking threads end after about 10 s idle), so
  it is not used. The helper ends when its stdin closes. `audio.rs` uses `PR_SET_PDEATHSIG` and has the same caveat.
- The helper sets `RLIMIT_CORE=0`, so a driver abort leaves no multi-hundred-MB core (`coredumpctl` lists it with
  `COREFILE none`).

## Not covered

- ~~Decoders stay in process.~~ Since row 229 they run in their own helper: `features/video/decoder-isolation.md`.
- The natural VCN hang did not reproduce in the rig (28 AV1 encoder constructions on the old build, including 16 with
  two AV1 encoders running at once, no kernel line). So "a second encoder starting triggers it" is unproven, and
  construction is not serialized.

## Verified (2026-12-14, headless rig, real GPU)

- Harness `enc_helper::tests::va_round_trip` (ignored, hardware): H.264 through the helper from VAMemory and from
  system-memory frames, at least 120 AUs and 2 keyframes in 5 s, and the decoded picture is not black.
  `capture::branch::tests` (32 tests, including the GPU-domain test with H.264 / H.265 / AV1) pass with the helper on
  (`SSS_ENC_HELPER_EXE=<target>/release/simple-screensharing-client`).
- Rig, 1080p60 AV1 at 200 kbps through the helper: 604 frames per 10 s, viewer late_ms <= 5.5. AV1 webcam 720p30:
  151 per 10 s.
- `kill -ABRT <helper pid>` (injected; three runs, screen and webcam): the app stays alive, the log shows the fallback,
  the toast shows, and the viewer rebuilds its decoder about 65 ms later and plays at 60 fps.
  `SSS_ENC_HELPER_FAULT=any:200` (the helper aborts after 200 AUs): AV1 → VA H.264 → software x264, and the share stays
  live. A new share in the same session starts directly on the remembered fallback.
- Before the fix (old build): `kill -ABRT <app pid>` killed the app with a core (`coredumpctl`: SIGABRT, `present`).
  `tgkill` on the cs0 thread did nothing (the signal is blocked).

- **Spawn failure (row 229, rig):** `SSS_ENC_HELPER_EXE=/nonexistent/...` logs `the encoder helper could not be set up
  (starting the encoder helper process: No such file or directory (os error 2)); encoding in this process` and the
  branch's first keyframe arrives from the in-process `vah264enc`. `SSS_ENC_HELPER_EXE=/bin/false` (spawns, exits 1 before
  ready): `encoder helper <pid> could not start; encoders run in the app process for the rest of this session`, then
  the same branch rebuilt via the in-process VA encoder (first keyframe 3 ms later).

Test hooks: `SSS_ENC_HELPER=0`, `SSS_ENC_HELPER_EXE=<path>`, `SSS_ENC_HELPER_FAULT=<av1|h265|h264|any>:<N>`
(`client/scripts/README.md`).

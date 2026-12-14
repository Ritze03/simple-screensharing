# GPU safety incidents

Measured incidents behind the GPU rule in `claude-instructions/testing-and-verification.md` (moved here 2026-11-07, row 167; the rule stays force-loaded).

**The rig does not isolate the GPU (2026-11-05, row 148).** It shares the host's real amdgpu. A rig client's VA encoder under a
window-resize stress in sway (random sizes down to about 60x36, several per second) caused VCN page faults, `ring vcn_unified_1
timeout`, a failed ring reset and a full `GPU mode1 reset` with `VRAM is lost`, which aborted the user's whole desktop session and its running apps. So **no resize stress or rapid encoder restarts on a VA encoder on this machine** unless the user okays that run; use
software encoding (x264, `CaptureDomain::System`) for that logic. At the first `mmhub page fault` or `vcn_unified` line in
`journalctl -k`, stop the run and report; do not continue.

**Measured again 2026-11-07 (row 148, user: "Push and test it (crashes shouldnt happen anymore)"): a *gentle* VA run still faults.** Window share
in the rig, `vah264enc`, window sizes >= 640x360, one change per 3-6 s: the 4th change (858x977) produced `[mmhub] page fault ... address
0x0 ... Faulty UTCL2 client ID: VCN0` in the sharer's encoder thread, then `ring vcn_unified_0 timeout` and `Ring vcn_unified_0 reset
succeeded` (no full reset). A kernel-log watcher (`.tl-scratch/kwatch`-style: poll `journalctl -k` every 2 s, `hs-rig.sh down` on a hit) ended
the run at once. So **no VA resize test at all** (not even gentle) until the capture-restart teardown is fixed; software encoding
(`LIBVA_DRIVERS_PATH=/nonexistent SSS_CAPTURE_PATH=system` in `CLIENT_ENV_1`/`_2`, the log must say `using software encoder`) took 120 s window
stresses with sizes down to 40x30 and bursts every 60 ms without a kernel message. Details: `features/stream/capture-sources.md` "Resize recovery verified".

## 2026-11-21: plain `cargo test` of the client crate (VA decode tests)

A plain `cargo test -p simple-screensharing-client --lib` (debug build, no skips) ran `decode::video_tests` (VA decode and
encode tests) on the host GPU. The test process aborted (SIGABRT) with `amdgpu: The CS has cancelled because the context is
lost. This context is guilty of a hard recovery.` The kernel log showed three ring resets within about 50 s: `vcn_unified_0`
timeout and ring reset twice, `vcn_unified_1` once; each `Ring ... reset succeeded`. No `mmhub` page fault and no `GPU mode1
reset` followed, and the desktop session stayed up. Cause: running the whole suite instead of a filtered one; the rig was not
involved (it ran software encode/decode and showed no `vcn_unified` or `mmhub` lines). Rule: `claude-instructions/testing-and-verification.md`
"GPU: the rig shares the host's real GPU".

## 2026-11-30: user-approved VA gamescope fullscreen-toggle run (rows 224/225)

The user okayed one bounded hardware-encoder run to reproduce a gamescope SIGBUS (`features/stream/capture-sources.md`, "The gamescope read is
guarded against SIGBUS"). Rig with the sharer on the real VA encoder (viewer on software decode), nested gamescope, `GS_ALLOW_VA=1
hs-gamescope.sh run toggle 3` (6 planned size changes), a `journalctl -kf` watchdog that would run `hs-rig.sh down` on `mmhub page fault|vcn_unified|GPU
reset|ring .* timeout`. Outcome: the client died with SIGBUS (a CPU copy past the end of gamescope's memfd, not a GPU fault) at the third change;
**no GPU fault line** in the kernel log, no watchdog trigger. Static VA caps probes (capture start, no size change) and the software-encoder
toggle / burst runs afterwards were also clean. The `GS_ALLOW_VA=1` opt-in exists in the script for exactly such user-approved runs; the default
still refuses a VA sharer. Two more runs of the same command followed the same day to verify the fix (one more SIGBUS with the guard installed too
late, then a PASS with it installed at pipeline build): three VA toggle runs in total, 18 size changes, **no GPU fault line** in any of them.

## 2026-12-14: VCN hang during VA AV1 encoding killed the app (row 228)

On the user's machine (Mesa 26.3, amdgpu, a 7.x kernel) the app died with SIGABRT while it ran two VA AV1 encoders
(a 1080p60 screen share at 200 kbps that had just started, and an AV1 webcam) and one VA H.264 decoder. Kernel:
`Starting vcn_unified_0 ring reset`, `regUVD_POWER_STATUS failed to reach value`, `Ring vcn_unified_0 reset succeeded`,
`[drm] device wedged, but no recovery needed`. The desktop survived. The core shows the abort on Mesa's `cs0` submission
thread (a guilty context after the reset). A friend hit the same crash twice. Fix: VA encoders in a helper process
(`features/stream/encoder-isolation.md`).

With the user's consent for this task, reproduction ran in the rig on the real GPU, using the old build and a kernel-log
watchdog. The setup was an AV1 screen share 1080p60 at 200 kbps plus an AV1 fake webcam plus an H.264 decode. 12
stop/start cycles and 16 live 30/60 fps swaps (two AV1 encoders at once during each swap), 20 s apart, gave **no
reproduction and no kernel line**. The proofs therefore use injected aborts (`kill -ABRT`, `SSS_ENC_HELPER_FAULT`). The
VA round-trip harness, the branch tests and the rig runs on the new build also left no kernel line.

**Decoders too (row 229, same day).** A second user (Navi31, Mesa 26.2.8, a build from before row 228) reported repeated
`ring vcn_unified_0 timeout, signaled seq=X, emitted seq=X+2` -> `Ring vcn_unified_0 reset succeeded` lines within ~30 s,
and the app dumping core 2 s after the last one; on another day two such timeouts did not crash the app. So a ring reset
does not always abort our process: only the context that ran the hung job is guilty, and it can be a decoder's as well as
an encoder's (no stack trace says which it was there). The VA decoders now run in a helper too
(`features/video/decoder-isolation.md`). A natural attempt in the rig on the new build (sharer: AV1 1080p240 at 20 Mbit/s
through the encoder helper; viewer: 8 restarts 20 s apart, each building a fresh `vaav1dec` helper next to the running
encoder) gave **no reproduction and no kernel line**; the decode bench (VA encode + decode of all three codecs, in and out
of the helper), the hardware decode tests through the helper and the encoder helper / branch tests were also clean.
The crash proofs are injected (`SSS_DEC_HELPER_FAULT`).

**Remaining in-process VA users (row 231, same day).** Mesa aborts per amdgpu context, and a VCN per-ring reset errors
only the hung job's context; each VA display is its own context, and the app's remaining one (`vapostproc`) submits only
to the compute queue (Mesa source and an `LD_PRELOAD` CS logger, `client/scripts/amdgpu-cs-log.c`). The one in-process VCN
user left, the start-up `vah264enc` probe, moved to a `--va-probe` child. Proof and source references:
`features/stream/encoder-isolation.md` "In-process VA users". In the rig the logger's fault mode failed the helpers' VCN
submissions with `-ETIME` (Mesa printed its real "guilty of a hard recovery" line and aborted each helper); both apps
stayed up. A real VCN hang was not provoked on purpose (the escalation risk above); the kernel watch (`journalctl -k -f`,
amdgpu/vcn/ring/gpu lines) stayed empty for all row-231 runs.

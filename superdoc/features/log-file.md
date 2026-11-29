# Log file (native client)

The native client writes its log to a file as well as to stderr, so a crash that leaves no Rust
panic (an abort inside the GPU driver or a GStreamer plugin) can still be diagnosed afterwards.
Code: `client/src/logfile.rs` (sink, rotation), wired in `client/src/main.rs:init_logging`.

Why it exists: on 2026-11-29 the installed client died with SIGABRT after the GPU video engine
faulted. The app is started from a desktop launcher into a systemd scope, nothing reached the
journal, and no file existed, so what the capture and decode pipelines did in the seconds before
was unrecoverable.

## Where, and rotation

- Folder: `$XDG_STATE_HOME/simple-screensharing/` (`$HOME/.local/state/simple-screensharing/`
  by default; the local data dir where the platform has no state dir). Why state, not data: it is
  a log, not user data. `$SSS_CONFIG_HOME/state/simple-screensharing/` when that scratch override
  is set (tests); the rig sets `XDG_STATE_HOME=<scratch>/state<n>` per client, so test runs never
  write into a real folder.
- One file per process: `client-<unix start seconds>-<pid>.log`. Two instances never share a
  file, so nothing needs locking and nothing corrupts.
- Rotation: at start the folder is pruned to the 5 newest runs (this one included; a run is its
  `.log` plus its `.old`). A file that reaches 8 MiB is renamed to `<name>.old` (replacing an
  older `.old`) and a new file starts, so one run is bounded to 16 MiB.
- Crash-proof: every event is one `write` on the bare `File` (no buffer in the process), so a
  line is in the file before a later SIGABRT. A Rust panic is logged by the panic hook
  (message and location, no backtrace, no state).
- Format: UTC wall-clock timestamp with microseconds (the kernel log is in local time; match
  by converting), level, thread name, target, message. No colour codes.
- Filter: INFO and above from our crates only (`simple_screensharing_client`, `..._protocol`),
  fixed, independent of `RUST_LOG` (debug lines were never audited for the rule below). Other
  crates (quinn, rustls, ...) are not in the file at all: they print addresses and server names.
  Stderr is unchanged.

## What is logged (default level, no env var)

App start with version and commit; room connect, connection lost (cause), reconnect, leave
(`room#<n>`, a per-run counter); screen, webcam and audio share start and stop; capture start
(`portal granted node ... size`), capture domain, source resize and restart steps; every encode
branch build (bin index, codec, backend software/VA, size, fps, kbps, quality), its construction
time and the wait for its first keyframe, removal timings, the watchdog steps; the live preview
branch open/close and caps size; a watched stream's decoder pipeline built and torn down (stream
id, codec, hardware or software), output size, reset and fallback; viewer recovery L1/L2/L3;
GStreamer bus errors and warnings of the capture, decode and audio pipelines (message and
element path only). No per-frame lines (the per-keyframe pacing line is `debug` for that reason).

## Never in the log (rule for every new `tracing` call)

The file may be handed to someone else for diagnosis, so it must be safe to share (user
request, 2026-11-29). Never log:

- Secrets: room keys, join links, direct links (whole or part), cert hashes, key material,
  tokens, passwords.
- Personal data: display names (own and others), emoji avatars, room names and ids, relay
  addresses, hostnames, IPs, chat or other typed text, window titles and application names of
  shared windows or audio sources, camera and audio device names, monitor names, absolute
  paths with a user name.

Allowed instead: session-internal ids (`ConnId`, `StreamId`, `CaptureSourceId`, `room#<n>`),
stream kind, sizes, fps, codec, encoder/decoder type, capture domain, state names, error kinds.
GStreamer: log `err.error()` and the element path, never `err.debug()` (it carries device names
and paths). A connect failure logs its `CloseCause`, not its message (it can embed the address).

Defence in depth in `LogFile::line`: `logbuf::redact` (join-link shaped tokens) and the home
directory replaced by `$HOME`. These are a net, not a licence.

2026-11-29 audit changed: audio share lines (source names), audio dump and ctl socket paths,
`capturing ... node` (node name), notification sound lines (member names), the three pipeline
bus handlers (debug strings), and the capture/decode warnings (now logged).

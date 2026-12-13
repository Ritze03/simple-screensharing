// Send-side video: MediaStreamTrack -> WebCodecs VideoEncoder -> access units in the exact byte shape
// native receivers sniff (client/src/decode/codec.rs):
//   H.264 / H.265  Annex-B, SPS/PPS(/VPS) inline on every keyframe     (avc/hevc: { format: "annexb" })
//   AV1            raw OBU temporal unit starting with a temporal delimiter (12 00), sequence header on keyframes
// Wire PTS is µs, monotonic, starting at ~0 (like the native sender's per-destination wire PTS).

import { sniffCodec } from "./codec.js";

export const DEFAULT_GOP_MS = 1000; // client/src/capture.rs DEFAULT_GOP_MILLIS (the Quality preset's)
export const KEYFRAME_COALESCE_MS = 100; // spec §9: ignore a KeyframeRequest within ~100 ms of an IDR

/**
 * Native encoder presets (client/src/presets.rs, the user's table, plan decision D8, 2026-11-04) mapped onto what
 * WebCodecs can express. `fps` is what picking the preset sets once (changing the FPS by hand keeps the rest).
 *   text    15 fps, Quality encoding,     keyframe  250 ms
 *   quality 60 fps, Quality encoding,     keyframe 1000 ms
 *   gaming 120 fps, Performance encoding, keyframe  250 ms
 *  - encoding mode Quality -> latencyMode "quality", Performance -> "realtime" (the native tune and quality level are
 *    NATIVE-ONLY otherwise: x264 speed-preset / VA target-usage have no WebCodecs equivalent).
 *  - rate control: not a setting (#88). Always bitrateMode "variable" (native Dynamic = VA vbr). The native Static
 *    (CQP) mode was removed after it froze streams on motion; WebCodecs has no per-frame-QP path here anyway.
 *  - GOP               -> forced keyframe interval (WebCodecs has no GOP knob; we call encode({keyFrame}))
 * The webcam will be fixed to Performance, keyframe 2000 ms (pass `gopMs`/`latencyMode` explicitly, no preset).
 * `balanced` and `low_latency` are the retired names: a stored value (the UI keeps the preset name in localStorage,
 * ui/store.js) loads as Quality, like the native settings file (`rooms::StartStreamDefaults`).
 */
const QUALITY_PRESET = { fps: 60, latencyMode: "quality", gopMs: 1000 };
export const ENCODER_PRESETS = Object.freeze({
  text: { fps: 15, latencyMode: "quality", gopMs: 250 },
  quality: QUALITY_PRESET,
  gaming: { fps: 120, latencyMode: "realtime", gopMs: 250 },
  balanced: QUALITY_PRESET,
  low_latency: QUALITY_PRESET,
});

// H.264 levels: [name byte, MaxMBPS, MaxFS]
const AVC_LEVELS = [
  [0x1f, 108000, 3600], [0x28, 245760, 8192], [0x2a, 522240, 8704], [0x32, 589824, 22080],
  [0x33, 983040, 36864], [0x34, 2073600, 36864], [0x3c, 4177920, 139264], [0x3d, 8355840, 139264], [0x3e, 16711680, 139264],
];
function avcLevelFor(width, height, fps) {
  const mbs = Math.ceil(width / 16) * Math.ceil(height / 16);
  for (const [lvl, maxMbps, maxFs] of AVC_LEVELS) if (mbs <= maxFs && mbs * fps <= maxMbps) return lvl;
  return 0x3e;
}
const h2 = (n) => n.toString(16).padStart(2, "0");

/** Ordered candidate encoder configs per codec (first supported wins). */
export function encoderCandidates(codec, { width, height, fps }) {
  const lvl = avcLevelFor(width, height, fps);
  switch (codec) {
    case "h264":
      return [
        { codec: `avc1.6400${h2(lvl)}`, avc: { format: "annexb" } }, // High
        { codec: `avc1.4d00${h2(lvl)}`, avc: { format: "annexb" } }, // Main
        { codec: `avc1.4200${h2(lvl)}`, avc: { format: "annexb" } }, // Baseline
      ];
    case "h265":
      return [
        { codec: "hev1.1.6.L153.B0", hevc: { format: "annexb" } },
        { codec: "hvc1.1.6.L153.B0", hevc: { format: "annexb" } },
      ];
    case "av1":
      return [{ codec: "av01.0.13M.08" }, { codec: "av01.0.08M.08" }];
    default:
      throw new Error(`unknown codec ${codec}`);
  }
}

/**
 * Which codecs can this browser encode at the given size / rate? Resolves
 * `[{ codec, string, hardware }]`, best candidate per codec; unsupported codecs are omitted.
 */
export async function probeEncoders({ width = 1920, height = 1080, fps = 60, bitrateKbps = 8000, hardwareAcceleration = "no-preference" } = {}) {
  const out = [];
  if (typeof VideoEncoder === "undefined") return out;
  for (const codec of ["h264", "h265", "av1"]) {
    for (const cand of encoderCandidates(codec, { width, height, fps })) {
      const cfg = { ...cand, width, height, framerate: fps, bitrate: bitrateKbps * 1000, latencyMode: "realtime", hardwareAcceleration };
      try {
        const r = await VideoEncoder.isConfigSupported(cfg);
        if (r.supported) {
          let hardware = null;
          for (const hw of ["prefer-hardware", "prefer-software"]) {
            try {
              const h = await VideoEncoder.isConfigSupported({ ...cfg, hardwareAcceleration: hw });
              if (h.supported && hw === "prefer-hardware") hardware = "maybe";
            } catch {}
          }
          out.push({ codec, string: cand.codec, hardware });
          break;
        }
      } catch {}
    }
  }
  return out;
}

/** Shared sender-side media clock: wire PTS = capture timestamp - first timestamp seen, µs, monotonic. */
export class MediaClock {
  constructor() {
    this.origin = null;
    this.last = -1;
  }
  toPts(timestampUs) {
    if (this.origin == null) this.origin = timestampUs;
    let pts = Math.max(0, timestampUs - this.origin);
    if (pts <= this.last) pts = this.last + 1;
    this.last = pts;
    return pts;
  }
}

const AV1_TD = Uint8Array.of(0x12, 0x00);

/** Can this browser read frames from a MediaStreamTrack at all? `MediaStreamTrackProcessor` on the main thread (Chromium), else a hidden <video>
 *  (`requestVideoFrameCallback` + `new VideoFrame(video)`; WebKit/iOS, which has the processor only in workers). `null` = neither. */
export function frameSource() {
  if (typeof MediaStreamTrackProcessor !== "undefined") return "processor";
  if (typeof document !== "undefined" && typeof VideoFrame !== "undefined" && typeof HTMLVideoElement !== "undefined" && "requestVideoFrameCallback" in HTMLVideoElement.prototype) return "element";
  return null;
}

/**
 * The size a frame of `w` x `h` is encoded at when the sharer capped the height at `maxHeight` (0 = native): the cap as the new height, the width following
 * the source aspect ratio, both even (4:2:0). Never upscales: a source that is not taller than the cap goes out at its own size.
 * @returns {{width:number,height:number}}
 */
export function fitSize(w, h, maxHeight = 0) {
  if (!(maxHeight > 0) || !(h > maxHeight) || !(w > 0)) return { width: w, height: h };
  const even = (n) => Math.max(2, Math.round(n / 2) * 2);
  return { width: even((w * maxHeight) / h), height: even(maxHeight) };
}

export class VideoSender {
  /**
   * @param {object} o
   * @param {MediaStreamTrack} o.track
   * @param {"h264"|"h265"|"av1"} o.codec
   * @param {number} o.fps  requested frame rate (the encoder is also told; excess captured frames are skipped)
   * @param {number} o.bitrateKbps
   * @param {number} [o.maxHeight=0]  encode at most this many lines (0 = the source's own size): the encoder is configured at the scaled size and
   *                                  scales every captured frame itself (see `fitSize`)
   * @param {(u:{ptsUs:number, keyframe:boolean, payload:Uint8Array})=>void} o.onUnit
   * @param {()=>boolean} o.isActive         false = nobody watches: don't encode (previews still sample frames)
   * @param {(frame:VideoFrame)=>void} [o.onCapturedFrame]  called for EVERY captured frame before it is encoded or dropped
   * @param {string[]} [o.fallbackCodecs]  codecs to try, in order, when the encoder fails before it produced a single unit (Firefox: H.264 passes
   *                                       `isConfigSupported` but fails at the first encode without its OpenH264 plugin). Receivers sniff the
   *                                       codec from the bitstream, so nothing on the wire changes. Default: none.
   * @param {(codec:string)=>void} [o.onCodecChange]
   */
  constructor({
    track, codec, fps, bitrateKbps, maxHeight = 0, onUnit, isActive = () => true, isBackedUp = () => false, onCapturedFrame = null, onError = () => {},
    clock = new MediaClock(), gopMs = DEFAULT_GOP_MS, latencyMode = "realtime", fallbackCodecs = [], onCodecChange = () => {},
    hardwareAcceleration = "no-preference", maxEncodeQueue = 4, now = () => performance.now(),
  }) {
    Object.assign(this, { track, codec, fps, bitrateKbps, maxHeight, onUnit, isActive, isBackedUp, onCapturedFrame, onError, clock, gopMs, latencyMode, hardwareAcceleration, maxEncodeQueue, now, onCodecChange });
    this.fallbackCodecs = fallbackCodecs.filter((c) => c !== codec);
    this.encoder = null;
    this.reader = null;
    this.stopped = false;
    this.cfg = null;
    this.width = 0;
    this.height = 0;
    this.wantKeyframe = true;
    this.lastKeyframeAt = -Infinity;
    this.lastEncodedTs = -Infinity;
    this.wasActive = false;
    this.lastFrame = null; // newest captured frame, kept open so a static source can still be re-encoded as a keyframe
    this.lastFrameAt = -Infinity;
    this.keepaliveTimer = null;
    this.video = null; // element frame source
    this.vfcHandle = null;
    this.onVisible = null;
    this.lastCaptureTs = 0;
    this.stats = {
      captured: 0, encoded: 0, keepaliveKeyframes: 0, skippedIdle: 0, skippedRate: 0, droppedBackpressure: 0, keyframes: 0,
      bytes: 0, keyframesWithoutParams: 0, reconfigures: 0, codecString: null, frameSource: "processor", av1TdAdded: 0, av1SeqHdrAdded: 0, codecFallbacks: [],
    };
    this.encTimes = [];
    this.byteTimes = [];
  }

  /** Ask for a keyframe on the next frame (coalesced: ignored if one was just produced). */
  requestKeyframe() {
    if (this.now() - this.lastKeyframeAt < KEYFRAME_COALESCE_MS) return;
    this.wantKeyframe = true;
  }

  /** Next frame is a keyframe, no coalescing (used when a frame was dropped locally and the delta chain is broken). */
  forceKeyframe() {
    this.wantKeyframe = true;
  }

  async start() {
    const s = this.track.getSettings();
    const { width, height } = fitSize(s.width || 1920, s.height || 1080, this.maxHeight);
    await this.#configure(width, height);
    if (this.stopped) return this.stop(); // stopped while the encoder was being set up: start nothing (row 227)
    if (frameSource() === "processor") {
      const processor = new MediaStreamTrackProcessor({ track: this.track });
      this.reader = processor.readable.getReader();
      this.#pump();
    } else {
      await this.#startElement();
    }
    if (!this.stopped) this.keepaliveTimer = setInterval(() => this.#keepalive(), 100);
  }

  // Frame source without MediaStreamTrackProcessor: a hidden muted playsinline <video> plays the track, requestVideoFrameCallback fires per new
  // frame and `new VideoFrame(video)` copies it. One frame at a time (the next callback is armed after the previous frame was handled, which also
  // serialises an encoder reconfigure). In a hidden page the callbacks stop: the keepalive then keeps re-sending the last picture as keyframes, and
  // the callbacks resume on their own when frames flow again (visibilitychange only nudges a paused element to play).
  async #startElement() {
    if (frameSource() !== "element") throw new Error("this browser cannot read frames from a camera track (no MediaStreamTrackProcessor, no requestVideoFrameCallback)");
    const v = document.createElement("video");
    v.muted = true;
    v.playsInline = true;
    v.setAttribute("playsinline", "");
    v.dataset.frameSource = "1";
    v.style.cssText = "position:fixed;left:-9999px;top:0;width:2px;height:2px;opacity:0;pointer-events:none";
    v.srcObject = new MediaStream([this.track]);
    document.body.appendChild(v);
    this.video = v;
    this.onVisible = () => {
      if (!document.hidden && this.video) this.video.play().catch(() => {});
    };
    document.addEventListener("visibilitychange", this.onVisible);
    try {
      // play() of a track that was stopped meanwhile never settles in Gecko (row 227: a share stuck "starting" forever, its element left in the
      // page): give up as soon as the track ended or the sender was stopped. `stop()` fires no "ended" event, hence the poll.
      let poll = null;
      try {
        await Promise.race([v.play(), new Promise((_, reject) => {
          const look = () => (this.stopped || this.track.readyState === "ended" ? reject(new Error("the camera track ended before the share started")) : (poll = setTimeout(look, 200)));
          look();
        })]);
      } finally {
        clearTimeout(poll);
      }
    } catch (e) {
      this.#stopElement();
      throw e;
    }
    if (this.stopped) return this.#stopElement(); // stopped while play() was pending
    this.stats.frameSource = "element";
    this.#armElement();
  }

  #armElement() {
    const v = this.video;
    if (this.stopped || !v) return;
    this.vfcHandle = v.requestVideoFrameCallback(async () => {
      this.vfcHandle = null;
      if (this.stopped) return;
      let frame = null;
      try {
        let ts = Math.round(performance.now() * 1000);
        if (ts <= this.lastCaptureTs) ts = this.lastCaptureTs + 1;
        this.lastCaptureTs = ts;
        frame = new VideoFrame(v, { timestamp: ts });
      } catch {} // no picture yet / element not ready: wait for the next callback
      if (frame) {
        try {
          await this.#handleFrame(frame);
        } catch (e) {
          if (!this.stopped) this.onError(e);
        }
      }
      this.#armElement();
    });
  }

  #stopElement() {
    const v = this.video;
    this.video = null;
    if (this.onVisible) document.removeEventListener("visibilitychange", this.onVisible);
    this.onVisible = null;
    if (!v) return;
    try {
      if (this.vfcHandle != null) v.cancelVideoFrameCallback(this.vfcHandle);
    } catch {}
    this.vfcHandle = null;
    try {
      v.pause();
      v.srcObject = null;
      v.remove();
    } catch {}
  }

  // Screen capture is damage-driven: a static screen delivers NO frames, so a keyframe requested for a new viewer (or the
  // periodic GOP keyframe) would wait until something moves. Re-encode the newest frame as a keyframe instead.
  #keepalive() {
    const f = this.lastFrame;
    const enc = this.encoder;
    if (!f || this.stopped || !enc || enc.state !== "configured" || !this.isActive()) return;
    const t = this.now();
    const idleMs = t - this.lastFrameAt;
    if (idleMs < 250) return; // frames are flowing; the pump handles keyframes
    if (!(this.wantKeyframe || t - this.lastKeyframeAt >= this.gopMs)) return;
    if (enc.encodeQueueSize > this.maxEncodeQueue) return;
    let copy;
    try {
      copy = new VideoFrame(f, { timestamp: f.timestamp + Math.round(idleMs * 1000) });
      this.wantKeyframe = false;
      this.lastEncodedTs = copy.timestamp;
      this.stats.keepaliveKeyframes++;
      enc.encode(copy, { keyFrame: true });
    } catch (e) {
      // frame already closed / encoder closing: ignore, the next real frame takes over
    } finally {
      if (copy) copy.close();
    }
  }

  async #configure(width, height) {
    let chosen = null;
    // First every candidate with the variable bitrate mode; only if none is supported, once more without it (an engine that does not know the
    // option, WebKit is the suspect, would otherwise report "cannot encode" for a codec it can encode). Desktop Chromium never gets to the second pass.
    for (const withMode of [true, false]) {
      for (const cand of encoderCandidates(this.codec, { width, height, fps: this.fps })) {
        const cfg = {
          ...cand, width, height, framerate: this.fps, bitrate: Math.round(this.bitrateKbps * 1000),
          ...(withMode ? { bitrateMode: "variable" } : {}), latencyMode: this.latencyMode, hardwareAcceleration: this.hardwareAcceleration,
        };
        let r;
        try {
          r = await VideoEncoder.isConfigSupported(cfg);
        } catch {
          continue;
        }
        if (r.supported) {
          chosen = r.config ? { ...cfg, ...r.config } : cfg;
          break;
        }
      }
      if (chosen) break;
    }
    if (this.stopped) return; // stopped during the probe: no new encoder (stop() already closed the old one)
    if (!chosen) throw new Error(`this browser cannot encode ${this.codec.toUpperCase()} at ${width}x${height}@${this.fps}`);
    if (this.encoder && this.encoder.state !== "closed") {
      try {
        this.encoder.close();
      } catch {}
    }
    this.cfg = chosen;
    this.width = width;
    this.height = height;
    this.stats.codecString = chosen.codec;
    this.encoder = new VideoEncoder({
      output: (chunk, meta) => this.#onChunk(chunk, meta),
      error: (e) => this.#onEncoderError(e),
    });
    this.encoder.configure(chosen);
    this.wantKeyframe = true;
  }

  // An encoder that fails before its first unit, with a fallback codec left: carry on with that codec (no viewer saw a byte of this one).
  #onEncoderError(e) {
    if (this.stopped) return;
    if (this.stats.encoded > 0 || !this.fallbackCodecs.length) return this.onError(e);
    const next = this.fallbackCodecs.shift();
    this.stats.codecFallbacks.push(`${this.codec} -> ${next}: ${(e && e.message) || e}`);
    this.codec = next;
    // The failed encoder is closed, so frames are skipped until the new one is configured (#handleFrame checks its state).
    this.#configure(this.width, this.height).then(() => {
      if (!this.stopped) this.onCodecChange(next);
    }, (e2) => this.#onEncoderError(e2));
  }

  #onChunk(chunk, meta) {
    let payload = new Uint8Array(chunk.byteLength);
    chunk.copyTo(payload);
    const keyframe = chunk.type === "key";
    if (this.codec === "av1") payload = this.#fixAv1(payload, keyframe, meta);
    if (keyframe && !sniffCodec(payload)) this.stats.keyframesWithoutParams++;
    const t = this.now();
    this.stats.encoded++;
    this.stats.bytes += payload.length;
    if (keyframe) {
      this.stats.keyframes++;
      this.lastKeyframeAt = t;
    }
    this.encTimes.push(t);
    this.byteTimes.push([t, payload.length]);
    while (this.encTimes.length && this.encTimes[0] < t - 1500) this.encTimes.shift();
    while (this.byteTimes.length && this.byteTimes[0][0] < t - 1500) this.byteTimes.shift();
    this.onUnit({ ptsUs: this.clock.toPts(chunk.timestamp), keyframe, payload });
  }

  // Native AV1 units are `TD (12 00) [SEQ_HDR ...] FRAME...`; WebCodecs output may omit the TD, and a keyframe
  // must carry its sequence header (else take it from the decoder config's av1C `configOBUs`).
  #fixAv1(payload, keyframe, meta) {
    let out = payload;
    if (keyframe && !sniffCodec(out)) {
      const desc = meta && meta.decoderConfig && meta.decoderConfig.description;
      if (desc) {
        const seq = new Uint8Array(desc.buffer ? desc.buffer.slice(desc.byteOffset, desc.byteOffset + desc.byteLength) : desc).subarray(4);
        const merged = new Uint8Array(seq.length + out.length);
        merged.set(seq, 0);
        merged.set(out, seq.length);
        out = merged;
        this.stats.av1SeqHdrAdded++;
      }
    }
    if (out[0] !== 0x12) {
      this.stats.av1TdAdded++;
      const merged = new Uint8Array(2 + out.length);
      merged.set(AV1_TD, 0);
      merged.set(out, 2);
      out = merged;
    }
    return out;
  }

  async #pump() {
    try {
      for (;;) {
        const { value: frame, done } = await this.reader.read();
        if (done || this.stopped) {
          if (frame) frame.close();
          break;
        }
        await this.#handleFrame(frame);
      }
    } catch (e) {
      if (!this.stopped) this.onError(e);
    }
  }

  // One captured frame (from either source). Takes ownership of `frame`: it stays open as lastFrame and is closed when superseded or on stop.
  async #handleFrame(frame) {
    if (this.stopped) {
      frame.close();
      return;
    }
    const minGapUs = (1e6 / this.fps) * 0.75; // never encode meaningfully faster than requested
    this.stats.captured++;
    // Keep the newest frame open (released when the next one arrives) for #keepalive.
    if (this.lastFrame) this.lastFrame.close();
    this.lastFrame = frame;
    this.lastFrameAt = this.now();
    if (this.onCapturedFrame) this.onCapturedFrame(frame);
    const active = this.isActive();
    if (!active) {
      this.wasActive = false;
      this.stats.skippedIdle++;
      return;
    }
    if (!this.wasActive) {
      this.wasActive = true;
      this.wantKeyframe = true; // resuming from idle: viewers need an IDR
    }
    if (frame.timestamp - this.lastEncodedTs < minGapUs) {
      this.stats.skippedRate++;
      return;
    }
    // The encoder runs at the (possibly capped) target size; a frame of another size is scaled by the encoder, so a source resize that
    // leaves the target unchanged needs no reconfigure.
    const { width: w, height: h } = fitSize(frame.displayWidth, frame.displayHeight, this.maxHeight);
    if ((w !== this.width || h !== this.height) && w > 0 && h > 0) {
      this.stats.reconfigures++;
      await this.#configure(w, h);
    }
    const enc = this.encoder;
    if (!enc || enc.state !== "configured") return;
    if (enc.encodeQueueSize > this.maxEncodeQueue || this.isBackedUp()) {
      // Encoder can't keep up (or the sender is spreading a big frame out): drop this INPUT frame. Nothing was encoded, so no reference chain is broken
      // (a keyframe is only needed when an already-encoded frame is lost, see RoomClient#sendMedia).
      this.stats.droppedBackpressure++;
      return;
    }
    const t = this.now();
    const key = this.wantKeyframe || t - this.lastKeyframeAt >= this.gopMs;
    this.wantKeyframe = false;
    this.lastEncodedTs = frame.timestamp;
    enc.encode(frame, key ? { keyFrame: true } : undefined);
  }

  setBitrate(kbps) {
    this.bitrateKbps = kbps;
    if (this.encoder && this.encoder.state === "configured") {
      this.encoder.configure({ ...this.cfg, bitrate: Math.round(kbps * 1000) });
      this.cfg = { ...this.cfg, bitrate: Math.round(kbps * 1000) };
      this.wantKeyframe = true;
    }
  }

  getStats() {
    const t = this.now();
    let fps = 0;
    if (this.encTimes.length > 1) fps = ((this.encTimes.length - 1) / (t - this.encTimes[0])) * 1000;
    let kbps = 0;
    if (this.byteTimes.length > 1) {
      let b = 0;
      for (const [, n] of this.byteTimes) b += n;
      kbps = (b * 8) / (t - this.byteTimes[0][0]);
    }
    return { ...this.stats, encodedFps: fps, bitrateKbps: kbps, width: this.width, height: this.height, encodeQueue: this.encoder ? this.encoder.encodeQueueSize : 0 };
  }

  stop() {
    this.stopped = true;
    clearInterval(this.keepaliveTimer);
    try {
      this.reader && this.reader.cancel();
    } catch {}
    this.#stopElement();
    try {
      if (this.encoder && this.encoder.state !== "closed") this.encoder.close();
    } catch {}
    if (this.lastFrame) {
      try {
        this.lastFrame.close();
      } catch {}
      this.lastFrame = null;
    }
  }
}

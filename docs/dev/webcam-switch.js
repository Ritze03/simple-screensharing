// Row 227 (webcam kept streaming after Off, mostly after a camera switch, iPhone): the REAL site in a same-origin <iframe> shares its camera, switches
// it in every order (settled, rapid, Off during a slow camera open, Off during a slow share restart, Off during the first start) and turns it off. After
// every Off: no camera track is live, no share runs, no frame-source element is left, and a core observer in the same room (the relay's view) no longer
// lists the webcam. Engine independent, no CDP: `headless.mjs` runs it in Chromium and, with `BROWSER=firefox`, in Gecko, where the frame source is the
// hidden <video> (no MediaStreamTrackProcessor), as on an iPhone and on Firefox for Android. It also writes down what this engine can do for a camera
// (getUserMedia, which codecs really ENCODE from a camera track, the frame source).
//   node docs/dev/headless.mjs run 'dev/webcam-switch.html?relay=127.0.0.1:4433&hash=<certhash>[&element=1]' --timeout 240 \
//        [--flag --use-fake-device-for-media-stream --flag --use-fake-ui-for-media-stream]      (Chromium)
//   BROWSER=firefox ... --flag media.navigator.streams.fake=true --flag media.navigator.permission.disabled=true   (Firefox)
import { RoomClient, capabilities, createRoom, base64urlDecode } from "../js/core/index.js";
import { VideoSender, frameSource } from "../js/core/video-tx.js";
import { log, params, postResult } from "./pagelog.js";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const relay = params.get("relay");
const hash = params.get("hash");
const forceElement = params.get("element") === "1";
const checks = [];
const facts = {};
const check = (ok, what, x) => {
  checks.push({ ok: !!ok, what, x });
  log(`${ok ? "PASS" : "FAIL"} ${what}${x !== undefined ? "  " + JSON.stringify(x) : ""}`);
};
async function waitFor(fn, what, timeout = 20000) {
  const t0 = performance.now();
  for (;;) {
    let v;
    try {
      v = await fn();
    } catch {}
    if (v) return v;
    if (performance.now() - t0 > timeout) throw new Error(`timeout waiting for ${what}`);
    await sleep(100);
  }
}

/** What this engine can do with a camera track: which codecs really encode (not just isConfigSupported) and from which frame source. */
async function engineFacts() {
  facts.ua = navigator.userAgent;
  facts.caps = capabilities();
  facts.frameSource = frameSource();
  const stream = await navigator.mediaDevices.getUserMedia({ video: { width: { ideal: 1280 }, height: { ideal: 720 }, frameRate: { ideal: 30 } }, audio: false });
  const tr = stream.getVideoTracks()[0];
  facts.camera = { label: tr.label, settings: tr.getSettings(), getCapabilities: typeof tr.getCapabilities === "function" };
  facts.cameras = (await navigator.mediaDevices.enumerateDevices()).filter((d) => d.kind === "videoinput").length;
  facts.encode = {};
  for (const codec of ["h264", "av1", "h265"]) {
    const clone = tr.clone();
    let units = 0;
    let err = null;
    const s = new VideoSender({ track: clone, codec, fps: 30, bitrateKbps: 1500, onUnit: () => units++, onError: (e) => (err = String(e && e.message || e)) });
    try {
      await s.start();
      await sleep(2500);
      const st = s.getStats();
      facts.encode[codec] = { captured: st.captured, encoded: units, codec: st.codecString, frameSource: st.frameSource, err };
    } catch (e) {
      facts.encode[codec] = { err: String(e && e.message || e) };
    }
    s.stop();
    clone.stop();
  }
  stream.getTracks().forEach((x) => x.stop());
  log("facts " + JSON.stringify(facts));
  return Object.keys(facts.encode).find((c) => facts.encode[c].encoded > 3) || null;
}

async function main() {
  const codec = await engineFacts();
  check(true, "engine facts written down", { codec });
  const room = createRoom(relay, { name: "switch room", certHash: base64urlDecode(hash) });
  const obs = new RoomClient({ displayName: "Obs" });
  await obs.connect(room.link, "Obs");
  const camsAtObs = () => [...obs.streams.values()].filter((s) => s.ownerName === "Fox" && /^Webcam/.test(s.label)).length;

  localStorage.setItem("sss.settings.v1", JSON.stringify({ name: "Fox", lang: "en", autoWatch: false }));
  const frame = document.getElementById("app");
  frame.src = "../index.html";
  const W = await waitFor(() => frame.contentWindow && frame.contentWindow.__sss && frame.contentWindow.document.querySelector("#app").children.length && frame.contentWindow, "app boot");
  const D = W.document;
  const imp = (p) => W.eval(`import(${JSON.stringify(new URL(p, W.location.href).href)})`); // the iframe's own module instances (absolute: a relative one resolves against this page)
  const cap = await imp("./js/ui/capture.js");
  const rooms = await imp("./js/ui/rooms.js");
  if (forceElement) delete W.MediaStreamTrackProcessor; // read at share start (VideoSender.start), so this switches the frame source
  // the webcam starts with the stored codec (default H.264), as for a user: an engine that cannot really encode it must fall back by itself
  // instrument: every camera track (getUserMedia results, clones), slow getUserMedia / encoder probe on demand
  W.__tracks = [];
  W.__gumDelay = 0;
  W.__cfgDelay = 0;
  const md = W.navigator.mediaDevices;
  const gum = md.getUserMedia.bind(md);
  md.getUserMedia = async (c) => {
    const d = W.__gumDelay;
    const s = await gum(c);
    s.getTracks().forEach((t) => W.__tracks.push({ t, how: "gum" }));
    if (d) await sleep(d);
    return s;
  };
  const clone = W.MediaStreamTrack.prototype.clone;
  W.MediaStreamTrack.prototype.clone = function () {
    const c = clone.call(this);
    W.__tracks.push({ t: c, how: "clone" });
    return c;
  };
  if (W.VideoEncoder) {
    const ics = W.VideoEncoder.isConfigSupported.bind(W.VideoEncoder);
    W.VideoEncoder.isConfigSupported = async (cfg) => {
      if (W.__cfgDelay) await sleep(W.__cfgDelay);
      return ics(cfg);
    };
  }
  const toasts = [];
  setInterval(() => { for (const x of W.__sss.S.toasts) if (!toasts.includes(x.text)) toasts.push(x.text); }, 100);

  // join through the real dialog, pick up
  D.querySelector("#btn-create-join").click();
  const inp = await waitFor(() => D.querySelector("#add-link"), "join dialog");
  inp.value = room.link;
  inp.dispatchEvent(new W.Event("input", { bubbles: true }));
  await sleep(300);
  D.querySelector("#btn-join").click();
  await waitFor(() => W.__sss.S.rooms[0] && W.__sss.S.rooms[0].state === "joined", "joined");
  await rooms.pickUp(W.__sss.S.rooms[0]);
  await waitFor(() => D.querySelector("#btn-webcam") && !D.querySelector("#btn-webcam").disabled && D.querySelector("#btn-webcam").getAttribute("aria-disabled") !== "true", "webcam button usable", 15000);

  const live = () => W.__tracks.filter((x) => x.t.readyState !== "ended").map((x) => x.how);
  const shares = () => W.__sss.S.rooms[0].client.shares.length;
  const useCam = () => cap.useCamera(cap.cameras()[cap.cameras().length - 1]);
  const on = async () => {
    W.__gumDelay = 0;
    W.__cfgDelay = 0;
    D.querySelector("#btn-webcam").click();
    await waitFor(() => W.__sss.S.captures.some((c) => c.kind === "webcam" && c.state === "live" && c.dests.size && [...c.dests.values()].every((d) => d.share)), "webcam live");
    await waitFor(() => camsAtObs() === 1, "observer sees the webcam");
  };
  const off = () => D.querySelector("#btn-webcam").click();
  const settled = async (what) => {
    await sleep(4000);
    const st = { live: live(), shares: shares(), caps: W.__sss.S.captures.length, vids: D.querySelectorAll("video[data-frame-source]").length };
    let obsN = -1;
    try {
      await waitFor(() => camsAtObs() === 0, "relay drops it", 8000);
      obsN = 0;
    } catch {
      obsN = camsAtObs();
    }
    check(st.live.length === 0, `${what}: every camera track is ended`, st.live);
    check(st.shares === 0 && st.caps === 0 && st.vids === 0, `${what}: no share, no capture, no frame-source element`, st);
    check(obsN === 0, `${what}: the relay no longer lists the webcam`, obsN);
    W.__sss.S.rooms[0].client.stopShare();
    W.__tracks.forEach((x) => x.t.stop());
    await waitFor(() => camsAtObs() === 0, "clean slate", 8000).catch(() => {});
  };

  try {
    await on();
    const snd = W.__sss.S.rooms[0].client.shares[0].sender;
    const key = [...obs.streams.values()].find((s) => s.ownerName === "Fox" && /^Webcam/.test(s.label)).key;
    let frames = 0;
    obs.watch(key, { audio: false, onFrame: (f) => { frames++; try { f.close(); } catch {} } });
    await waitFor(() => frames > 5, "observer decodes the webcam", 20000).catch(() => {});
    obs.unwatch && obs.unwatch(key);
    check(snd.stats.encoded > 5 && frames > 5, "webcam live: the phone encodes and a viewer decodes it", { frameSource: snd.stats.frameSource, codec: snd.codec, encoded: snd.stats.encoded, fallbacks: snd.stats.codecFallbacks, decoded: frames });
    useCam(); await sleep(50); useCam(); await sleep(50); useCam();
    await sleep(5000);
    const mid = { shares: shares(), gum: live().filter((x) => x === "gum").length, obs: camsAtObs() };
    check(mid.shares === 1 && mid.gum === 1 && mid.obs === 1, "rapid switches leave one share, one open camera, one webcam at the relay", mid);
    off();
    await settled("rapid switches then off");

    await on();
    W.__gumDelay = 1500;
    const n = W.__tracks.length;
    useCam();
    await waitFor(() => W.__tracks.length > n, "camera opening");
    off();
    await settled("off during an in-flight camera open");

    await on();
    W.__cfgDelay = 1500;
    const nc = W.__tracks.filter((x) => x.how === "clone").length;
    useCam();
    await waitFor(() => W.__tracks.filter((x) => x.how === "clone").length > nc, "share restart starting");
    await sleep(200);
    off();
    await settled("off during an in-flight share restart");

    W.__cfgDelay = 1500;
    D.querySelector("#btn-webcam").click();
    await waitFor(() => W.__sss.S.captures.some((c) => c.kind === "webcam" && c.dests.size), "first start in flight");
    await sleep(200);
    off();
    await settled("off while the first start is in flight");
  } catch (e) {
    check(false, "exception " + (e && e.stack || e));
  }
  facts.toasts = toasts;
  obs.disconnect && obs.disconnect();
  const failed = checks.filter((c) => !c.ok).length;
  await postResult({ passed: checks.length - failed, failed, checks, facts });
}

main().catch(async (e) => {
  log("fatal " + (e && e.stack || e));
  await postResult({ passed: 0, failed: 1, fatal: String(e && e.stack || e), facts });
});

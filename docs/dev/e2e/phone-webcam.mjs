// Row 218: the webcam from a phone whose browser has no MediaStreamTrackProcessor on the main thread (iPhone / WebKit: the processor exists only in
// workers). SIMULATED in headless Chromium: the "phone" page deletes MediaStreamTrackProcessor and getDisplayMedia before the app loads, with phone
// emulation (mobile metrics, touch) and Chromium's fake camera. A real iPhone must still confirm (superdoc/features/website/phone.md). Video only.
//   usage: node docs/dev/e2e/phone-webcam.mjs <relay host:port> <certhash>
const W = new URL("../", import.meta.url).pathname;
const L = await import(W + "e2e-lib.mjs");
const [RELAY, HASH] = process.argv.slice(2).filter((a) => !a.startsWith("--"));
if (!RELAY || !HASH) throw new Error("usage: phone-webcam.mjs <relay host:port> <certhash>");
let failed = 0;
const check = (c, w, x = "") => { console.log(`${c ? "PASS" : "FAIL"} ${w}${x ? "  " + x : ""}`); if (!c) failed++; };
const section = (s) => console.log(`\n== ${s}`);
const sleep = L.sleep;
const site = await L.serveSite(0);

const HIDE_MSTP = "try { delete window.MediaStreamTrackProcessor; } catch {} try { delete MediaDevices.prototype.getDisplayMedia; } catch {} try { Object.defineProperty(window, 'documentPictureInPicture', { value: undefined }); } catch {}";
async function phonePage({ hide = HIDE_MSTP, extra = "", devices = 1 } = {}) {
  const PH = await L.openApp(site.url, { name: "Pia", settings: { autoWatch: false }, flags: [devices > 1 ? `--use-fake-device-for-media-stream=device-count=${devices}` : "--use-fake-device-for-media-stream"], viewport: [390, 844] });
  const P = PH.page;
  await PH.conn.send("Browser.grantPermissions", { permissions: ["videoCapture"], origin: new URL(site.url).origin }).catch(() => {});
  await P.addInitScript(hide + extra);
  await P.send("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 2, mobile: true, screenWidth: 390, screenHeight: 844 });
  await P.send("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 5 });
  await P.goto(site.url);
  await P.waitFor("window.__sss && document.querySelector('#app').children.length > 0", { what: "reload" });
  return PH;
}
const openDrawer = (P) => P.eval("(() => { const e = ['#btn-sidebar', '#btn-drawer'].map((s) => document.querySelector(s)).find((e) => e && e.getBoundingClientRect().width); e && e.click(); })()").then(() => sleep(400));
const sender = "__sss.S.rooms[0].client.shares.find((s) => s.sender).sender";

// Records every camera track (getUserMedia results and clones) and lets a run slow getUserMedia / the encoder probe down.
const INSTR = `(() => {
  window.__log = []; window.addEventListener("error", (e) => window.__log.push("err " + e.message));
  setInterval(() => { try { for (const x of window.__sss.S.toasts) if (!window.__log.includes("toast " + x.text)) window.__log.push("toast " + x.text); } catch {} }, 100);
  window.__tracks = []; window.__gumDelay = 0; window.__cfgDelay = 0;
  const md = navigator.mediaDevices, gum = md.getUserMedia.bind(md);
  md.getUserMedia = async (c) => { const d = window.__gumDelay; const s = await gum(c); s.getTracks().forEach((t) => window.__tracks.push({ t, how: "gum" })); if (d) await new Promise((r) => setTimeout(r, d)); return s; };
  const clone = MediaStreamTrack.prototype.clone;
  MediaStreamTrack.prototype.clone = function () { const c = clone.call(this); window.__tracks.push({ t: c, how: "clone" }); return c; };
  if (window.VideoEncoder) { const ics = VideoEncoder.isConfigSupported.bind(VideoEncoder); VideoEncoder.isConfigSupported = async (cfg) => { const d = window.__cfgDelay; if (d) await new Promise((r) => setTimeout(r, d)); return ics(cfg); }; }
})();`;
const CAP = "import('./js/ui/capture.js')";

async function switchOff(src, hide, link, A) {
  section(`camera switch, then off (${src} frame source, row 227)`);
  const PH = await phonePage({ hide, extra: INSTR, devices: 3 }); // Chromium's fake_device_1 delivers Y16, which no encoder takes: cameras 0 and 2 are used
  const P = PH.page;
  await openDrawer(P);
  await L.addRoomByLink(P, link);
  await L.waitJoined(P);
  await P.waitFor("!document.querySelector('#btn-webcam').disabled", { timeout: 15000, what: "webcam button enabled" });
  const nCams = await P.eval(`${CAP}.then((m) => m.cameras().length)`);
  check(nCams === 3, `three fake cameras listed`, String(nCams));
  const liveTracks = () => P.eval("window.__tracks.filter((x) => x.t.readyState !== 'ended').map((x) => x.how + ':' + x.t.label)");
  const shares = () => P.eval("__sss.S.rooms[0].client.shares.length");
  const camsAtAlice = () => A.page.eval("[...__sss.S.rooms[0].client.streams.values()].filter((s) => !s.self && s.ownerName === 'Pia' && /^Webcam/.test(s.label)).length");
  const useCam = (i) => P.eval(`${CAP}.then((m) => { m.useCamera(m.cameras()[${i ? 2 : 0}]); return 1; })`); // what the camera menu item / modal does
  const on = async () => {
    await P.eval("window.__gumDelay = 0; window.__cfgDelay = 0; 1");
    await P.click("#btn-webcam");
    await P.waitFor("__sss.S.captures.some((c) => c.kind === 'webcam' && c.state === 'live' && c.dests.size && [...c.dests.values()].every((d) => d.share))", { timeout: 20000, what: "webcam live" });
    await A.page.waitFor(`[...__sss.S.rooms[0].client.streams.values()].some((s) => s.ownerName === 'Pia' && /^Webcam/.test(s.label))`, { timeout: 20000, what: "Alice sees the webcam" });
  };
  const off = () => P.eval("(() => { const b = document.querySelector('#btn-webcam'); const was = b.getAttribute('aria-pressed') || b.className; b.click(); return was; })()");
  const settledOff = async (what) => {
    await sleep(4000); // longer than every delay a run sets: late getUserMedia results and late shares have arrived
    const live = await liveTracks();
    const st = await P.eval("({ shares: __sss.S.rooms[0].client.shares.length, caps: __sss.S.captures.length, vids: document.querySelectorAll('video[data-frame-source]').length, btn: document.querySelector('#btn-webcam').querySelector('.ms, span') ? document.querySelector('#btn-webcam').textContent.trim() : '' })");
    let alice = -1;
    try {
      await A.page.waitFor(`[...__sss.S.rooms[0].client.streams.values()].filter((s) => s.ownerName === 'Pia' && /^Webcam/.test(s.label)).length === 0`, { timeout: 8000, what: "relay drops the webcam" });
      alice = 0;
    } catch { alice = await camsAtAlice(); }
    check(live.length === 0, `${src}: ${what}: every camera track is ended`, JSON.stringify(live));
    check(st.shares === 0 && st.caps === 0 && st.vids === 0, `${src}: ${what}: no share, no capture, no frame-source element left`, JSON.stringify(st));
    check(alice === 0, `${src}: ${what}: the relay no longer lists the webcam (the viewer loses it)`, String(alice));
    // whatever a failed run left behind is cleared, so the next order starts clean
    await P.eval("__sss.S.rooms[0].client.stopShare(), window.__tracks.forEach((x) => x.t.stop()), 1");
    await A.page.waitFor(`[...__sss.S.rooms[0].client.streams.values()].filter((s) => s.ownerName === 'Pia' && /^Webcam/.test(s.label)).length === 0`, { timeout: 8000, what: "clean slate" }).catch(() => {});
  };

  // 1. switch, let it settle, switch back, settle: exactly one share and one live camera (plus its clone) at a time; then off
  await on();
  await useCam(1);
  await P.waitFor("window.__tracks.filter((x) => x.how === 'gum').length >= 2", { timeout: 10000, what: "second camera opened" });
  await sleep(2500);
  await useCam(0);
  await sleep(3000);
  const mid = { shares: await shares(), live: await liveTracks(), log: await P.eval("window.__log") };
  check(mid.shares === 1 && mid.live.filter((x) => x.startsWith("gum")).length === 1, `${src}: after two settled switches one share and one open camera`, JSON.stringify(mid));
  off();
  await settledOff("settled switches then off");

  // 2. three switches in a row without waiting (taps on the camera menu), then settle: still one share, one camera; then off
  await on();
  useCam(1); await sleep(50); useCam(0); await sleep(50); useCam(1);
  await sleep(5000);
  const mid2 = { shares: await shares(), live: await liveTracks(), alice: await camsAtAlice() };
  check(mid2.shares === 1 && mid2.live.filter((x) => x.startsWith("gum")).length === 1 && mid2.alice === 1, `${src}: rapid switches leave exactly one share, one open camera, one webcam at the viewer`, JSON.stringify(mid2));
  off();
  await settledOff("rapid switches then off");

  // 3. a rapid switch and an immediate off
  await on();
  useCam(0); await sleep(30); useCam(1); await sleep(30);
  off();
  await settledOff("rapid switch then immediate off");

  // 4. off while the new camera is still opening (slow getUserMedia, an iPhone)
  await on();
  await P.eval("window.__gumDelay = 1500; 1");
  const n4 = await P.eval("window.__tracks.length");
  useCam(0);
  await P.waitFor(`window.__tracks.length > ${n4}`, { timeout: 10000, what: "switch: camera opening" });
  off();
  await settledOff("off during an in-flight camera open");

  // 5. off while the switched share is still starting (slow encoder setup): the new camera is open, its share not yet returned
  await on();
  await P.eval("window.__cfgDelay = 1500; 1");
  const n5 = await P.eval("window.__tracks.filter((x) => x.how === 'clone').length");
  useCam(1);
  await P.waitFor(`window.__tracks.filter((x) => x.how === 'clone').length > ${n5}`, { timeout: 10000, what: "switch: new share starting" });
  await sleep(200);
  off();
  await settledOff("off during an in-flight share restart");

  // 6. off while the FIRST start is still starting (slow encoder setup)
  await P.eval("window.__cfgDelay = 1500; 1");
  await P.click("#btn-webcam");
  await P.waitFor("window.__sss.S.captures.some((c) => c.kind === 'webcam' && c.dests.size)", { timeout: 10000, what: "first start: share starting" });
  await sleep(200);
  const dis = await P.eval("document.querySelector('#btn-webcam').disabled");
  if (!dis) off(); else await P.eval(`${CAP}.then((m) => { m.stopWebcam(); return 1; })`);
  await settledOff("off while the first start is in flight");

  // 7. the camera ends on its own (another app takes it, iOS) right after a switch: a consistent off, not a ghost
  await on();
  useCam(0);
  await sleep(2500);
  await P.eval("window.__tracks.filter((x) => x.t.readyState === 'live').forEach((x) => { x.t.stop(); x.t.dispatchEvent(new Event('ended')); }), 1"); // what a lost device does to every clone
  await settledOff("the camera track ended by itself");
  check(PH.consoleErrors.length === 0, `${src}: no console errors`, PH.consoleErrors.slice(0, 3).join(" | "));
  await PH.close();
}

try {
  if (process.argv.includes("--switch-only")) {
    section("rooms");
    const A = await L.openApp(site.url, { name: "Alice" }); // auto-watch on: the viewer watches, so the phone really encodes
    await L.createRoom(A.page, { name: "cam room", server: RELAY, hash: HASH });
    await L.waitJoined(A.page);
    const link = await L.inviteLink(A.page);
    for (const [src, hide] of [["element", HIDE_MSTP], ["processor", ""]]) await switchOff(src, hide, link, A);
    await A.close();
    site.close();
    console.log(failed ? `\n${failed} FAILED` : "\nALL PASSED");
    process.exit(failed ? 1 : 0);
  }
  section("capability gate");
  const probe = (P) => P.eval(`import("./js/core/room-client.js").then((m) => { const c = m.capabilities(); return { tp: c.trackProcessor, fs: c.frameSource, cs: c.canShare, csS: c.canShareStream }; })`);
  const N = await L.openApp(site.url, { name: "Normal" });
  const pn = await probe(N.page);
  check(pn.tp === true && pn.fs === "processor" && pn.csS === true, "normal Chromium: frameSource is the track processor", JSON.stringify(pn));
  await N.close();
  const F = await phonePage();
  const pf = await probe(F.page);
  check(pf.tp === false && pf.fs === "element" && pf.cs === false && pf.csS === true, "no MediaStreamTrackProcessor: frames come from a <video>, a camera can be shared, a screen cannot", JSON.stringify(pf));
  await F.close();
  // Firefox for Android (release): no WebCodecs encoder. The user-agent is Firefox's on Android, so the reason names it (row 227).
  const FX_UA = "Mozilla/5.0 (Android 15; Mobile; rv:146.0) Gecko/146.0 Firefox/146.0";
  const NE = await phonePage({ extra: ` try { delete window.VideoEncoder; } catch {} try { Object.defineProperty(Navigator.prototype, "userAgent", { get: () => ${JSON.stringify(FX_UA)} }); } catch {}` });
  const pe = await probe(NE.page);
  check(pe.csS === false, "no VideoEncoder: a camera cannot be shared either", JSON.stringify(pe));

  section("rooms");
  const A = await L.openApp(site.url, { name: "Alice" });
  await L.createRoom(A.page, { name: "cam room", server: RELAY, hash: HASH });
  await L.waitJoined(A.page);
  const link = await L.inviteLink(A.page);

  await openDrawer(NE.page);
  await L.addRoomByLink(NE.page, link);
  await L.waitJoined(NE.page);
  await NE.page.waitFor("document.querySelector('#btn-webcam')", { what: "webcam button" });
  const dis = await NE.page.eval("(() => { const b = document.querySelector('#btn-webcam'); return { d: b.disabled, a: b.getAttribute('aria-disabled'), t: b.title }; })()");
  check(dis.a === "true" && /Firefox for Android/.test(dis.t) && /WebCodecs/.test(dis.t), "no VideoEncoder (Firefox for Android): the webcam button looks disabled and its title says why", JSON.stringify(dis));
  await NE.page.click("#btn-webcam");
  const tst = await NE.page.waitFor("__sss.S.toasts.map((x) => x.text).find((x) => /WebCodecs/.test(x))", { timeout: 5000, what: "reason toast" }).catch(() => "");
  check(/Firefox for Android/.test(tst) && (await NE.page.eval("__sss.S.captures.length")) === 0, "a tap on it shows the reason in a toast (a phone shows no tooltip) and starts nothing", tst);
  await NE.close();

  const PH = await phonePage();
  const P = PH.page;
  await openDrawer(P);
  await L.addRoomByLink(P, link);
  await L.waitJoined(P);
  await P.waitFor("document.querySelector('#btn-webcam')", { what: "webcam button" });
  await P.waitFor("!document.querySelector('#btn-webcam').disabled", { timeout: 15000, what: "webcam button enabled without MediaStreamTrackProcessor" });
  check(await P.eval("typeof MediaStreamTrackProcessor === 'undefined' && !!document.querySelector('#btn-noscreen')"), "phone: no MediaStreamTrackProcessor, screen button is the dimmed one, the Webcam button is enabled");

  section("webcam share from the element frame source");
  await P.click("#btn-webcam");
  await P.waitFor("__sss.S.rooms[0].client.shares.some((s) => s.sender)", { timeout: 20000, what: "webcam share started" });
  check(await P.eval(`${sender}.stats.frameSource === "element" && !!document.querySelector("video[data-frame-source]")`), "the sender reads frames from a hidden playsinline video element");
  await A.page.waitFor("__sss.S.rooms[0].watches.size === 1 || document.querySelector('.st-tile [data-watch]')", { timeout: 30000, what: "Alice sees the webcam tile" });
  if (await A.page.eval("__sss.S.rooms[0].watches.size === 0")) await A.page.click(".st-tile [data-watch]");
  await A.page.waitFor("__sss.S.rooms[0].watches.size === 1 && [...__sss.S.rooms[0].watches.values()][0].firstFrame", { timeout: 40000, what: "first frame decoded" });
  const w = () => A.page.eval("(() => { const r = __sss.S.rooms[0]; const k = [...r.watches.keys()][0]; const s = r.client.watchStats(k); return { decoded: s.decoded, w: s.width, h: s.height }; })()");
  const s1 = await w();
  await sleep(2000);
  const s2 = await w();
  check(s1.decoded >= 1 && s2.decoded > s1.decoded + 10 && s1.w > 0, "Alice decodes the phone's webcam and frames keep flowing", JSON.stringify([s1, s2]));
  const st = await P.eval(`(() => { const s = ${sender}.getStats(); return { captured: s.captured, encoded: s.encoded, key: s.keyframes, codec: s.codecString, w: s.width, h: s.height }; })()`);
  check(st.encoded > 10 && st.key >= 1 && /^avc1/.test(st.codec), "H.264 encoded with a keyframe", JSON.stringify(st));

  section("the frame size changes mid-share (phone rotated)");
  const before = await P.eval(`({ w: ${sender}.width, h: ${sender}.height, r: ${sender}.stats.reconfigures })`);
  await P.eval(`${sender}.track.applyConstraints({ width: { exact: 320 }, height: { exact: 240 } }).then(() => 1)`).catch((e) => console.log("applyConstraints:", e.message || e));
  await P.waitFor(`${sender}.stats.reconfigures > ${before.r}`, { timeout: 15000, what: "the encoder was reconfigured" }).catch(() => {});
  const after = await P.eval(`({ w: ${sender}.width, h: ${sender}.height, r: ${sender}.stats.reconfigures, enc: ${sender}.stats.encoded })`);
  await sleep(1500);
  const after2 = await P.eval(`${sender}.stats.encoded`);
  check(after.r > before.r && (after.w !== before.w || after.h !== before.h) && after2 > after.enc, "a new frame size reconfigures the encoder and the share keeps encoding", JSON.stringify({ before, after, after2 }));
  try {
    await A.page.waitFor("(() => { const r = __sss.S.rooms[0]; const k = [...r.watches.keys()][0]; const s = r.client.watchStats(k); return s.width === 320; })()", { timeout: 20000, what: "Alice decodes the new size" });
    check(true, "Alice decodes the new size");
  } catch { check(false, "Alice decodes the new size"); }

  section("no new frames (what a backgrounded iPhone page gets): the share stays sane");
  await P.eval(`(() => { window.__v = document.querySelector("video[data-frame-source]"); window.__v.pause(); window.__v.requestVideoFrameCallback = (cb) => { window.__held = cb; return 1; }; })()`); // callbacks stop firing; the pending one is held
  await sleep(1500);
  const enc1 = await P.eval(`${sender}.stats.encoded`);
  await sleep(2500);
  const enc2 = await P.eval(`${sender}.stats.encoded`);
  check(enc2 > enc1 && enc2 - enc1 < 10, "the keepalive keeps sending the last picture as keyframes only (a still picture, the share stays up)", `${enc1} -> ${enc2}`);
  await P.eval("(() => { delete window.__v.requestVideoFrameCallback; if (window.__held) window.__v.requestVideoFrameCallback(window.__held); document.dispatchEvent(new Event('visibilitychange')); })()");
  await P.waitFor(`!document.querySelector("video[data-frame-source]").paused`, { timeout: 10000, what: "playing again" });
  const c1 = await P.eval(`${sender}.stats.captured`);
  await sleep(1500);
  check((await P.eval(`${sender}.stats.captured`)) > c1 + 5, "back in the foreground the frames resume");

  section("stop cleans up");
  await P.eval(`window.__s = ${sender}; 1`);
  await P.click("#btn-webcam");
  await P.waitFor("__sss.S.rooms[0].client.shares.length === 0", { timeout: 10000, what: "share ended" });
  const gone = await P.eval(`({ vids: document.querySelectorAll("video[data-frame-source]").length, last: window.__s.lastFrame, stopped: window.__s.stopped, vfc: window.__s.vfcHandle, src: window.__v.srcObject, caps: __sss.S.captures.length })`);
  check(gone.vids === 0 && gone.last === null && gone.stopped && gone.vfc === null && gone.src === null && gone.caps === 0, "stop: the element is removed, its source cleared, the callback cancelled, the last frame closed, the camera released", JSON.stringify(gone));
  check(PH.consoleErrors.length === 0, "no console errors on the phone", PH.consoleErrors.slice(0, 3).join(" | "));
  await PH.close();

  // Row 227: after a camera switch the webcam went on streaming although the UI said it was off (iPhone). Every camera track the page ever got
  // (getUserMedia results and their clones) is recorded, getUserMedia and the encoder probe can be slowed down (a slow phone camera / encoder),
  // and every switch-and-off order is checked with both frame sources: after Off no track is live, no share runs, the relay no longer lists it.
  for (const [src, hide] of [["element", HIDE_MSTP], ["processor", ""]]) await switchOff(src, hide, link, A);
  await A.close();
} catch (e) {
  console.log("FAIL exception: " + (e.stack || e));
  failed++;
}
site.close();
console.log(failed ? `\n${failed} FAILED` : "\nALL PASSED");
process.exit(failed ? 1 : 0);

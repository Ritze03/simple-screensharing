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
async function phonePage({ hide = HIDE_MSTP, extra = "" } = {}) {
  const PH = await L.openApp(site.url, { name: "Pia", settings: { autoWatch: false }, flags: ["--use-fake-device-for-media-stream"], viewport: [390, 844] });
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

try {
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
  const NE = await phonePage({ extra: " try { delete window.VideoEncoder; } catch {}" });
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
  const dis = await NE.page.eval("(() => { const b = document.querySelector('#btn-webcam'); return { d: b.disabled, t: b.title }; })()");
  check(dis.d === true && /camera/i.test(dis.t) && !/MediaStreamTrackProcessor/.test(dis.t), "no VideoEncoder: the webcam button is disabled and says why", JSON.stringify(dis));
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
  await A.close();
} catch (e) {
  console.log("FAIL exception: " + (e.stack || e));
  failed++;
}
site.close();
console.log(failed ? `\n${failed} FAILED` : "\nALL PASSED");
process.exit(failed ? 1 : 0);

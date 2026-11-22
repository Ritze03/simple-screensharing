// Row 219: the browser's upload bandwidth mode defaults to Per-stream maximum on every device, and an older stored "absolute" (never chosen:
// the settings file is saved whole) is reset once, a later choice sticks. Real site UI, headless Chromium, desktop and phone emulation. Video only.
//   usage: node docs/dev/e2e/bw-default.mjs <relay host:port> <certhash>
const W = new URL("../", import.meta.url).pathname;
const L = await import(W + "e2e-lib.mjs");
const [RELAY, HASH] = process.argv.slice(2).filter((a) => !a.startsWith("--"));
if (!RELAY || !HASH) throw new Error("usage: bw-default.mjs <relay host:port> <certhash>");
let failed = 0;
const check = (c, w, x = "") => { console.log(`${c ? "PASS" : "FAIL"} ${w}${x ? "  " + x : ""}`); if (!c) failed++; };
const site = await L.serveSite(0);
const modeOf = (p) => p.eval("__sss.S.settings.bw.mode");
async function webcamModal(p, name, phone) {
  if (phone) { await p.eval("(() => { const e = ['#btn-sidebar', '#btn-drawer'].map((s) => document.querySelector(s)).find((e) => e && e.getBoundingClientRect().width); e && e.click(); })()"); await L.sleep(400); }
  await L.createRoom(p, { name, server: RELAY, hash: HASH });
  await L.waitJoined(p);
  await p.eval("__sss.S.modal = { kind: 'webcam', room: __sss.S.rooms[0].id }; __sss.render()");
  await p.waitFor("document.querySelector('#wc-kbps') || /Set by/i.test(document.body.innerText)", { what: "webcam modal bitrate row" });
}
for (const [label, opts] of [
  ["desktop, fresh profile", {}],
  ["phone, fresh profile", { viewport: [390, 844], phone: true }],
  ["desktop, old file with absolute", { settings: { bw: { mode: "absolute", total: 9000, floor: 3000 } } }],
  ["desktop, file with the marker and absolute", { settings: { bwDefault2: true, bw: { mode: "absolute", total: 9000, floor: 3000 } } }],
]) {
  console.log(`\n== ${label}`);
  const { phone, ...o } = opts;
  const A = await L.openApp(site.url, { name: "Ann", ...o });
  const p = A.page;
  if (phone) {
    await p.send("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 2, mobile: true });
    await p.send("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 5 });
  }
  const want = label.includes("marker") ? "absolute" : "per_stream";
  check((await modeOf(p)) === want, `mode is ${want}`);
  await webcamModal(p, "bw room", phone);
  const slider = await p.eval("!!document.querySelector('#wc-kbps')");
  check(slider === (want === "per_stream"), want === "per_stream" ? "the webcam bitrate slider is usable" : "absolute: bitrate is set by the budget (no slider)");
  await A.close();
}
site.close();
console.log(failed ? `\n${failed} FAILED` : "\nALL PASSED");
process.exit(failed ? 1 : 0);

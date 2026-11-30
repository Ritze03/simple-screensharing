// Screen-share resolution choice (Native / 1440p / 1080p / 720p) through the REAL site UI: the row in the Share menu's popover (OFF and LIVE) and in
// "All stream settings", real downscaling of what is encoded and sent (a second browser watches and reports the size it receives), a live switch,
// "never upscale", persistence over a reload, and the main Share button starting at once with the remembered choice. Video only (no audio).
//   usage: node docs/dev/e2e/resolution.mjs <relay host:port> <certhash>
//   env:   E2E_OUT = where the screenshots go (default /tmp/sss-e2e)
import { mkdirSync } from "node:fs";
const W = new URL("../", import.meta.url).pathname;
const L = await import(W + "e2e-lib.mjs");
const [RELAY, HASH] = process.argv.slice(2).filter((a) => !a.startsWith("--"));
if (!RELAY || !HASH) throw new Error("usage: resolution.mjs <relay host:port> <certhash>");
const OUT = (process.env.E2E_OUT || "/tmp/sss-e2e") + "/";
mkdirSync(OUT, { recursive: true });
let failed = 0;
const check = (c, w, x = "") => { console.log(`${c ? "PASS" : "FAIL"} ${w}${x ? "  " + x : ""}`); if (!c) failed++; };

const site = await L.serveSite(0);
const A = await L.openApp(site.url, { name: "Ann" });
const B = await L.openApp(site.url, { name: "Ben" });
const pa = A.page;
const pb = B.page;

/** The Resolution row of the open Share menu: `[{ text, on, disabled, title }]`, or null when the row is missing. */
const menuRes = () => pa.eval(`(() => {
  const lab = [...document.querySelectorAll('.menu.m-share .ml')].find((e) => /^(Resolution|Auflösung)$/i.test(e.innerText.trim()));
  if (!lab) return null;
  const seg = lab.nextElementSibling.querySelector('.seg');
  return { labels: [...document.querySelectorAll('.menu.m-share .ml')].map((e) => e.innerText.trim()),
    opts: [...seg.querySelectorAll('button')].map((b) => ({ text: b.innerText.trim(), on: b.classList.contains('on'), disabled: b.disabled, title: b.title })) };
})()`);
const menuHead = () => pa.eval(`(document.querySelector('.menu.m-share .mh small') || {}).innerText || ''`);
const openMenu = async () => {
  for (let i = 0; i < 4 && !(await pa.eval("!!document.querySelector('.menu.m-share')")); i++) {
    await pa.click("#btn-share ~ .caret");
    await pa.waitFor("document.querySelector('.menu.m-share')", { timeout: 3000, what: "share menu" }).catch(() => {});
  }
  await pa.waitFor("document.querySelector('.menu.m-share')", { what: "share menu" });
};
const closeMenu = async () => { await pa.eval("__sss.S.menu = null; __sss.render()"); await L.sleep(100); };
const pickTier = async (text) => {
  await pa.click({ js: `[...[...document.querySelectorAll('.menu.m-share .ml')].find((e) => /^(Resolution|Auflösung)$/i.test(e.innerText.trim())).nextElementSibling.querySelectorAll('.seg button')].find((b) => b.innerText.trim() === ${JSON.stringify(text)} || (${JSON.stringify(text)} === 'Native' && /^Native/.test(b.innerText.trim())))` });
  await L.sleep(150);
};
const stored = () => pa.eval(`(() => { try { return JSON.parse(localStorage.getItem("sss.settings.v1")).stream.resHeight; } catch { return "none"; } })()`);
const sent = async () => {
  const s = await pa.eval(`(() => { const c = __sss.S.captures.find((x) => x.state === 'live'); const d = c && [...c.dests.values()][0]; const e = d && d.share && d.share.sender; return e ? { w: e.width, h: e.height, enc: e.getStats().encoded } : null; })()`);
  return s;
};
const viewerSize = async () => { const w = (await L.watchStats(pb))[0]; return w && w.st ? { w: w.st.width, h: w.st.height, decoded: w.st.decoded, err: w.error } : null; };
const waitViewerSize = async (w, h, what) => {
  const t0 = Date.now();
  let v = null;
  while (Date.now() - t0 < 25000) {
    v = await viewerSize();
    if (v && v.w === w && v.h === h) break;
    await L.sleep(300);
  }
  check(v && v.w === w && v.h === h, `viewer receives ${w}x${h} (${what})`, JSON.stringify(v));
  // the stream keeps decoding at that size
  const d0 = (await viewerSize() || {}).decoded || 0;
  await L.sleep(1500);
  const d1 = (await viewerSize() || {}).decoded || 0;
  check(d1 - d0 >= 5, `viewer keeps decoding (${d1 - d0} frames in 1.5 s)`);
};
const waitLive = (what) => pa.waitFor("__sss.S.captures.some((c) => c.state === 'live' && [...c.dests.values()].some((d) => d.state === 'live'))", { timeout: 25000, what });

try {
  await L.createRoom(pa, { name: "res", server: RELAY, hash: HASH });
  await L.waitJoined(pa);
  await L.stubCapture(pa, { width: 1920, height: 1080, fps: 30 });
  const link = await L.inviteLink(pa);
  await L.addRoomByLink(pb, link, "res");
  await L.waitJoined(pb);

  console.log("\n== popover OFF: the row first (under the header), four choices, plain Native");
  check((await stored()) === "none" || (await stored()) === 0 || (await stored()) === undefined, "nothing stored yet / default Native", String(await stored()));
  await openMenu();
  let r = await menuRes();
  check(!!r, "the Resolution row exists");
  check(r && r.opts.map((o) => o.text).join("|") === "Native|1440p|1080p|720p", "options Native / 1440p / 1080p / 720p", r && r.opts.map((o) => o.text).join("|"));
  check(r && r.opts.every((o) => !o.disabled) && r.opts[0].text === "Native", "before sharing all four are offered, Native without a height");
  check(r && r.opts[0].on, "default is Native");
  const labels = r ? r.labels.map((x) => x.toLowerCase()) : []; // innerText is upper-cased by the menu's CSS
  check(labels.indexOf("resolution") === 0 && labels.indexOf("preset") === 1 && labels.indexOf("fps") === 2, "RESOLUTION is the first section, before PRESET and FPS", labels.join(" > "));
  check(await pa.eval(`(() => { const m = document.querySelector('.menu.m-share'); const k = [...m.children]; const i = k.findIndex((e) => e.classList.contains('ml')); return i === 1 && k[0].classList.contains('mh'); })()`), "the label sits directly under the header line");
  await pa.screenshot(OUT + "res_popover_off.png");

  console.log("\n== pick 720p, start through the popover (\"Share your screen\")");
  await pickTier("720p");
  r = await menuRes();
  check(r && r.opts[3].on && !r.opts[0].on, "720p is lit in the popover");
  check((await stored()) === 720, "stored in the settings as resHeight 720", String(await stored()));
  await pa.click({ js: "[...document.querySelectorAll('.menu.m-share .mi')].find((e) => /^screen_share/.test(e.innerText.trim()))" });
  await pa.waitFor("document.querySelector('#st-fps')", { what: "stream modal (staged)" });
  const modalRes = () => pa.eval(`(() => { const row = [...document.querySelectorAll('.crow')].find((e) => /^(Resolution|Auflösung)/.test(e.innerText.trim())); const seg = row && row.querySelector('.seg'); return seg ? [...seg.querySelectorAll('button')].map((b) => b.innerText.trim() + (b.classList.contains('on') ? '*' : '') + (b.disabled ? '!' : '')).join(' ') : null; })()`);
  let mr = await modalRes();
  check(mr === "Native · 1080p 720p*", "All stream settings (staged, source known): tiers not below the source are left out, Native names the source height", String(mr));
  check(await pa.eval(`(() => { const row = [...document.querySelectorAll('.crow')].find((e) => /^(Resolution|Auflösung)/.test(e.innerText.trim())); const card = row && row.closest('.gcard'); if (!card) return false; const rows = [...card.querySelectorAll('.crow')].map((e) => e.innerText.trim().split(/\\s+/)[0]); const h = (card.querySelector('h4') || {}).innerText || ''; return /^(Source|Quelle)$/i.test(h.trim()) && /^(Resolution|Auflösung)/.test(rows[1]); })()`), "the row sits in the Source card, directly under the screen row");
  await pa.screenshot(OUT + "res_modal_staged.png");
  await pa.waitFor("!document.querySelector('#btn-modal-go-live').disabled", { what: "go-live enabled" });
  await pa.click("#btn-modal-go-live");
  await waitLive("live at 720p");
  await L.watchFirst(pb);
  await waitViewerSize(1280, 720, "720p of a 1920x1080 source");
  await pb.screenshot(OUT + "res_viewer_720p.png");
  let s = await sent();
  check(s && s.w === 1280 && s.h === 720, "the sender's encoder runs at 1280x720", JSON.stringify(s));

  console.log("\n== popover LIVE: header shows the sent size, tiers not below the source are left out");
  await openMenu();
  const head = await menuHead();
  check(/1280×720/.test(head), "header shows the actually sent size", head);
  r = await menuRes();
  check(r && r.opts.map((o) => o.text).join("|") === "Native · 1080p|720p", "1080 source: [Native · 1080p] [720p], 1440p and 1080p not shown", JSON.stringify(r && r.opts.map((o) => o.text)));
  check(r && r.opts[1].on && !r.opts[0].on, "720p lit");
  check(r && r.labels[0].toLowerCase() === "resolution", "RESOLUTION at the top while live", r && r.labels.join(" > "));
  await pa.screenshot(OUT + "res_popover_live.png");

  console.log("\n== live switch to Native, then back to 720p");
  await pickTier("Native");
  await waitLive("live after switch");
  await closeMenu();
  await waitViewerSize(1920, 1080, "Native after the live switch");
  s = await sent();
  check(s && s.w === 1920 && s.h === 1080, "the sender's encoder now runs at 1920x1080", JSON.stringify(s));
  check((await stored()) === 0, "Native stored", String(await stored()));
  await openMenu();
  check(/1920×1080/.test(await menuHead()), "header shows 1920×1080 again", await menuHead());
  await pickTier("720p");
  await closeMenu();
  await L.sleep(500);
  await waitViewerSize(1280, 720, "720p again");

  console.log("\n== All stream settings while live shows the same choice");
  await openMenu();
  await pa.click({ js: "[...document.querySelectorAll('.menu.m-share .mi')].find((e) => /^tune/.test(e.innerText.trim()))" });
  await pa.waitFor("document.querySelector('#st-fps')", { what: "stream modal (live)" });
  mr = await modalRes();
  check(mr === "Native · 1080p 720p*", "live: 720p lit, larger tiers left out", String(mr));
  await pa.screenshot(OUT + "res_modal_live.png");
  await pa.eval("__sss.S.modal = null; __sss.render()");

  console.log("\n== stored 1440p on a 1080p source goes out native (never upscale); survives a reload; the main button asks nothing");
  await pa.eval("(() => { const c = __sss.S.captures.find((x) => x.state === 'live'); [...c.dests.keys()].forEach((id) => import('/simple-screensharing/js/ui/capture.js').then((m) => m.stopDest(c, id))); })()");
  await pa.waitFor("__sss.S.captures.length === 0", { what: "share stopped" });
  await openMenu();
  await pickTier("1440p");
  await closeMenu();
  check((await stored()) === 1440, "1440p stored", String(await stored()));
  await pa.send("Page.reload");
  await pa.waitFor("window.__sss && document.querySelector('#app').children.length > 0", { what: "reload" });
  check((await stored()) === 1440, "the choice survived the reload", String(await stored()));
  await L.waitJoined(pa, 0, 30000);
  await L.stubCapture(pa, { width: 1920, height: 1080, fps: 30 });
  await openMenu();
  r = await menuRes();
  check(r && r.opts[1].on, "after the reload the popover shows 1440p", JSON.stringify(r && r.opts.map((o) => o.text + (o.on ? "*" : ""))));
  await closeMenu();
  await pa.click("#btn-share");
  await waitLive("live at once from the main button");
  check(!(await pa.eval("!!document.querySelector('.modal, #btn-modal-go-live')")), "the main button went live with no extra question (no dialog)");
  s = await sent();
  check(s && s.w === 1920 && s.h === 1080, "1440p on a 1080p source is sent at native 1920x1080", JSON.stringify(s));
  await L.sleep(500);
  await openMenu();
  r = await menuRes();
  check(r && r.opts.map((o) => o.text + (o.on ? "*" : "")).join("|") === "Native · 1080p*|720p", "LIVE: stored 1440p is not effective and not shown, Native lit", JSON.stringify(r && r.opts.map((o) => o.text + (o.on ? "*" : ""))));
  check((await stored()) === 1440, "the stored 1440p is untouched", String(await stored()));
  check(/1920×1080/.test(await menuHead()), "header shows the sent 1920×1080", await menuHead());
  await closeMenu();

  console.log("\n== a bigger source: 1080p of a 2560x1440 source, main button");
  await pa.eval("(() => { const c = __sss.S.captures.find((x) => x.state === 'live'); [...c.dests.keys()].forEach((id) => import('/simple-screensharing/js/ui/capture.js').then((m) => m.stopDest(c, id))); })()");
  await pa.waitFor("__sss.S.captures.length === 0", { what: "share stopped" });
  await L.stubCapture(pa, { width: 2560, height: 1440, fps: 30 });
  await openMenu();
  await pickTier("1080p");
  await closeMenu();
  await pa.click("#btn-share");
  await waitLive("live 1080p of 1440p");
  await L.watchFirst(pb);
  await waitViewerSize(1920, 1080, "1080p of a 2560x1440 source");
  await openMenu();
  r = await menuRes();
  check(r && r.opts.map((o) => o.text + (o.on ? "*" : "")).join("|") === "Native · 1440p|1080p*|720p", "LIVE on a 1440 source: [Native · 1440p] [1080p] [720p], 1440p not shown as a tier", JSON.stringify(r && r.opts.map((o) => o.text + (o.on ? "*" : ""))));
  check(/1920×1080/.test(await menuHead()), "header shows 1920×1080", await menuHead());
  await closeMenu();
} catch (e) {
  console.log("ERROR", e && e.stack || e);
  failed++;
  try { await pa.screenshot(OUT + "res_error_a.png"); await pb.screenshot(OUT + "res_error_b.png"); } catch {}
} finally {
  await A.close();
  await B.close();
  site.close();
}
console.log(failed ? `\n${failed} FAILED` : "\nALL PASSED");
process.exit(failed ? 1 : 0);

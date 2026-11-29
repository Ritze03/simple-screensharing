// Dev-only: every browser the harness launches is registered here, so no exit path leaves one behind. A failed check, a thrown timeout, an
// uncaught exception or unhandled rejection, SIGINT/SIGTERM/SIGHUP and a normal exit all kill the browser's whole process group and remove its
// throwaway profile dir. Why: scripts that timed out left headless Chromiums (`--user-data-dir=<tmp>/sss-cdp-XXXXXX`) re-parented to systemd.
// Only a SIGKILL of node itself cannot be caught; the browsers are `detached` (own process group) so that one group kill reaches the renderers too.
import { rmSync } from "node:fs";

const live = new Set(); // { proc, dir }

function killOne({ proc, dir }) {
  try { process.kill(-proc.pid, "SIGKILL"); } catch { try { proc.kill("SIGKILL"); } catch {} }
  if (dir) try { rmSync(dir, { recursive: true, force: true }); } catch {}
}
export function reapAll() {
  for (const b of live) killOne(b);
  live.clear();
}
let installed = false;
function install() {
  if (installed) return;
  installed = true;
  process.on("exit", reapAll);
  for (const [sig, code] of [["SIGINT", 130], ["SIGTERM", 143], ["SIGHUP", 129]]) process.on(sig, () => { reapAll(); process.exit(code); });
  for (const ev of ["uncaughtException", "unhandledRejection"]) process.on(ev, (e) => { console.error(`${ev}: ${(e && e.stack) || e}`); reapAll(); process.exit(1); });
}
/** Register a spawned (detached) browser. `dir` = its profile dir to delete (pass null when the caller owns the dir). Returns `kill()` (idempotent). */
export function track(proc, dir) {
  install();
  const b = { proc, dir };
  live.add(b);
  return () => { live.delete(b); killOne(b); };
}

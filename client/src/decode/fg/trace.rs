//! `SSS_FG_TRACE=<file>` (dev aid): what each paint showed, to judge pacing and delay from outside.
//!
//! * `frame <decoded us> <pts us>`: a real frame taken over by the paint loop, with the time it came out of the decoder.
//! * `paint <now us> <content us> <g|r>`: the instant of the sender's timeline this paint shows, generated or real.
//!
//! All times but the content are wall clock. Joined with the compositor's frame callbacks (`WAYLAND_DEBUG=client`) this gives the content
//! step per displayed refresh and the delay from the decoder to the screen. The normal path writes the same lines, so both compare.
//! `Why a file and not the log:` 240 lines per second.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static OUT: OnceLock<Option<Mutex<BufWriter<File>>>> = OnceLock::new();

fn write(f: impl FnOnce(u128) -> String) {
    let out = OUT.get_or_init(|| std::env::var_os("SSS_FG_TRACE").and_then(|p| File::create(p).ok()).map(|f| Mutex::new(BufWriter::new(f))));
    if let Some(out) = out {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros());
        let mut w = out.lock().unwrap();
        let _ = writeln!(w, "{}", f(now));
        let _ = w.flush();
    }
}

pub(in crate::decode) fn frame(decoded_at: Instant, pts_us: u64) {
    write(|now| format!("frame {} {pts_us}", now.saturating_sub(decoded_at.elapsed().as_micros())));
}

pub(in crate::decode) fn paint(content_us: i64, generated: bool) {
    write(|now| format!("paint {now} {content_us} {}", if generated { 'g' } else { 'r' }));
}

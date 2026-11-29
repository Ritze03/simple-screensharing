//! The client's log file: every line the app logs (INFO and above, our crates only) is also
//! written to a file in the XDG state dir, so a crash inside a C library (a GPU driver abort, a
//! GStreamer plugin) leaves a trace. Rules, rotation and the never-log list: `superdoc/features/log-file.md`.
//!
//! Why an own file per process: two instances at once never share a file, and rotation needs no
//! locking. Why one `write` per line on the bare `File`: nothing is buffered in the process, so a
//! SIGABRT right after a line cannot lose it.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::fmt::MakeWriter;

/// Runs (a run = a file and its `.old` half) kept in the folder, the current one included.
const KEEP_RUNS: usize = 5;
/// One file's size; past it the file becomes `<name>.old` (replacing an older one) and a new one starts,
/// so a run is bounded to twice this.
const MAX_FILE_BYTES: u64 = 8 << 20;
const PREFIX: &str = "client-";

/// Where the logs go: `$SSS_CONFIG_HOME/state/simple-screensharing` when that scratch override is set
/// (rig, tests: never the real folder), else `$XDG_STATE_HOME/simple-screensharing`
/// (`~/.local/state/...`; on platforms without a state dir the local data dir).
pub fn log_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("SSS_CONFIG_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d).join("state"),
        _ => dirs::state_dir().or_else(dirs::data_local_dir)?,
    };
    Some(base.join("simple-screensharing"))
}

struct Inner {
    file: File,
    path: PathBuf,
    written: u64,
    max: u64,
}

/// The file sink.
pub struct LogFile {
    inner: Mutex<Inner>,
    home: Option<String>,
}

fn run_stem(name: &str) -> Option<&str> {
    let n = name.strip_suffix(".old").unwrap_or(name);
    n.starts_with(PREFIX).then(|| n.strip_suffix(".log")).flatten()
}

/// The file names to delete so that at most `keep` runs remain (names sort by start time).
fn stale(names: &[String], keep: usize) -> Vec<String> {
    let mut stems: Vec<&str> = names.iter().filter_map(|n| run_stem(n)).collect();
    stems.sort_unstable();
    stems.dedup();
    let drop: Vec<&str> = stems.iter().take(stems.len().saturating_sub(keep)).copied().collect();
    names.iter().filter(|n| run_stem(n).is_some_and(|s| drop.contains(&s))).cloned().collect()
}

/// Span fields are formatted once, by the stderr layer, with colour codes the file layer reuses.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for e in chars.by_ref() {
                if e.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

impl LogFile {
    /// Opens this run's file in `dir` (created) and removes the runs beyond [`KEEP_RUNS`].
    pub fn open(dir: &Path, pid: u32, unix_secs: u64) -> io::Result<Self> {
        Self::open_with(dir, pid, unix_secs, KEEP_RUNS, MAX_FILE_BYTES)
    }

    fn open_with(dir: &Path, pid: u32, unix_secs: u64, keep: usize, max: u64) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let names: Vec<String> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
        for n in stale(&names, keep.saturating_sub(1)) {
            let _ = std::fs::remove_file(dir.join(n));
        }
        let path = dir.join(format!("{PREFIX}{unix_secs:010}-{pid}.log"));
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let home = dirs::home_dir().map(|h| h.to_string_lossy().into_owned()).filter(|h| h.len() > 1);
        Ok(Self { inner: Mutex::new(Inner { file, path, written: 0, max }), home })
    }

    /// One complete line, one `write`. Failures are ignored: logging must never take the app down.
    fn line(&self, text: &str) {
        let mut text = strip_ansi(&crate::logbuf::redact(text.trim_end()));
        if let Some(home) = &self.home {
            text = text.replace(home.as_str(), "$HOME");
        }
        text.push('\n');
        let Ok(mut g) = self.inner.lock() else { return };
        let i = &mut *g;
        if i.written + text.len() as u64 > i.max {
            let old = i.path.with_extension("log.old");
            let _ = std::fs::rename(&i.path, &old);
            if let Ok(f) = OpenOptions::new().create(true).append(true).open(&i.path) {
                i.file = f;
                i.written = 0;
            }
        }
        if i.file.write_all(text.as_bytes()).is_ok() {
            i.written += text.len() as u64;
        }
    }
}

/// One event's text, filed on drop.
pub struct EventWriter<'a>(&'a LogFile, Vec<u8>);

impl io::Write for EventWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.1.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for EventWriter<'_> {
    fn drop(&mut self) {
        if !self.1.is_empty() {
            self.0.line(&String::from_utf8_lossy(&self.1));
        }
    }
}

impl<'a> MakeWriter<'a> for &'static LogFile {
    type Writer = EventWriter<'a>;
    fn make_writer(&'a self) -> EventWriter<'a> {
        EventWriter(self, Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn colour_codes_are_stripped() {
        assert_eq!(strip_ansi("room{\x1b[3mhandle\x1b[0m\x1b[2m=\x1b[0m1}: hi"), "room{handle=1}: hi");
    }

    #[test]
    fn stale_keeps_the_newest_runs_and_both_halves_go_together() {
        let all = names(&[
            "client-0000000001-1.log",
            "client-0000000001-1.log.old",
            "client-0000000002-2.log",
            "client-0000000003-3.log",
            "notes.txt",
        ]);
        let mut gone = stale(&all, 2);
        gone.sort();
        assert_eq!(gone, names(&["client-0000000001-1.log", "client-0000000001-1.log.old"]));
        assert!(stale(&all, 3).is_empty());
    }

    #[test]
    fn a_full_file_rolls_to_old_and_old_runs_are_pruned() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/logfile-test").join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        for n in 1..=4u64 {
            LogFile::open_with(&dir, 9, n, 2, 100).unwrap().line("x");
        }
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, names(&["client-0000000003-9.log", "client-0000000004-9.log"]));
        let f = LogFile::open_with(&dir, 9, 5, 2, 100).unwrap();
        for _ in 0..30 {
            f.line("0123456789");
        }
        assert!(dir.join("client-0000000005-9.log.old").exists());
        let size = |p: &str| std::fs::metadata(dir.join(p)).unwrap().len();
        assert!(size("client-0000000005-9.log") <= 100 && size("client-0000000005-9.log.old") <= 100);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

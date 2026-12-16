//! Talks to `win-install.ps1`: finds the script, starts it with Windows PowerShell 5.1 and turns its `-Progress json`
//! lines into [`Ev`]s. The script stays the only implementation of installing; this file only starts it, reads it and
//! can stop it (exactly the process tree it started, never by process name).
//!
//! Two stand-ins exist for tests on Linux: `SSS_SETUP_POWERSHELL` (path of `pwsh` for the real script, with
//! `SSS_SETUP_SCRIPT` and `SSS_SETUP_EXTRA_ARGS` for its test seams) and `SSS_SETUP_FAKE=1` (no script at all, see [`fake`]).

use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use serde_json::Value;

/// The script's own copy, compiled in: used for uninstalling offline and when GitHub cannot be reached.
pub const EMBEDDED_SCRIPT: &str = include_str!("../../win-install.ps1");
const RAW_URL: &str = "https://raw.githubusercontent.com/Ritze03/simple-screensharing/master/win-install.ps1";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Install,
    Update,
    Repair,
    Uninstall,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Update {
    #[default]
    Unchecked,
    Yes,
    No,
    Unknown,
}

/// The script's `-Status` answer.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub installed: bool,
    pub update: Update,
    pub desktop: bool,
    pub start: bool,
    pub running: bool,
    pub leftover_mb: u64,
    pub tools_ok: bool,
    pub install_dir: String,
}

/// What a script run reports. `Exit` is always the last message of a job.
#[derive(Clone, Debug)]
pub enum Ev {
    Status(Status),
    Step { id: String, started: bool, mb: f64 },
    Download { label: String, got: f64, total: f64 },
    Log(String),
    Admin { expected: bool },
    Shortcuts { desktop: bool, start: bool },
    Done { removed: bool },
    Error { code: String, text: String, old_ok: bool, free_gb: f64, need_gb: f64, drive: String },
    Exit(Option<i32>),
}

pub enum Op {
    Status { check: bool },
    Run { kind: Kind, shortcuts: Option<String> },
    Shortcuts(String),
    CleanDownloads,
}

pub struct Job {
    pub rx: mpsc::Receiver<Ev>,
    kill: Box<dyn Fn() + Send + Sync>,
}

impl Job {
    /// Stops the run: the whole process tree it started.
    pub fn cancel(&self) {
        (self.kill)();
    }
}

pub type Repaint = Arc<dyn Fn() + Send + Sync>;

pub fn fake_mode() -> bool {
    std::env::var_os("SSS_SETUP_FAKE").is_some()
}

// ---------------------------------------------------------------------------------------------------------------------
// The script file
// ---------------------------------------------------------------------------------------------------------------------

/// The number in the script's `# sss-script-api: N` line (0 = none).
pub fn script_api(text: &str) -> u32 {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("# sss-script-api:"))
        .and_then(|r| r.trim().split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse().ok()))
        .unwrap_or(0)
}

/// Whether a downloaded script may be used instead of the embedded one: it looks like the script and speaks at least the
/// interface this program needs (an older one, from a branch that never got the new switches, would fail on them).
pub fn usable(fetched: &str) -> bool {
    (5_000..2_000_000).contains(&fetched.len()) && fetched.contains("Invoke-SssInstall") && script_api(fetched) >= script_api(EMBEDDED_SCRIPT)
}

pub struct Prepared {
    pub path: PathBuf,
    pub fetched: bool,
}

/// Puts the script to run into a private temp folder: the current one from GitHub `master` if that works, else the
/// embedded copy. The fetch uses `curl.exe` that ships with Windows 10 (1803) and 11, so no TLS code is linked in here.
pub fn prepare() -> Prepared {
    if let Some(p) = std::env::var_os("SSS_SETUP_SCRIPT") {
        return Prepared { path: p.into(), fetched: false };
    }
    let dir = std::env::temp_dir().join(format!("sss-setup-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("win-install.ps1");
    let _ = std::fs::write(&path, EMBEDDED_SCRIPT);
    let url = std::env::var("SSS_SETUP_FETCH_URL").unwrap_or_else(|_| RAW_URL.to_owned());
    let got = dir.join("fetched.ps1");
    let curl = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join(r"System32\curl.exe")
    } else {
        PathBuf::from("curl")
    };
    let mut cmd = Command::new(curl);
    cmd.args(["--fail", "--silent", "--location", "--max-time", "12", "--output"]).arg(&got).arg(&url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    no_window(&mut cmd);
    let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
    if ok {
        if let Ok(text) = std::fs::read_to_string(&got) {
            if usable(&text) && std::fs::rename(&got, &path).is_ok() {
                return Prepared { path, fetched: true };
            }
        }
    }
    Prepared { path, fetched: false }
}

/// Deletes what [`prepare`] made.
pub fn cleanup() {
    let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("sss-setup-{}", std::process::id())));
}

fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flashes up
    }
    let _ = cmd;
}

// ---------------------------------------------------------------------------------------------------------------------
// Starting a run
// ---------------------------------------------------------------------------------------------------------------------

/// The argument list (one element per argument: paths with spaces or letters like "ö" are never glued into a string).
pub fn script_args(script: &Path, op: &Op) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"].iter().map(OsString::from).collect();
    a.push(script.as_os_str().to_owned());
    a.extend(["-Progress", "json"].map(OsString::from));
    let s = |x: &str| OsString::from(x);
    match op {
        Op::Status { check } => {
            a.push(s("-Status"));
            if *check {
                a.push(s("-Check"));
            }
        }
        Op::Run { kind, shortcuts } => {
            match kind {
                Kind::Repair => a.push(s("-Repair")),
                Kind::Uninstall => a.push(s("-Remove")),
                Kind::Install | Kind::Update => {}
            }
            if let (Some(sc), true) = (shortcuts, *kind != Kind::Uninstall) {
                a.extend([s("-Shortcuts"), s(sc)]);
            }
        }
        Op::Shortcuts(sc) => a.extend([s("-ShortcutsOnly"), s("-Shortcuts"), s(sc)]),
        Op::CleanDownloads => a.push(s("-CleanDownloads")),
    }
    if let Ok(extra) = std::env::var("SSS_SETUP_EXTRA_ARGS") {
        a.extend(extra.split_whitespace().map(OsString::from)); // test seams: -ApiBase, -InstallDir, ...
    }
    a
}

fn powershell() -> PathBuf {
    if let Some(p) = std::env::var_os("SSS_SETUP_POWERSHELL") {
        return p.into();
    }
    // By full path: no PATH lookup, so nothing else named powershell.exe can be picked up.
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// Starts `op`. Never blocks; `repaint` wakes the UI after every message.
pub fn start(op: Op, script: &Path, repaint: Repaint) -> Job {
    let (tx, rx) = mpsc::channel();
    if fake_mode() {
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        std::thread::spawn(move || fake::run(op, tx, repaint, c2));
        return Job { rx, kill: Box::new(move || cancel.store(true, Ordering::SeqCst)) };
    }
    let args = script_args(script, &op);
    let killer: Arc<Mutex<Option<Killer>>> = Arc::new(Mutex::new(None));
    let k2 = killer.clone();
    std::thread::spawn(move || run_script(args, tx, repaint, k2));
    Job {
        rx,
        kill: Box::new(move || {
            if let Some(k) = killer.lock().unwrap().as_ref() {
                k.kill();
            }
        }),
    }
}

fn run_script(args: Vec<OsString>, tx: mpsc::Sender<Ev>, repaint: Repaint, killer: Arc<Mutex<Option<Killer>>>) {
    let send = move |tx: &mpsc::Sender<Ev>, e: Ev| {
        let _ = tx.send(e);
        repaint();
    };
    let mut cmd = Command::new(powershell());
    cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    no_window(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // own group, so cancelling kills the tree and nothing else
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            send(&tx, Ev::Error { code: "other".into(), text: format!("@start:{e}"), old_ok: true, free_gb: 0.0, need_gb: 0.0, drive: String::new() });
            send(&tx, Ev::Exit(None));
            return;
        }
    };
    *killer.lock().unwrap() = Some(Killer::new(&child));
    let readers: Vec<_> = [child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>), child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>)]
        .into_iter()
        .flatten()
        .map(|r| {
            let tx = tx.clone();
            let send = send.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(r);
                let mut buf = Vec::new();
                while let Ok(n) = r.read_until(b'\n', &mut buf) {
                    if n == 0 {
                        break;
                    }
                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_owned();
                    buf.clear();
                    if let Some(e) = parse_line(&line) {
                        send(&tx, e);
                    }
                }
            })
        })
        .collect();
    let code = child.wait().ok().and_then(|s| s.code());
    for r in readers {
        let _ = r.join();
    }
    *killer.lock().unwrap() = None;
    send(&tx, Ev::Exit(code));
}

/// One output line to an event. A line that is not one of the script's JSON objects is plain output (a tool's, such as
/// cargo's) and goes to the log; an object of an unknown kind is ignored, so a newer script does not break this program.
pub fn parse_line(line: &str) -> Option<Ev> {
    if line.trim().is_empty() {
        return None;
    }
    let Some(v) = line.starts_with('{').then(|| serde_json::from_str::<Value>(line).ok()).flatten().filter(|v| v.get("sss").is_some()) else {
        return Some(Ev::Log(line.to_owned()));
    };
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let b = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    let n = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    match v.get("ev")?.as_str()? {
        "log" => Some(Ev::Log(s("text"))),
        "step" => Some(Ev::Step { id: s("id"), started: s("state") == "start", mb: n("mb") }),
        "download" => Some(Ev::Download { label: s("label"), got: n("got"), total: n("total") }),
        "admin" => Some(Ev::Admin { expected: s("state") == "expected" }),
        "shortcuts" => Some(Ev::Shortcuts { desktop: b("desktop"), start: b("start") }),
        "done" => Some(Ev::Done { removed: b("removed") }),
        "error" => Some(Ev::Error { code: s("code"), text: s("text"), old_ok: b("old_ok"), free_gb: n("free_gb"), need_gb: n("need_gb"), drive: s("drive") }),
        "status" => Some(Ev::Status(Status {
            installed: b("installed"),
            update: match s("update").as_str() {
                "yes" => Update::Yes,
                "no" => Update::No,
                "unknown" => Update::Unknown,
                _ => Update::Unchecked,
            },
            desktop: b("desktop"),
            start: b("start"),
            running: b("running"),
            leftover_mb: n("leftover_mb") as u64,
            tools_ok: b("tools_ok"),
            install_dir: s("install_dir"),
        })),
        _ => None, // "hello" and anything newer
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Stopping exactly what was started
// ---------------------------------------------------------------------------------------------------------------------

/// Kills the script's process tree. Windows: a job object (the child is put in it right after it starts; the job also kills
/// the tree if this program dies). Unix (tests): the child's own process group.
struct Killer {
    #[cfg(windows)]
    job: isize,
    #[cfg(unix)]
    pgid: i32,
}

#[cfg(windows)]
impl Killer {
    fn new(child: &std::process::Child) -> Self {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::*;
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const _, std::mem::size_of_val(&info) as u32);
            AssignProcessToJobObject(job, child.as_raw_handle() as _);
            Killer { job: job as isize }
        }
    }
    fn kill(&self) {
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.job as _, 1);
        }
    }
}

#[cfg(unix)]
impl Killer {
    fn new(child: &std::process::Child) -> Self {
        Killer { pgid: child.id() as i32 }
    }
    fn kill(&self) {
        unsafe {
            libc::kill(-self.pgid, libc::SIGKILL);
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The fake script (SSS_SETUP_FAKE=1)
// ---------------------------------------------------------------------------------------------------------------------

pub mod fake {
    //! Stands in for the script so every state can be shown on Linux. Settings (environment):
    //! `SSS_SETUP_FAKE_INSTALLED=1` (default 0), `_UPDATE=1` (an update is available), `_FAIL=network|build|disk|running|admin`
    //! (what goes wrong in the next run; `admin` only shows the permission prompt for a few seconds), `_SPEED=2` (times faster),
    //! `_TOOLS=1` (the build tools are already there), `_LEFTOVER=N` (MB of kept downloads).
    use super::*;
    use std::time::Duration;

    fn env(k: &str) -> Option<String> {
        std::env::var(format!("SSS_SETUP_FAKE_{k}")).ok().filter(|v| !v.is_empty())
    }
    fn flag(k: &str) -> bool {
        env(k).is_some_and(|v| v != "0")
    }
    fn speed() -> f64 {
        env("SPEED").and_then(|v| v.parse().ok()).unwrap_or(1.0)
    }

    /// Sleeps `secs / speed`; false when cancelled meanwhile.
    fn nap(secs: f64, cancel: &AtomicBool) -> bool {
        let end = std::time::Instant::now() + Duration::from_secs_f64(secs / speed());
        while std::time::Instant::now() < end {
            if cancel.load(Ordering::SeqCst) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        !cancel.load(Ordering::SeqCst)
    }

    const IDS: [&str; 5] = ["source", "tools", "video", "build", "install"];
    // simulated seconds per step: a first install, and a quick one
    const FULL: [(f64, f64); 5] = [(12.0, 1.5), (250.0, 5.0), (90.0, 3.0), (0.0, 7.0), (0.0, 2.0)];
    const QUICK: [(f64, f64); 5] = [(12.0, 1.5), (0.0, 1.0), (0.0, 1.0), (0.0, 6.0), (0.0, 2.0)];
    const SAMPLE: [&[&str]; 5] = [
        &["Looking for the newest version...", "Downloading the source (4c1e9a7)..."],
        &["Setting up the compiler (MinGW-w64, about 110 MB download)...", "  unpacking the compiler...", "Setting up Rust 1.96.1 (about 140 MB download)..."],
        &["Setting up GStreamer (about 90 MB download)...", "  unpacking GStreamer (this takes a minute)..."],
        &["Building simple-screensharing...", "   Compiling proc-macro2", "   Compiling serde", "   Compiling tokio", "   Compiling rustls", "   Compiling quinn", "   Compiling egui", "   Compiling gstreamer"],
        &["Installing to the install folder", "Checking the Microsoft Visual C++ runtime..."],
    ];

    pub fn run(op: Op, tx: mpsc::Sender<Ev>, repaint: Repaint, cancel: Arc<AtomicBool>) {
        let send = |e: Ev| {
            let _ = tx.send(e);
            repaint();
        };
        let installed = flag("INSTALLED");
        match op {
            Op::Status { check } => {
                nap(if check { 1.2 } else { 0.4 }, &cancel);
                let tools_ok = installed || flag("TOOLS");
                send(Ev::Status(Status {
                    installed,
                    update: if !check { Update::Unchecked } else if flag("UPDATE") { Update::Yes } else { Update::No },
                    desktop: installed,
                    start: installed,
                    running: false,
                    leftover_mb: env("LEFTOVER").and_then(|v| v.parse().ok()).unwrap_or(0),
                    tools_ok,
                    install_dir: if cfg!(windows) { r"C:\fake\simple-screensharing".into() } else { "/nonexistent/simple-screensharing".into() },
                }));
            }
            Op::Shortcuts(s) => {
                nap(0.4, &cancel);
                send(Ev::Shortcuts { desktop: s.contains("desktop"), start: s.contains("start") });
                send(Ev::Done { removed: false });
            }
            Op::CleanDownloads => {
                nap(0.3, &cancel);
                send(Ev::Done { removed: false });
            }
            Op::Run { kind, .. } => {
                let fail = env("FAIL").unwrap_or_default();
                let error = |code: &str, text: &str| Ev::Error { code: code.into(), text: text.into(), old_ok: installed, free_gb: 4.2, need_gb: 7.0, drive: "C:\\".into() };
                if kind == Kind::Uninstall {
                    send(Ev::Step { id: "remove".into(), started: true, mb: 0.0 });
                    if !nap(2.0, &cancel) {
                        return send(Ev::Exit(None));
                    }
                    send(Ev::Done { removed: true });
                    return send(Ev::Exit(Some(0)));
                }
                match fail.as_str() {
                    "disk" => {
                        nap(0.6, &cancel);
                        send(error("disk", "Not enough free disk space on the drive of %LOCALAPPDATA%: 4.2 GB free, about 7 GB needed. Nothing was changed."));
                        return send(Ev::Exit(Some(1)));
                    }
                    "running" => {
                        nap(0.6, &cancel);
                        send(error("running", "simple-screensharing is running. Close it (also from the tray) and run this again. Nothing was changed."));
                        return send(Ev::Exit(Some(1)));
                    }
                    _ => {}
                }
                let steps = if kind == Kind::Install && !flag("TOOLS") && !installed { FULL } else { QUICK };
                for (i, (mb, secs)) in steps.iter().enumerate() {
                    send(Ev::Step { id: IDS[i].into(), started: true, mb: *mb });
                    let ticks = (secs * 10.0) as usize;
                    let lines = SAMPLE[i];
                    for t in 0..ticks {
                        if !nap(0.1, &cancel) {
                            return send(Ev::Exit(None));
                        }
                        let f = (t + 1) as f64 / ticks as f64;
                        if *mb > 0.0 {
                            send(Ev::Download { label: format!("step {i}"), got: mb * f * 1_048_576.0, total: mb * 1_048_576.0 });
                        }
                        let li = (t * lines.len()) / ticks;
                        if t == 0 || (t * lines.len()) % ticks < lines.len() {
                            send(Ev::Log(lines[li].to_owned()));
                        }
                        if fail == "network" && i == 1 && f > 0.6 {
                            send(Ev::Log("  Rust: connection closed early; retrying (8 of 8)...".into()));
                            send(error("network", "Download of Rust failed after 8 tries."));
                            return send(Ev::Exit(Some(1)));
                        }
                        if fail == "build" && i == 3 && f > 0.6 {
                            send(Ev::Log("error: linking with `gcc` failed: exit code: 1".into()));
                            send(error("build", "The build failed (cargo exit code 101, see the messages above). Nothing was changed."));
                            return send(Ev::Exit(Some(1)));
                        }
                        if i == 4 && fail == "admin" && t == 0 {
                            send(Ev::Admin { expected: true });
                            if !nap(4.0, &cancel) {
                                return send(Ev::Exit(None));
                            }
                            send(Ev::Admin { expected: false });
                        }
                    }
                    send(Ev::Step { id: IDS[i].into(), started: false, mb: 0.0 });
                }
                send(Ev::Done { removed: false });
                send(Ev::Exit(Some(0)));
                return;
            }
        }
        send(Ev::Exit(Some(0)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_become_events() {
        assert!(matches!(parse_line(r#"{"sss":1,"ev":"step","id":"build","state":"start"}"#), Some(Ev::Step { started: true, .. })));
        assert!(matches!(parse_line(r#"{"sss":1,"ev":"error","code":"disk","text":"x","free_gb":4.2,"need_gb":7}"#), Some(Ev::Error { .. })));
        assert!(parse_line(r#"{"sss":1,"ev":"from-the-future","x":1}"#).is_none(), "unknown events are ignored");
        assert!(matches!(parse_line(r#"{"sss":1,"ev":"step","id":"x","state":"start","new_field":[1]}"#), Some(Ev::Step { .. })), "unknown fields too");
        assert!(matches!(parse_line("   Compiling serde v1"), Some(Ev::Log(_))), "plain output is log");
        assert!(matches!(parse_line(r#"{"not":"ours"}"#), Some(Ev::Log(_))));
        assert!(parse_line("").is_none());
    }

    #[test]
    fn script_api_number() {
        assert!(script_api(EMBEDDED_SCRIPT) >= 2);
        assert_eq!(script_api("x\n# sss-script-api: 7   (note)\n"), 7);
        assert!(!usable("short"));
        assert!(!usable(&format!("Invoke-SssInstall {}", "#".repeat(6000))), "no api line: too old");
        assert!(usable(EMBEDDED_SCRIPT));
    }

    /// The script fetch: a good download wins, a bad or missing one falls back to the embedded copy. (One test, because it
    /// sets an environment variable; it needs `curl`, which the Windows 10/11 this runs on also has.)
    #[test]
    fn fetch_and_fallback() {
        let dir = std::env::temp_dir().join(format!("sss-setup-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let try_url = |url: &str| {
            unsafe { std::env::set_var("SSS_SETUP_FETCH_URL", url) };
            let p = prepare();
            let text = std::fs::read_to_string(&p.path).unwrap();
            cleanup();
            (p.fetched, text)
        };
        let newer = format!("{EMBEDDED_SCRIPT}\n# a newer copy\n");
        std::fs::write(dir.join("good.ps1"), &newer).unwrap();
        let (fetched, text) = try_url(&format!("file://{}", dir.join("good.ps1").display()));
        assert!(fetched && text == newer, "a usable download is used");
        std::fs::write(dir.join("bad.ps1"), "<html>not found</html>").unwrap();
        let (fetched, text) = try_url(&format!("file://{}", dir.join("bad.ps1").display()));
        assert!(!fetched && text == EMBEDDED_SCRIPT, "a page that is not the script is ignored");
        let old = EMBEDDED_SCRIPT.replace("# sss-script-api:", "# old-api:");
        std::fs::write(dir.join("old.ps1"), old).unwrap();
        let (fetched, text) = try_url(&format!("file://{}", dir.join("old.ps1").display()));
        assert!(!fetched && text == EMBEDDED_SCRIPT, "a script without the needed interface is ignored");
        let (fetched, text) = try_url("file:///nonexistent/win-install.ps1");
        assert!(!fetched && text == EMBEDDED_SCRIPT, "offline: the embedded copy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn arguments_stay_separate() {
        let a = script_args(Path::new(r"C:\Users\Jörg Müller\sss\win-install.ps1"), &Op::Run { kind: Kind::Repair, shortcuts: Some("desktop,start".into()) });
        assert_eq!(a[4], "-File");
        assert_eq!(a[5], OsString::from(r"C:\Users\Jörg Müller\sss\win-install.ps1"));
        let tail: Vec<_> = a[6..].iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(tail, ["-Progress", "json", "-Repair", "-Shortcuts", "desktop,start"]);
    }
}

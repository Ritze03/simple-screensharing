//! The setup window's state machine. It mirrors the approved mockup: Home (not installed), Installed, Prog (a run in
//! progress), Done, Fail, Running (app open), Space (disk), Ask (uninstall question), Removed.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::backend::{self, Ev, Job, Kind, Op, Repaint, Status, Update};
use crate::i18n::Lang;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    Loading,
    Home,
    Installed,
    Prog,
    Done,
    Fail,
    Running,
    Space,
    Ask,
    Removed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Note {
    StoppedInstall,
    StoppedOther,
    Wiped,
    Leftover(u64),
}

/// One of the five lines of a run.
#[derive(Clone, Default)]
pub struct StepState {
    pub done: bool,
    /// Expected size of the step's downloads in MB (0 = unknown / none).
    pub hint_mb: f64,
    /// Bytes seen per download label: (got, total).
    pub dl: Vec<(String, f64, f64)>,
}

impl StepState {
    /// (done MB, total MB) when the step downloads something.
    pub fn mb(&self) -> Option<(f64, f64)> {
        let got: f64 = self.dl.iter().map(|d| d.1).sum::<f64>() / 1_048_576.0;
        let seen: f64 = self.dl.iter().map(|d| d.2).sum::<f64>() / 1_048_576.0;
        let total = if self.dl.len() == 1 && seen > 0.0 { seen } else { self.hint_mb };
        (total > 0.0).then(|| (got.min(total), total))
    }
}

pub struct Prog {
    pub kind: Kind,
    /// First install with fresh tools: the long list of step names.
    pub full: bool,
    pub current: usize,
    pub steps: [StepState; 5],
    pub perm: bool,
    pub modal: bool,
    pub open: bool,
    pub started: Instant,
    pub log: Vec<String>,
    /// Frozen state for `SSS_SETUP_SHOW`: the timer text and the fraction of the current download.
    pub frozen: Option<u64>,
    pub stopping: bool,
}

impl Prog {
    fn new(kind: Kind, full: bool) -> Self {
        Prog { kind, full, current: 0, steps: Default::default(), perm: false, modal: false, open: false, started: Instant::now(), log: Vec::new(), frozen: None, stopping: false }
    }
    pub fn elapsed(&self) -> u64 {
        self.frozen.unwrap_or_else(|| self.started.elapsed().as_secs())
    }
    /// The final swap cannot be stopped.
    pub fn last_step(&self) -> bool {
        self.current >= 4
    }
}

#[derive(Clone, Default)]
pub struct FailInfo {
    pub code: String,
    pub text: String,
    pub old_ok: bool,
    pub free_gb: f64,
    pub need_gb: f64,
    pub drive: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Status,
    UpdateCheck,
    Run(Kind),
    Shortcuts,
    Clean,
}

pub struct App {
    pub lang: Lang,
    pub screen: Screen,
    pub kind: Kind,
    pub status: Status,
    pub want_desktop: bool,
    pub want_start: bool,
    /// "Added" / "Removed" next to the shortcut boxes of the Installed screen.
    pub sc_msg: [Option<bool>; 2],
    sc_pending: usize,
    pub note: Option<Note>,
    pub prog: Prog,
    pub fail: FailInfo,
    pub copied_at: Option<Instant>,
    pub fail_open: bool,
    pub closing: bool,
    pub script: Option<PathBuf>,
    prep_rx: Option<mpsc::Receiver<backend::Prepared>>,
    job: Option<(JobKind, Job)>,
    terminal: bool,
    check_next: bool,
    repaint: Repaint,
    /// A pending first status request waits for the script.
    pub show: Option<String>,
    /// An action a note's button asked for; the UI applies it after drawing.
    pub pending_act: Option<crate::ui::Act>,
}

impl App {
    pub fn new(lang: Lang, repaint: Repaint) -> Self {
        let (tx, rx) = mpsc::channel();
        let rp = repaint.clone();
        if backend::fake_mode() {
            let _ = tx.send(backend::Prepared { path: PathBuf::new(), fetched: false });
        } else {
            std::thread::spawn(move || {
                let p = backend::prepare();
                let _ = tx.send(p);
                rp();
            });
        }
        let mut app = App {
            lang,
            screen: Screen::Loading,
            kind: Kind::Install,
            status: Status::default(),
            want_desktop: true,
            want_start: true,
            sc_msg: [None; 2],
            sc_pending: 0,
            note: None,
            prog: Prog::new(Kind::Install, true),
            fail: FailInfo::default(),
            copied_at: None,
            fail_open: false,
            closing: false,
            script: None,
            prep_rx: Some(rx),
            job: None,
            terminal: false,
            check_next: false,
            repaint,
            show: std::env::var("SSS_SETUP_SHOW").ok().filter(|v| !v.is_empty()),
            pending_act: None,
        };
        if let Some(s) = app.show.clone() {
            app.show_state(&s);
        }
        app
    }

    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    fn start(&mut self, jk: JobKind, op: Op) {
        let script = self.script.clone().unwrap_or_default();
        self.terminal = false;
        self.job = Some((jk, backend::start(op, &script, self.repaint.clone())));
    }

    /// Called every frame: takes in the script's news.
    pub fn poll(&mut self) {
        if let Some(rx) = &self.prep_rx {
            if let Ok(p) = rx.try_recv() {
                self.script = Some(p.path);
                self.prep_rx = None;
                if self.show.is_none() {
                    self.start(JobKind::Status, Op::Status { check: false });
                }
            }
        }
        let mut evs = Vec::new();
        if let Some((_, job)) = &self.job {
            while let Ok(e) = job.rx.try_recv() {
                evs.push(e);
            }
        }
        for e in evs {
            self.handle(e);
        }
    }

    fn handle(&mut self, e: Ev) {
        let Some((jk, _)) = &self.job else { return };
        let jk = *jk;
        if let Ev::Exit(code) = e {
            self.job = None;
            return self.exited(jk, code);
        }
        match (jk, e) {
            (JobKind::Status, Ev::Status(s)) => {
                let installed = s.installed;
                self.want_desktop = if installed { s.desktop } else { true };
                self.want_start = if installed { s.start } else { true };
                self.status = s;
                self.terminal = true;
                if installed {
                    self.screen = Screen::Installed;
                    self.check_next = self.status.update == Update::Unchecked;
                } else {
                    self.screen = Screen::Home;
                    if self.note.is_none() && self.status.leftover_mb > 0 {
                        self.note = Some(Note::Leftover(self.status.leftover_mb));
                    }
                }
            }
            (JobKind::UpdateCheck, Ev::Status(s)) => {
                self.terminal = true;
                self.status.update = s.update;
                self.status.running = s.running;
            }
            (JobKind::Shortcuts, Ev::Shortcuts { desktop, start }) => {
                self.sc_msg[self.sc_pending] = Some(if self.sc_pending == 0 { desktop } else { start });
                self.status.desktop = desktop;
                self.status.start = start;
                self.terminal = true;
            }
            (JobKind::Clean, Ev::Done { .. }) => {
                self.note = Some(Note::Wiped);
                self.status.leftover_mb = 0;
                self.terminal = true;
            }
            (JobKind::Run(kind), e) => self.run_event(kind, e),
            _ => {}
        }
    }

    fn run_event(&mut self, kind: Kind, e: Ev) {
        if self.prog.stopping {
            return;
        }
        let p = &mut self.prog;
        match e {
            Ev::Step { id, started, mb } => {
                let i = ["source", "tools", "video", "build", "install", "remove"].iter().position(|x| *x == id);
                if let Some(i) = i.filter(|i| *i < 5) {
                    if started {
                        for s in &mut p.steps[..i] {
                            s.done = true;
                        }
                        p.current = i;
                        p.steps[i].hint_mb = mb;
                    } else {
                        p.steps[i].done = true;
                    }
                }
            }
            Ev::Download { label, got, total } => {
                let st = &mut p.steps[p.current.min(4)];
                match st.dl.iter_mut().find(|d| d.0 == label) {
                    Some(d) => {
                        d.1 = got;
                        d.2 = total.max(d.2);
                    }
                    None => st.dl.push((label, got, total)),
                }
            }
            Ev::Log(l) => {
                p.log.push(l);
                if p.log.len() > 3000 {
                    p.log.drain(..500);
                }
            }
            Ev::Admin { expected } => p.perm = expected,
            Ev::Done { removed } => {
                self.terminal = true;
                self.screen = if removed { Screen::Removed } else { Screen::Done };
                self.note = None;
                if !removed {
                    self.status.installed = true;
                }
            }
            Ev::Error { code, text, old_ok, free_gb, need_gb, drive } => {
                self.terminal = true;
                let text = match text.strip_prefix("@start:") {
                    Some(err) => crate::i18n::t(self.lang, "err.start").replace("{err}", err),
                    None => text,
                };
                p.log.push(format!("ERROR: {text}"));
                self.fail = FailInfo { code: code.clone(), text, old_ok, free_gb, need_gb, drive };
                self.fail_open = false;
                self.screen = match code.as_str() {
                    "running" => Screen::Running,
                    "disk" => Screen::Space,
                    _ => Screen::Fail,
                };
                let _ = kind;
            }
            _ => {}
        }
    }

    fn exited(&mut self, jk: JobKind, code: Option<i32>) {
        if self.check_next {
            self.check_next = false;
            return self.start(JobKind::UpdateCheck, Op::Status { check: true });
        }
        if matches!(jk, JobKind::Run(_)) && self.prog.stopping {
            self.prog.stopping = false;
            return self.start(JobKind::Status, Op::Status { check: false });   // how much of the downloads is kept now
        }
        if self.terminal {
            return;
        }
        match jk {
            JobKind::Run(_) if !self.prog.stopping => {
                let text = crate::i18n::t(self.lang, "err.ended").replace("{code}", &code.map_or("?".into(), |c| c.to_string()));
                self.fail = FailInfo { code: "other".into(), text, old_ok: self.status.installed, ..Default::default() };
                self.fail_open = true;
                self.screen = Screen::Fail;
            }
            JobKind::Status => {
                // the script did not answer: show the install screen anyway so the window is not stuck
                self.screen = Screen::Home;
            }
            _ => {}
        }
    }

    // ---- what the buttons do ----

    fn shortcut_list(&self) -> String {
        match (self.want_desktop, self.want_start) {
            (true, true) => "desktop,start",
            (true, false) => "desktop",
            (false, true) => "start",
            (false, false) => "none",
        }
        .into()
    }

    pub fn begin(&mut self, kind: Kind) {
        if self.job.is_some() {
            return;
        }
        self.kind = kind;
        let full = kind == Kind::Install && !self.status.tools_ok;
        self.prog = Prog::new(kind, full);
        self.note = None;
        self.screen = Screen::Prog;
        let shortcuts = (kind == Kind::Install).then(|| self.shortcut_list());
        self.start(JobKind::Run(kind), Op::Run { kind, shortcuts });
    }

    pub fn set_shortcut(&mut self, which: usize, on: bool) {
        if which == 0 { self.want_desktop = on } else { self.want_start = on }
        self.sc_msg[which] = None;
        self.sc_pending = which;
        if self.screen == Screen::Installed && self.job.is_none() {
            let s = self.shortcut_list();
            self.start(JobKind::Shortcuts, Op::Shortcuts(s));
        }
    }

    pub fn ask_cancel(&mut self) {
        if self.screen == Screen::Prog && self.prog.kind != Kind::Uninstall && !self.prog.last_step() {
            self.prog.modal = true;
        }
    }

    /// "Stop" in the question: the script's process tree is killed; the window goes back to where it came from.
    pub fn stop(&mut self) {
        self.prog.modal = false;
        self.prog.stopping = true;
        if let Some((_, job)) = &self.job {
            job.cancel();
        }
        let install = self.prog.kind == Kind::Install;
        self.note = Some(if install { Note::StoppedInstall } else { Note::StoppedOther });
        self.screen = if install { Screen::Home } else { Screen::Installed };
    }

    pub fn clean_downloads(&mut self) {
        if self.job.is_none() {
            self.start(JobKind::Clean, Op::CleanDownloads);
        }
    }

    pub fn back(&mut self) {
        self.note = None;
        let install = self.kind == Kind::Install || self.screen == Screen::Removed || !self.status.installed;
        self.screen = if install { Screen::Home } else { Screen::Installed };
        if self.job.is_none() && self.show.is_none() {
            self.status.update = Update::Unchecked;
            self.start(JobKind::Status, Op::Status { check: false });
        }
    }

    pub fn retry(&mut self) {
        let k = self.kind;
        self.begin(k);
    }

    pub fn ask_uninstall(&mut self) {
        self.screen = Screen::Ask;
    }

    /// Starts the app from the install folder; Setup closes afterwards.
    pub fn launch(&mut self) {
        let dir = PathBuf::from(&self.status.install_dir);
        let exe = dir.join("simple-screensharing-client.exe");
        if exe.is_file() {
            let _ = std::process::Command::new(&exe).current_dir(&dir).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
        } else {
            eprintln!("start the app: {} does not exist (fake mode?)", exe.display());
        }
        self.closing = true;
    }

    pub fn copy_log(&mut self, ctx: &egui::Context) {
        ctx.copy_text(self.prog.log.join("\n"));
        self.copied_at = Some(Instant::now());
    }

    /// Whether the window may close now.
    pub fn close_requested(&mut self) -> bool {
        match self.screen {
            Screen::Prog if self.prog.kind == Kind::Uninstall || self.prog.last_step() => false,
            Screen::Prog => {
                self.prog.modal = true;
                false
            }
            _ => {
                if let Some((_, j)) = &self.job {
                    j.cancel();
                }
                true
            }
        }
    }

    pub fn wants_repaint_soon(&self) -> Option<Duration> {
        let animating = matches!(self.screen, Screen::Loading) || (self.screen == Screen::Prog && self.prog.frozen.is_none()) || self.job.is_some();
        animating.then_some(Duration::from_millis(50))
    }

    // ---- jumping to a state (SSS_SETUP_SHOW): the mockup's 17 states, for screenshots ----

    fn show_state(&mut self, name: &str) {
        let (name, open) = match name.strip_suffix("-d") {
            Some(n) => (n, true),
            None => (name, false),
        };
        self.status = Status { installed: true, tools_ok: false, install_dir: "/nonexistent/simple-screensharing".into(), ..Default::default() };
        self.want_desktop = true;
        self.want_start = true;
        let full = ["install", "downloading", "building", "permission", "stop", "done"];
        let prog = |app: &mut App, kind: Kind, step: usize, f: f64| {
            let full = kind == Kind::Install;
            let mut p = Prog::new(kind, full);
            let (mbs, secs): (&[f64; 5], &[f64; 5]) = if full { (&[12.0, 250.0, 90.0, 0.0, 0.0], &[6.0, 95.0, 40.0, 760.0, 8.0]) } else { (&[12.0, 0.0, 0.0, 0.0, 0.0], &[6.0, 2.0, 2.0, 170.0, 8.0]) };
            for i in 0..5 {
                p.steps[i].hint_mb = mbs[i];
                p.steps[i].done = i < step;
            }
            p.current = step;
            if mbs[step] > 0.0 {
                p.steps[step].dl.push(("x".into(), mbs[step] * f * 1_048_576.0, mbs[step] * 1_048_576.0));
            }
            p.frozen = Some((secs[..step].iter().sum::<f64>() + f * secs[step]) as u64);
            p.open = open;
            p.log = sample_log(kind, step, f);
            app.prog = p;
            app.kind = kind;
            app.screen = Screen::Prog;
        };
        let _ = full;
        match name {
            "install" => {
                self.status.installed = false;
                self.screen = Screen::Home;
            }
            "downloading" => prog(self, Kind::Install, 1, 0.44),
            "building" => prog(self, Kind::Install, 3, 0.5),
            "permission" => {
                prog(self, Kind::Install, 4, 0.9);
                self.prog.perm = true;
            }
            "stop" => {
                prog(self, Kind::Install, 1, 0.44);
                self.prog.modal = true;
            }
            "done" => {
                self.kind = Kind::Install;
                self.screen = Screen::Done;
            }
            "installed" => {
                self.status.update = Update::No;
                self.status.tools_ok = true;
                self.screen = Screen::Installed;
            }
            "update" => {
                self.status.update = Update::Yes;
                self.status.tools_ok = true;
                self.screen = Screen::Installed;
            }
            "repairing" => prog(self, Kind::Repair, 3, 0.5),
            "repaired" => {
                self.kind = Kind::Repair;
                self.screen = Screen::Done;
            }
            "uninstall" => self.screen = Screen::Ask,
            "removing" => {
                self.kind = Kind::Uninstall;
                self.prog = Prog::new(Kind::Uninstall, false);
                self.screen = Screen::Prog;
            }
            "removed" => self.screen = Screen::Removed,
            "running" => {
                self.kind = Kind::Repair;
                self.screen = Screen::Running;
            }
            "space" => {
                self.kind = Kind::Install;
                self.status.installed = false;
                self.fail = FailInfo { code: "disk".into(), free_gb: 4.2, need_gb: 7.0, drive: "C:\\".into(), ..Default::default() };
                self.screen = Screen::Space;
            }
            "failed" | "failed-update" => {
                let upd = name == "failed-update";
                self.kind = if upd { Kind::Update } else { Kind::Install };
                self.status.installed = upd;
                let mut l = sample_log(self.kind, if upd { 3 } else { 1 }, 1.0);
                if upd {
                    l.push("error: linking with `gcc` failed: exit code: 1".into());
                    l.push("ERROR: The build failed (cargo exit code 101, see the messages above).".into());
                } else {
                    l.push("  Rust: connection closed early; retrying (8 of 8)...".into());
                    l.push("ERROR: Download of Rust failed after 8 tries.".into());
                }
                self.prog.log = l;
                self.fail = FailInfo { code: if upd { "build" } else { "network" }.into(), old_ok: upd, ..Default::default() };
                self.fail_open = open;
                self.screen = Screen::Fail;
            }
            "stopped" => {
                self.status.installed = false;
                self.note = Some(Note::StoppedInstall);
                self.screen = Screen::Home;
            }
            _ => self.screen = Screen::Home,
        }
    }
}

fn sample_log(kind: Kind, step: usize, f: f64) -> Vec<String> {
    let full = kind == Kind::Install;
    let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let groups: [Vec<String>; 5] = if full {
        [
            l(&["Looking for the newest version...", "Downloading the source (4c1e9a7)..."]),
            l(&["Setting up the compiler (MinGW-w64, about 110 MB download)...", "  compiler: 50% (55 of 110 MB)", "  unpacking the compiler...", "Setting up Rust 1.96.1 (about 140 MB download)..."]),
            l(&["Setting up GStreamer (about 90 MB download)...", "  unpacking GStreamer (this takes a minute)..."]),
            l(&["Building simple-screensharing...", "   Compiling proc-macro2", "   Compiling serde", "   Compiling tokio", "   Compiling rustls", "   Compiling quinn", "   Compiling wgpu", "   Compiling egui", "   Compiling gstreamer"]),
            l(&["Installing to %LOCALAPPDATA%\\Programs\\simple-screensharing", "Checking the Microsoft Visual C++ runtime..."]),
        ]
    } else {
        [
            l(&["Looking for the newest version...", "Downloading the source (4c1e9a7)..."]),
            l(&["Compiler and Rust: already here"]),
            l(&["GStreamer: already here"]),
            l(&["Building simple-screensharing...", "   Compiling protocol", "   Compiling simple-screensharing-client"]),
            l(&["Installing to %LOCALAPPDATA%\\Programs\\simple-screensharing", "Checking the Microsoft Visual C++ runtime..."]),
        ]
    };
    let mut out: Vec<String> = groups[..step].iter().flatten().cloned().collect();
    let cur = &groups[step];
    let n = ((f * cur.len() as f64).ceil() as usize).clamp(1, cur.len());
    out.extend(cur[..n].iter().cloned());
    out
}

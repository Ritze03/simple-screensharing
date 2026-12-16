//! The Windows build's update prompt (row 252): at start the app asks the installer script whether a newer build
//! exists, and if so offers "Update" (the script rebuilds on this PC and starts the app again).
//!
//! **Windows only, in what runs.** The Linux build is distributed through ritz-get, the AppImage and Flatpak, so it
//! never checks anything. The pure logic here (what the script's exit code means, the argument lists, when the prompt may
//! show) compiles everywhere so Linux unit tests cover it; only [`start_check`]'s process spawning and
//! [`launch_update`]'s are `#[cfg(windows)]`. Off Windows the only way in is `SSS_UI_FAKE_UPDATE` (`1`, `none`, `fail`, `notinstalled`; the debug
//! override in the style of `SSS_UI_FAKE_WINDOW_SOURCES`): a fake "update available", and "Update" only logs.
//!
//! **Why the installed script decides.** `win-install.ps1 -CheckOnly` holds the one copy of the up-to-date rule (branch,
//! recorded commit, the compare against build-relevant paths), so the app does not re-implement it. Exit 0 = up to
//! date, 10 = update available, anything else = say nothing (offline, rate-limited, branch gone: log only).
//! `-CheckOnly` never asks for input and changes nothing except moving `checked` in `install.json` (safe while the app
//! runs: the app never reads that file).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// `win-install.ps1` exit code for "an update is available" (`-CheckOnly`).
pub const EXIT_UPDATE_AVAILABLE: i32 = 10;
const SCRIPT: &str = "win-install.ps1";
const INFO: &str = "install.json";

/// How long the fake check takes before it answers "available".
const FAKE_DELAY_SECS: u64 = 8;
/// ... and for a check the Settings button started.
const FAKE_MANUAL_DELAY_SECS: u64 = 2;

/// What a check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    UpToDate,
    Available,
    /// The check failed or could not run: nothing is shown.
    Unknown,
}

/// The meaning of the script's exit code (`None` = killed or never ran).
pub fn verdict_from_exit(code: Option<i32>) -> Verdict {
    match code {
        Some(0) => Verdict::UpToDate,
        Some(EXIT_UPDATE_AVAILABLE) => Verdict::Available,
        _ => Verdict::Unknown,
    }
}

/// The debug override's value (`SSS_UI_FAKE_UPDATE`): `1` = an update is available, `none` = up to date, `fail` = the check
/// fails, `notinstalled` = not an install made by the script. Anything else (or unset) is off.
fn fake_mode() -> Option<String> {
    std::env::var("SSS_UI_FAKE_UPDATE").ok().filter(|v| matches!(v.as_str(), "1" | "none" | "fail" | "notinstalled"))
}

/// Whether the debug override is on.
pub fn fake() -> bool {
    fake_mode().is_some()
}

/// Whether this app can check at all: it was installed by the script (see [`installed_script`]); with the override,
/// everything but `notinstalled`. A zip or developer build gets the Settings note instead of the button.
pub fn installed() -> bool {
    if let Some(m) = fake_mode() {
        return m != "notinstalled";
    }
    #[cfg(windows)]
    {
        std::env::current_exe().ok().and_then(|e| e.parent().and_then(installed_script)).is_some()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Whether this build has update checking at all: Windows, or the debug override.
pub fn available() -> bool {
    cfg!(windows) || fake()
}

/// The installer's own copy next to the exe, when the app was installed by the script (both `install.json` and the
/// script lie in the exe's folder). A zip or developer build has neither and never checks.
pub fn installed_script(exe_dir: &Path) -> Option<PathBuf> {
    let script = exe_dir.join(SCRIPT);
    (exe_dir.join(INFO).is_file() && script.is_file()).then_some(script)
}

fn base_args(script: &Path) -> Vec<OsString> {
    ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"].iter().map(OsString::from).chain([script.as_os_str().to_owned()]).collect()
}

/// Arguments of the silent check. One argument per element: paths with spaces or non-ASCII letters (Windows user
/// names) are quoted by `Command`, never glued into a string here.
pub fn check_args(script: &Path, install_dir: &Path) -> Vec<OsString> {
    let mut a = base_args(script);
    a.extend(["-CheckOnly".into(), "-InstallDir".into(), install_dir.as_os_str().to_owned()]);
    a
}

/// Arguments of the update run: wait for this process to exit, build, start the app again.
pub fn update_args(script: &Path, install_dir: &Path, pid: u32) -> Vec<OsString> {
    let mut a = base_args(script);
    // `-NonInteractive` would stop the error pause ("Press Enter to close this window"): leave it out for the update.
    a.retain(|x| x != "-NonInteractive");
    a.extend(["-WaitForPid".into(), pid.to_string().into(), "-Restart".into(), "-InstallDir".into(), install_dir.as_os_str().to_owned()]);
    a
}

/// What the app is doing, as far as the prompt cares.
#[derive(Debug, Clone, Copy, Default)]
pub struct Busy {
    /// Any room's call is on (connected, or suspended with the call on).
    pub in_call: bool,
    /// A share is running or staged, or a source picker is being prepared.
    pub sharing_or_picking: bool,
    /// Any modal is open (a picker, settings, the name prompt: never stacked on).
    pub modal_open: bool,
    /// A text field has keyboard focus.
    pub typing: bool,
}

/// Whether the prompt may appear now. It never interrupts: it waits until none of these is true.
pub fn may_show(b: Busy) -> bool {
    !(b.in_call || b.sharing_or_picking || b.modal_open || b.typing)
}

/// Where the check stands. Lives in the UI shell.
#[derive(Default)]
pub enum Phase {
    /// Nothing started (or checking is off / not installed).
    #[default]
    Idle,
    /// The background check runs. `manual`: the user asked for it (Settings > Updates), so its answer is shown in the
    /// card, never as the start-up prompt, and a failure is not silent.
    Checking { rx: std::sync::mpsc::Receiver<Verdict>, manual: bool },
    /// The start-up check found an update; the prompt waits for a quiet moment.
    Waiting,
    /// The last answer (shown in the Settings card); also what remains after the prompt was shown (Later / Update):
    /// the prompt does not come again before the next start. A failed start-up check stays `Idle`.
    Done(Verdict),
}

/// Starts a background check (at start, or the Settings button). `None`: not applicable here (Linux without the
/// override, not installed by the script). Never blocks; `repaint` wakes the UI when the answer is in.
pub fn start_check(manual: bool, repaint: impl Fn() + Send + 'static) -> Option<std::sync::mpsc::Receiver<Verdict>> {
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(mode) = fake_mode() {
        if mode == "notinstalled" {
            return None;
        }
        let verdict = match mode.as_str() {
            "none" => Verdict::UpToDate,
            "fail" => Verdict::Unknown,
            _ => Verdict::Available,
        };
        // Late, like a real check (two network calls), so the rig can get into a call before the answer arrives.
        let secs = if manual { FAKE_MANUAL_DELAY_SECS } else { FAKE_DELAY_SECS };
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(secs));
            let _ = tx.send(verdict);
            repaint();
        });
        return Some(rx);
    }
    #[cfg(windows)]
    {
        let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
        let script = installed_script(&exe_dir)?;
        std::thread::spawn(move || {
            let verdict = sys::check(&script, &exe_dir);
            tracing::info!("update check: {verdict:?}");
            let _ = tx.send(verdict);
            repaint();
        });
        Some(rx)
    }
    #[cfg(not(windows))]
    {
        let _ = (tx, repaint);
        None
    }
}

/// Starts the update: a visible console window running a temp copy of the installed script, detached from the app.
/// The caller closes the app afterwards. With the override on Linux it only logs.
pub fn launch_update() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        sys::launch()
    }
    #[cfg(not(windows))]
    {
        tracing::info!("update requested (SSS_UI_FAKE_UPDATE): nothing started");
        Ok(())
    }
}

#[cfg(windows)]
mod sys {
    use super::*;
    use anyhow::Context;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// The check makes two GitHub requests; far past this it is stuck, and a stuck check must not linger.
    const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

    /// `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe`, by full path (no PATH lookup).
    fn powershell() -> PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
    }

    pub fn check(script: &Path, exe_dir: &Path) -> Verdict {
        let mut cmd = Command::new(powershell());
        cmd.args(check_args(script, exe_dir)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                tracing::info!("update check could not start: {e}");
                return Verdict::Unknown;
            }
        };
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return verdict_from_exit(status.code()),
                Ok(None) if start.elapsed() < CHECK_TIMEOUT => std::thread::sleep(Duration::from_millis(250)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Verdict::Unknown;
                }
            }
        }
    }

    pub fn launch() -> anyhow::Result<()> {
        let exe_dir = std::env::current_exe().context("own path")?.parent().context("own folder")?.to_path_buf();
        let script = installed_script(&exe_dir).context("the installer script is missing from the install folder")?;
        // A copy outside the install folder: the update swaps that folder, the script must not sit in it.
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("sss-update-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).context("temp folder")?;
        let copy = dir.join(SCRIPT);
        std::fs::copy(&script, &copy).context("copying the installer script")?;
        // No `Stdio` set: the new console's own handles are used, so its output is seen. Not waited for: the update
        // outlives this process (Windows children are not killed with their parent).
        Command::new(powershell())
            .args(update_args(&copy, &exe_dir, std::process::id()))
            .creation_flags(CREATE_NEW_CONSOLE | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .context("starting PowerShell")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes() {
        assert_eq!(verdict_from_exit(Some(0)), Verdict::UpToDate);
        assert_eq!(verdict_from_exit(Some(10)), Verdict::Available);
        assert_eq!(verdict_from_exit(Some(1)), Verdict::Unknown);
        assert_eq!(verdict_from_exit(Some(-1)), Verdict::Unknown);
        assert_eq!(verdict_from_exit(None), Verdict::Unknown);
    }

    #[test]
    fn needs_install_json_and_script() {
        let d = std::env::temp_dir().join(format!("sss-winupdate-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert!(installed_script(&d).is_none());
        std::fs::write(d.join("install.json"), "{}").unwrap();
        assert!(installed_script(&d).is_none(), "install.json alone is not enough");
        std::fs::write(d.join("win-install.ps1"), "").unwrap();
        assert_eq!(installed_script(&d), Some(d.join("win-install.ps1")));
        std::fs::remove_file(d.join("install.json")).unwrap();
        assert!(installed_script(&d).is_none(), "a script alone (zip build) never checks");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn arguments_stay_separate_with_spaces_and_non_ascii() {
        let script = Path::new(r"C:\Users\Jörg Müller\AppData\Local\Temp\sss-update-1\win-install.ps1");
        let dir = Path::new(r"C:\Users\Jörg Müller\AppData\Local\Programs\simple-screensharing");
        let c = check_args(script, dir);
        assert_eq!(c[..5], ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"].map(OsString::from));
        assert_eq!(c[5], script.as_os_str());
        assert_eq!(c[6], "-CheckOnly");
        assert_eq!(c[7], "-InstallDir");
        assert_eq!(c[8], dir.as_os_str());
        assert_eq!(c.len(), 9);
        let u = update_args(script, dir, 4242);
        assert!(!u.iter().any(|a| a == "-NonInteractive"));
        let tail: Vec<_> = u.iter().skip_while(|a| *a != "-WaitForPid").cloned().collect();
        assert_eq!(tail, ["-WaitForPid", "4242", "-Restart", "-InstallDir"].map(OsString::from).into_iter().chain([dir.as_os_str().to_owned()]).collect::<Vec<_>>());
    }

    #[test]
    fn prompt_waits_for_a_quiet_moment() {
        assert!(may_show(Busy::default()));
        assert!(!may_show(Busy { in_call: true, ..Default::default() }));
        assert!(!may_show(Busy { sharing_or_picking: true, ..Default::default() }));
        assert!(!may_show(Busy { modal_open: true, ..Default::default() }));
        assert!(!may_show(Busy { typing: true, ..Default::default() }));
    }
}

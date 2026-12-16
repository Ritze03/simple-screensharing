//! The Windows screen/window picker's data: what can be shared, how a choice is remembered across a capture restart,
//! and the `d3d11screencapturesrc` fragment for it (row 250).
//!
//! On Linux the xdg portal asks the user what to share; on Windows nothing does, so the app lists the screens and the
//! windows itself (`ui::modals` `source_pick`). Everything platform-neutral lives here so it is unit-tested on Linux:
//! the listing types, the window filter, the restart token and the pipeline fragment. Only the Win32 calls
//! (`sys`, `#[cfg(windows)]`) are gated.
//!
//! **Identity across a restart** is the capture's restore token (`CaptureHandle::restore_token`, the same channel the
//! portal's token and the gamescope node name use): `win:monitor:\\.\DISPLAY2` or `win:window:<hwnd>`. A monitor is
//! found again by its device name, because an `HMONITOR` can change after a display change; a window by its `HWND`,
//! checked with `IsWindow`. A source that is gone is an error (the existing recovery schedule and error toast), never a
//! silent switch to another screen: sharing a different screen than the one picked would be a privacy leak.

/// Prefix of every token of this module; the restart path routes on it.
pub const TOKEN_PREFIX: &str = "win:";
const MONITOR_PREFIX: &str = "win:monitor:";
const WINDOW_PREFIX: &str = "win:window:";

/// What a capture reads: one screen or one window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A screen, named by its GDI device name (`\\.\DISPLAY2`).
    Monitor { device: String },
    /// A top-level window.
    Window { hwnd: u64 },
}

impl Source {
    /// The restart token (see the module doc).
    pub fn token(&self) -> String {
        match self {
            Source::Monitor { device } => format!("{MONITOR_PREFIX}{device}"),
            Source::Window { hwnd } => format!("{WINDOW_PREFIX}{hwnd}"),
        }
    }

    /// The source a [`Self::token`] names; `None` for any other string (a portal token, say).
    pub fn from_token(token: &str) -> Option<Source> {
        if let Some(device) = token.strip_prefix(MONITOR_PREFIX) {
            return (!device.is_empty()).then(|| Source::Monitor { device: device.to_string() });
        }
        token.strip_prefix(WINDOW_PREFIX)?.parse().ok().filter(|h| *h != 0).map(|hwnd| Source::Window { hwnd })
    }
}

/// The `d3d11screencapturesrc` element for `source`. `monitor_handle` is the `HMONITOR` the caller resolved from the
/// device name just now (unused for a window).
///
/// Window capture needs Windows Graphics Capture: the element switches to it by itself when `window-handle` is set,
/// `capture-api=wgc` says so out loud. Monitors keep the default API (DXGI Desktop Duplication, falling back to WGC),
/// as before this picker existed. Properties checked against GStreamer 1.26: `monitor-handle` and `window-handle` are
/// `guint64`, `capture-api` the enum `dxgi|wgc`.
pub fn fragment(source: &Source, monitor_handle: u64) -> String {
    match source {
        Source::Monitor { .. } => format!("d3d11screencapturesrc monitor-handle={monitor_handle} show-cursor=true do-timestamp=true"),
        Source::Window { hwnd } => format!("d3d11screencapturesrc window-handle={hwnd} capture-api=wgc show-cursor=true do-timestamp=true"),
    }
}

/// The fragment of a capture with no choice (a test, a restart with no token): the first monitor, as it always was.
pub const DEFAULT_FRAGMENT: &str = "d3d11screencapturesrc monitor-index=0 show-cursor=true do-timestamp=true";

/// One screen in the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    /// GDI device name, `\\.\DISPLAY2`.
    pub device: String,
    /// The number in the device name (2), what Windows' display settings call the screen.
    pub number: u32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl Screen {
    pub fn source(&self) -> Source {
        Source::Monitor { device: self.device.clone() }
    }
}

/// One window in the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub hwnd: u64,
    pub title: String,
    /// The program's name (`chrome`), empty when it could not be read.
    pub app: String,
}

impl Window {
    pub fn source(&self) -> Source {
        Source::Window { hwnd: self.hwnd }
    }
}

/// Everything the picker offers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listing {
    pub screens: Vec<Screen>,
    pub windows: Vec<Window>,
}

/// A top-level window as Win32 reports it, before [`filter_windows`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RawWindow {
    pub hwnd: u64,
    pub title: String,
    pub class: String,
    pub app: String,
    pub pid: u32,
    pub visible: bool,
    /// `DWMWA_CLOAKED` is non-zero: on another virtual desktop, or a suspended UWP shell.
    pub cloaked: bool,
    /// `WS_EX_TOOLWINDOW` without `WS_EX_APPWINDOW`: floating palettes, not in Alt+Tab.
    pub tool: bool,
    pub minimized: bool,
    pub width: u32,
    pub height: u32,
}

/// The longest label the picker shows before cutting it with an ellipsis.
pub const MAX_TITLE_CHARS: usize = 70;

/// The windows worth offering: visible, titled, not cloaked, not a tool window, not minimized, not ours (`own_pid`), not
/// the desktop shell and with some size.
///
/// Why minimized ones are left out and not listed with a note: Windows Graphics Capture delivers no frames from a
/// minimized window, so picking one would start a share that shows nothing. Restoring the window and pressing Refresh
/// brings it back into the list.
pub fn filter_windows(raw: Vec<RawWindow>, own_pid: u32) -> Vec<Window> {
    raw.into_iter()
        .filter(|w| w.visible && !w.cloaked && !w.tool && !w.minimized && w.pid != own_pid && w.width > 0 && w.height > 0)
        .filter(|w| !w.title.trim().is_empty() && w.class != "Progman")
        .map(|w| Window { hwnd: w.hwnd, title: elide(w.title.trim(), MAX_TITLE_CHARS), app: w.app })
        .collect()
}

/// `text` cut to `max` characters, ending in an ellipsis when it was longer.
pub fn elide(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// The screen number in a GDI device name: `\\.\DISPLAY12` is 12; 0 when there is none.
pub fn display_number(device: &str) -> u32 {
    let digits: String = device.chars().rev().take_while(char::is_ascii_digit).collect::<Vec<_>>().into_iter().rev().collect();
    digits.parse().unwrap_or(0)
}

/// `app` from an executable path: the file name without its directory and `.exe`.
pub fn app_name(path: &str) -> String {
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    file.strip_suffix(".exe").or_else(|| file.strip_suffix(".EXE")).unwrap_or(file).to_string()
}

/// The picker's listing, when this platform asks the user itself: Windows always; any other platform only with
/// `SSS_UI_FAKE_WINDOW_SOURCES=1` (a fixed sample, so the modal can be looked at and driven in the headless rig, like
/// the other `SSS_UI_FAKE_*` switches). `None` on Linux otherwise: the portal asks.
pub fn list_for_picker() -> Option<Listing> {
    #[cfg(windows)]
    {
        Some(sys::list())
    }
    #[cfg(not(windows))]
    {
        std::env::var("SSS_UI_FAKE_WINDOW_SOURCES").is_ok_and(|v| v == "1").then(fake_listing)
    }
}

/// A fixed sample for [`list_for_picker`] off Windows.
#[cfg(not(windows))]
fn fake_listing() -> Listing {
    Listing {
        screens: vec![
            Screen { device: r"\\.\DISPLAY1".into(), number: 1, width: 2560, height: 1440, primary: true },
            Screen { device: r"\\.\DISPLAY2".into(), number: 2, width: 1920, height: 1080, primary: false },
        ],
        windows: vec![
            Window { hwnd: 1001, title: "Documentation - Mozilla Firefox".into(), app: "firefox".into() },
            Window { hwnd: 1002, title: "main.rs - editor".into(), app: "code".into() },
            Window { hwnd: 1003, title: "Terminal".into(), app: "wt".into() },
        ],
    }
}

/// Resolves `source` to its fragment, or says why it cannot be captured any more.
#[cfg(windows)]
pub fn resolve_fragment(source: &Source) -> anyhow::Result<String> {
    sys::resolve(source).map(|monitor| fragment(source, monitor))
}

/// The Win32 half: listing and looking up. Needs a Windows machine (or Wine) to run.
#[cfg(windows)]
pub mod sys {
    use super::*;
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HWND, LPARAM, RECT, TRUE};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };
    /// `MONITORINFOF_PRIMARY` (winuser.h; windows-sys has no constant for it).
    const MONITORINFOF_PRIMARY: u32 = 1;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };

    fn wide_to_string(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    /// `(HMONITOR, device name, primary, width, height)` of every screen.
    fn monitors() -> Vec<(u64, String, bool, u32, u32)> {
        unsafe extern "system" fn each(monitor: HMONITOR, _dc: HDC, _rect: *mut RECT, data: LPARAM) -> i32 {
            let out = unsafe { &mut *(data as *mut Vec<(u64, String, bool, u32, u32)>) };
            // SAFETY: an all-zero MONITORINFOEXW is valid; `cbSize` is set before the call as the API demands.
            let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if unsafe { GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut _) } == FALSE {
                return TRUE;
            }
            let device = wide_to_string(&info.szDevice);
            let r = info.monitorInfo.rcMonitor;
            let (mut w, mut h) = ((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32);
            // The mode the screen runs in, in real pixels whatever DPI awareness the process has.
            let mut mode: DEVMODEW = unsafe { std::mem::zeroed() };
            mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            let name: Vec<u16> = device.encode_utf16().chain(std::iter::once(0)).collect();
            if unsafe { EnumDisplaySettingsW(name.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode) } != FALSE && mode.dmPelsWidth > 0 {
                (w, h) = (mode.dmPelsWidth, mode.dmPelsHeight);
            }
            out.push((monitor as usize as u64, device, info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0, w, h));
            TRUE
        }
        let mut out: Vec<(u64, String, bool, u32, u32)> = Vec::new();
        unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(each), &mut out as *mut _ as LPARAM) };
        out
    }

    fn app_of(pid: u32) -> String {
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if process.is_null() {
                return String::new();
            }
            let mut buf = [0u16; 520];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) != FALSE;
            CloseHandle(process);
            if ok { app_name(&String::from_utf16_lossy(&buf[..len as usize])) } else { String::new() }
        }
    }

    fn raw_windows() -> Vec<RawWindow> {
        unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> i32 {
            let out = unsafe { &mut *(data as *mut Vec<RawWindow>) };
            unsafe {
                let visible = IsWindowVisible(hwnd) != FALSE;
                let len = GetWindowTextLengthW(hwnd);
                if !visible || len <= 0 {
                    return TRUE;
                }
                let mut title = vec![0u16; len as usize + 1];
                let n = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
                let mut class = [0u16; 256];
                GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, &mut pid);
                let mut cloaked = 0u32;
                // An error (an old Windows, Wine) means "not cloaked".
                if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, &mut cloaked as *mut u32 as *mut c_void, 4) < 0 {
                    cloaked = 0;
                }
                let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                let mut rect: RECT = std::mem::zeroed();
                GetWindowRect(hwnd, &mut rect);
                out.push(RawWindow {
                    hwnd: hwnd as usize as u64,
                    title: String::from_utf16_lossy(&title[..n.max(0) as usize]),
                    class: wide_to_string(&class),
                    app: app_of(pid),
                    pid,
                    visible,
                    cloaked: cloaked != 0,
                    tool: ex & WS_EX_TOOLWINDOW != 0 && ex & WS_EX_APPWINDOW == 0,
                    minimized: IsIconic(hwnd) != FALSE,
                    width: (rect.right - rect.left).max(0) as u32,
                    height: (rect.bottom - rect.top).max(0) as u32,
                });
            }
            TRUE
        }
        let mut out = Vec::new();
        unsafe { EnumWindows(Some(each), &mut out as *mut _ as LPARAM) };
        out
    }

    /// Every screen and shareable window right now (windows in z-order, topmost first).
    pub fn list() -> Listing {
        let mut screens: Vec<Screen> = monitors()
            .into_iter()
            .map(|(_, device, primary, width, height)| Screen { number: display_number(&device), device, width, height, primary })
            .collect();
        screens.sort_by_key(|s| s.number);
        let windows = filter_windows(raw_windows(), unsafe { GetCurrentProcessId() });
        Listing { screens, windows }
    }

    /// The `HMONITOR` to capture for `source` (0 for a window), or why the source is gone.
    pub fn resolve(source: &Source) -> anyhow::Result<u64> {
        match source {
            Source::Monitor { device } => monitors()
                .into_iter()
                .find(|(_, d, ..)| d.eq_ignore_ascii_case(device))
                .map(|(handle, ..)| handle)
                .ok_or_else(|| anyhow::anyhow!("the screen {device} is gone")),
            Source::Window { hwnd } => {
                if unsafe { IsWindow(*hwnd as usize as HWND) } == FALSE {
                    anyhow::bail!("the shared window is gone");
                }
                Ok(0)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(title: &str) -> RawWindow {
        RawWindow { hwnd: 7, title: title.into(), class: "Chrome_WidgetWin_1".into(), app: "chrome".into(), pid: 100, visible: true, width: 800, height: 600, ..Default::default() }
    }

    #[test]
    fn tokens_round_trip_and_foreign_tokens_are_not_ours() {
        let m = Source::Monitor { device: r"\\.\DISPLAY2".into() };
        assert_eq!(m.token(), r"win:monitor:\\.\DISPLAY2");
        assert_eq!(Source::from_token(&m.token()), Some(m));
        let w = Source::Window { hwnd: 131_482 };
        assert_eq!(Source::from_token(&w.token()), Some(w));
        for bad in ["", "node:gamescope", "win:window:", "win:window:abc", "win:window:0", "win:monitor:", "restore-token-uuid"] {
            assert_eq!(Source::from_token(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_fragments_use_the_gstreamer_property_names() {
        let m = fragment(&Source::Monitor { device: r"\\.\DISPLAY2".into() }, 65_537);
        assert_eq!(m, "d3d11screencapturesrc monitor-handle=65537 show-cursor=true do-timestamp=true");
        let w = fragment(&Source::Window { hwnd: 4242 }, 0);
        assert_eq!(w, "d3d11screencapturesrc window-handle=4242 capture-api=wgc show-cursor=true do-timestamp=true");
    }

    #[test]
    fn the_filter_keeps_only_shareable_windows() {
        let mut hidden = raw("hidden");
        hidden.visible = false;
        let mut cloaked = raw("other desktop");
        cloaked.cloaked = true;
        let mut tool = raw("palette");
        tool.tool = true;
        let mut min = raw("minimized");
        min.minimized = true;
        let mut ours = raw("our own window");
        ours.pid = 42;
        let mut flat = raw("zero size");
        flat.height = 0;
        let mut shell = raw("Program Manager");
        shell.class = "Progman".into();
        let untitled = raw("   ");
        let keep = raw("  Docs  ");
        let got = filter_windows(vec![hidden, cloaked, tool, min, ours, flat, shell, untitled, keep], 42);
        assert_eq!(got, vec![Window { hwnd: 7, title: "Docs".into(), app: "chrome".into() }]);
    }

    #[test]
    fn long_titles_are_cut_with_an_ellipsis() {
        assert_eq!(elide("short", 70), "short");
        let cut = elide(&"x".repeat(100), 10);
        assert_eq!(cut.chars().count(), 10);
        assert!(cut.ends_with('\u{2026}'));
        // Multi-byte characters count once.
        assert_eq!(elide("ääääää", 6), "ääääää");
    }

    #[test]
    fn device_names_and_paths_are_read() {
        assert_eq!(display_number(r"\\.\DISPLAY1"), 1);
        assert_eq!(display_number(r"\\.\DISPLAY12"), 12);
        assert_eq!(display_number("nothing"), 0);
        assert_eq!(app_name(r"C:\Program Files\Google\Chrome\chrome.exe"), "chrome");
        assert_eq!(app_name("plain"), "plain");
    }

    #[cfg(not(windows))]
    #[test]
    fn off_windows_the_listing_is_there_only_when_faked() {
        // SAFETY: the env is touched by this test only; other tests in this module never read it.
        unsafe { std::env::remove_var("SSS_UI_FAKE_WINDOW_SOURCES") };
        assert!(list_for_picker().is_none());
    }
}

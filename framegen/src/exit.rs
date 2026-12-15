//! Threads that call into the GPU driver must be done before the process runs its exit handlers.
//!
//! `exit()` runs the destructors of the Vulkan loader, the layers and the driver while other threads keep running. A thread that is still
//! creating pipelines then calls into memory that is gone: a segfault at exit (seen in the viewer's creation thread). Driver work off the
//! main thread therefore runs under a [`DriverWork`]; an `atexit` handler refuses new ones and waits for the running ones, bounded, so a
//! hung driver cannot keep the process alive.

use std::sync::{Condvar, Mutex, Once};
use std::time::Duration;

struct State {
    running: usize,
    exiting: bool,
}

static STATE: Mutex<State> = Mutex::new(State { running: 0, exiting: false });
static ENDED: Condvar = Condvar::new();
/// Creating every pipeline cold takes about 1.6 s.
const LIMIT: Duration = Duration::from_secs(4);

/// Held for as long as a thread may call into the driver.
pub struct DriverWork(());

impl DriverWork {
    /// `None` once the process is exiting: make no driver call at all (leak what would need one to be freed).
    pub fn begin() -> Option<DriverWork> {
        unsafe extern "C" {
            fn atexit(f: extern "C" fn()) -> std::os::raw::c_int;
        }
        extern "C" fn on_exit() {
            STATE.lock().unwrap_or_else(|e| e.into_inner()).exiting = true;
            wait_idle(LIMIT);
        }
        static REGISTER: Once = Once::new();
        REGISTER.call_once(|| {
            unsafe { atexit(on_exit) };
        });
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if s.exiting {
            return None;
        }
        s.running += 1;
        Some(DriverWork(()))
    }
}

impl Drop for DriverWork {
    fn drop(&mut self) {
        STATE.lock().unwrap_or_else(|e| e.into_inner()).running -= 1;
        ENDED.notify_all();
    }
}

/// Waits until no [`DriverWork`] is left; false if `limit` passed first.
fn wait_idle(limit: Duration) -> bool {
    let g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    !ENDED.wait_timeout_while(g, limit, |s| s.running > 0).unwrap_or_else(|e| e.into_inner()).1.timed_out()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_work_that_is_still_running() {
        let g = DriverWork::begin().unwrap();
        assert!(!wait_idle(Duration::from_millis(10)), "one is running");
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(g);
        });
        assert!(wait_idle(Duration::from_secs(5)));
        t.join().unwrap();
    }
}

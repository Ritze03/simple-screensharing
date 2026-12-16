//! Prints what the Windows screen and window picker would list, and the pipeline fragment of each screen
//! (`winsource`, row 250). A check for a Windows machine or Wine; elsewhere it says so.

fn main() {
    #[cfg(windows)]
    {
        use simple_screensharing_client::winsource::{self, sys};
        let listing = sys::list();
        for s in &listing.screens {
            let handle = sys::resolve(&s.source());
            println!("screen {} {} {}x{} primary={} resolve={:?}", s.number, s.device, s.width, s.height, s.primary, handle.as_ref().map_err(|e| e.to_string()));
            if let Ok(h) = handle {
                println!("  {}", winsource::fragment(&s.source(), h));
            }
        }
        for w in &listing.windows {
            println!("window {} {:?} app={:?} resolve={:?}", w.hwnd, w.title, w.app, sys::resolve(&w.source()).map_err(|e| e.to_string()));
            println!("  {}", winsource::fragment(&w.source(), 0));
        }
        println!("gone: {:?}", sys::resolve(&winsource::Source::Window { hwnd: 0x7fff_fff0 }).map_err(|e| e.to_string()));
        println!("gone: {:?}", sys::resolve(&winsource::Source::Monitor { device: r"\\.\DISPLAY99".into() }).map_err(|e| e.to_string()));
    }
    #[cfg(not(windows))]
    println!("Windows only");
}

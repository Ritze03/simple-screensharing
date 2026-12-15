//! "Whole screen V2": the still, contrasty pixels of the whole screen (HUD, crosshair), found by the library's `CrosshairV2` state machine.
//!
//! The stillness test compares consecutive frames with a threshold of a few levels, which compressed frames do not pass reliably. So the streamer
//! runs it on its clean frames ([`Sender::ui_mask`](crate::Sender::ui_mask)) and the viewer gets the result as one bit per pixel ([`ui_stride`]).

/// Where a [`Viewer`](crate::Viewer) gets its masks from.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum UiSource {
    /// No protection.
    #[default]
    Off,
    /// The streamer's, per pair ([`Viewer::import_ui`](crate::Viewer::import_ui)). No detection state on this GPU.
    Mask,
    /// Searched on the frames given to [`Viewer::observe`](crate::Viewer::observe); `threshold` in 8-bit levels (how much a still pixel may change). 16 bytes of
    /// GPU memory per pixel.
    Search { threshold: f32 },
}

/// Words per row of a mask: bit `x & 31` of word `y * ui_stride(width) + x / 32` is pixel (x, y).
pub fn ui_stride(width: u32) -> usize {
    width.div_ceil(32) as usize
}

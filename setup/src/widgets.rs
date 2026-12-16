//! The client's widget helpers, included by path (so the look stays the client's, with no copy to keep in step). Only the
//! files that need nothing but `theme` are included; the few things the client's `controls.rs` and `containers.rs` ask of
//! the rest of the client (emoji avatars, the app's text table, the test overlay) are stubbed below.

#[path = "../../client/src/widgets/paint.rs"]
mod paint;
#[path = "../../client/src/widgets/layout.rs"]
mod layout;
#[path = "../../client/src/widgets/controls.rs"]
mod controls;

pub use controls::*;
pub use layout::*;
pub use paint::*;

/// Stand-ins for `widgets/emoji.rs` (the avatar emoji): setup has no avatars.
pub const EMOJI_AVATAR_FRACTION: f32 = 0.62;
pub struct EmojiGlyph {
    pub colors: [egui::Color32; 2],
}
impl EmojiGlyph {
    pub fn paint(&self, _ui: &egui::Ui, _center: egui::Pos2) {}
}
pub fn emoji_glyph(_ctx: &egui::Context, _emoji: &str, _size: f32, _outline: bool) -> Option<EmojiGlyph> {
    None
}
pub fn is_drawable(_s: &str) -> bool {
    false
}

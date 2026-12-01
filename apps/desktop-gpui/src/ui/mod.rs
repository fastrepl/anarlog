pub mod a11y;
pub mod assets;
pub mod caret;
pub mod input;
pub mod scroll;
pub mod selectable_text;
pub mod text;
pub mod theme;

use gpui::{App, FocusHandle, Pixels, Window, px};

/// The note body's readable column (memo, summary, transcript), centered in wide windows.
pub const NOTE_MAX_WIDTH: Pixels = px(720.);
/// Keeps note text off the window edge when the window is narrower than the column.
pub const NOTE_SIDE_PADDING: Pixels = px(24.);

#[derive(Clone)]
pub struct FocusReturn(pub FocusHandle);

impl FocusReturn {
    pub fn restore(&self, window: &mut Window, cx: &mut App) {
        self.0.focus(window, cx);
    }
}

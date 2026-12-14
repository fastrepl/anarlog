pub mod a11y;
pub mod assets;
pub mod caret;
pub mod components;
pub mod input;
pub mod scroll;
pub mod selectable_text;
pub mod text;
pub mod theme;
pub mod tooltip;

use gpui::{App, FocusHandle, Window};

#[derive(Clone)]
pub struct FocusReturn(pub FocusHandle);

impl FocusReturn {
    pub fn restore(&self, window: &mut Window, cx: &mut App) {
        self.0.focus(window, cx);
    }
}

use std::cell::Cell;

use gpui::{
    AbsoluteLength, Anchor, DefiniteLength, Length, Styled, Svg, TextAlign, Transformation, size,
};

thread_local! {
    static RIGHT_TO_LEFT: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn follow_locale(locale: &'static str) {
    RIGHT_TO_LEFT.set(crate::i18n::is_rtl(locale));
}

pub fn is_rtl() -> bool {
    RIGHT_TO_LEFT.get()
}

pub trait Directional: Styled {
    fn row(self) -> Self {
        let row = self.flex();
        if is_rtl() {
            row.flex_row_reverse()
        } else {
            row
        }
    }

    fn row_reverse(self) -> Self {
        let row = self.flex();
        if is_rtl() {
            row.flex_row()
        } else {
            row.flex_row_reverse()
        }
    }

    fn justify_trailing(self) -> Self {
        if is_rtl() {
            self.justify_start()
        } else {
            self.justify_end()
        }
    }

    fn items_leading(self) -> Self {
        if is_rtl() {
            self.items_end()
        } else {
            self.items_start()
        }
    }

    fn text_leading(self) -> Self {
        if is_rtl() {
            self.text_align(TextAlign::Right)
        } else {
            self
        }
    }

    fn ps(self, length: impl Clone + Into<DefiniteLength>) -> Self {
        if is_rtl() {
            self.pr(length)
        } else {
            self.pl(length)
        }
    }

    fn pe(self, length: impl Clone + Into<DefiniteLength>) -> Self {
        if is_rtl() {
            self.pl(length)
        } else {
            self.pr(length)
        }
    }

    fn ms(self, length: impl Clone + Into<Length>) -> Self {
        if is_rtl() {
            self.mr(length)
        } else {
            self.ml(length)
        }
    }

    fn me(self, length: impl Clone + Into<Length>) -> Self {
        if is_rtl() {
            self.ml(length)
        } else {
            self.mr(length)
        }
    }

    fn start(self, length: impl Clone + Into<Length>) -> Self {
        if is_rtl() {
            self.right(length)
        } else {
            self.left(length)
        }
    }

    fn end(self, length: impl Clone + Into<Length>) -> Self {
        if is_rtl() {
            self.left(length)
        } else {
            self.right(length)
        }
    }

    fn grid_cell(self, index: usize, columns: usize) -> Self {
        if is_rtl() {
            self.col_start((columns - index % columns) as i16)
                .row_start((index / columns + 1) as i16)
        } else {
            self
        }
    }

    fn border_s(self, length: impl Clone + Into<AbsoluteLength>) -> Self {
        if is_rtl() {
            self.border_r(length)
        } else {
            self.border_l(length)
        }
    }

    fn border_e(self, length: impl Clone + Into<AbsoluteLength>) -> Self {
        if is_rtl() {
            self.border_l(length)
        } else {
            self.border_r(length)
        }
    }

    fn rounded_s(self, radius: impl Clone + Into<AbsoluteLength>) -> Self {
        if is_rtl() {
            self.rounded_r(radius)
        } else {
            self.rounded_l(radius)
        }
    }

    fn rounded_e(self, radius: impl Clone + Into<AbsoluteLength>) -> Self {
        if is_rtl() {
            self.rounded_l(radius)
        } else {
            self.rounded_r(radius)
        }
    }
}

impl<E: Styled> Directional for E {}

pub fn top_leading() -> Anchor {
    if is_rtl() {
        Anchor::TopRight
    } else {
        Anchor::TopLeft
    }
}

pub fn top_trailing() -> Anchor {
    if is_rtl() {
        Anchor::TopLeft
    } else {
        Anchor::TopRight
    }
}

pub fn along_reading(icon: Svg) -> Svg {
    if is_rtl() {
        icon.with_transformation(Transformation::scale(size(-1., 1.)))
    } else {
        icon
    }
}

pub fn moves_forward(key: &str) -> bool {
    key == if is_rtl() { "left" } else { "right" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn direction_follows_the_script_of_the_shown_language(cx: &mut gpui::TestAppContext) {
        for (locale, expected) in [
            ("ar", true),
            ("ar-EG", true),
            ("fa_AF", true),
            ("iw-IL", true),
            ("ur-Arab-PK", true),
            ("ji", true),
            ("en-SA", false),
            ("ko", false),
            ("ku", false),
            ("az-Arab", false),
            ("pa-Arab-PK", false),
            ("uz-Arab", false),
            ("not-a-language", false),
        ] {
            cx.update(|cx| crate::i18n::set_locale(locale, cx));
            assert_eq!(is_rtl(), expected, "{locale}");
        }
        cx.update(|cx| crate::i18n::set_locale("en", cx));
    }
}

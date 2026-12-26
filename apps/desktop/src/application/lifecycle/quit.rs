#[derive(Debug, Default)]
pub struct QuitKeys;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitSignal {
    Quit,
}

impl QuitKeys {
    pub fn press(&mut self, _shift: bool, repeat: bool) -> Option<QuitSignal> {
        if repeat {
            return None;
        }
        Some(QuitSignal::Quit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmd_q_quits_immediately_on_fresh_press_and_ignores_held_repeats() {
        let mut keys = QuitKeys;
        assert_eq!(
            keys.press(false, false),
            Some(QuitSignal::Quit),
            "fresh ⌘Q quits immediately"
        );
        assert_eq!(
            keys.press(false, true),
            None,
            "held ⌘Q repeats never emit a quit"
        );
    }
}

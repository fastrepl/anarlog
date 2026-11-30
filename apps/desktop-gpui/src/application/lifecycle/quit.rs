//! macOS ⌘Q / ⌘⇧Q key-down filter: a fresh press quits immediately through the drain
//! (or force-quits a timed-out drain), while held key repeats are ignored so holding
//! ⌘Q / ⌘⇧Q across a drain deadline cannot bypass the drain.

/// Filters macOS ⌘Q / ⌘⇧Q key-downs so only fresh (non-repeat) presses trigger quit.
#[derive(Debug, Default)]
pub struct QuitKeys;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitSignal {
    Quit,
}

impl QuitKeys {
    /// A ⌘Q or ⌘⇧Q key-down. The caller swallows every one so AppKit's menu equivalent
    /// cannot deliver held repeats or duplicate quits.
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
            "first fresh ⌘Q quits immediately"
        );
        assert_eq!(
            keys.press(false, true),
            None,
            "held ⌘Q repeats never emit a second quit"
        );
        assert_eq!(
            keys.press(false, false),
            Some(QuitSignal::Quit),
            "a fresh second ⌘Q emits Quit so timed-out drains can force-quit"
        );
        assert_eq!(keys.press(true, true), None, "held ⌘⇧Q repeats never quit");
        assert_eq!(
            keys.press(true, false),
            Some(QuitSignal::Quit),
            "⌘⇧Q quits at once"
        );
        assert_eq!(
            keys.press(true, true),
            None,
            "held ⌘⇧Q repeats after immediate quit never emit a second quit"
        );
    }
}

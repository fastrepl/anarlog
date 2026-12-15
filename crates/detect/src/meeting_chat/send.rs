use super::{Outcome, matching::is_empty_draft};

pub(crate) trait ChatInput {
    fn value(&self) -> String;
    fn placeholder(&self) -> String;
    fn set_value(&self, text: &str) -> bool;
    fn focus(&self);
    fn can_type(&self) -> bool;
    fn paste(&self, text: &str) -> bool;
    fn erase(&self) -> bool;
    fn can_send(&self) -> bool;
    fn send(&self) -> bool;
    fn wait_until(&self, ready: &mut dyn FnMut() -> bool) -> bool;
}

pub(crate) fn deliver(
    input: &impl ChatInput,
    message: &str,
    cancelled: &dyn Fn() -> bool,
) -> Outcome {
    let message = message.trim();
    if !is_empty_draft(&input.value(), &input.placeholder()) {
        return Outcome::DraftInProgress;
    }
    if cancelled() {
        return Outcome::Cancelled;
    }
    let outcome = insert_and_send(input, message, cancelled);
    if outcome != Outcome::Sent && input.value().trim() == message {
        take_back(input, message);
    }
    outcome
}

fn insert_and_send(input: &impl ChatInput, message: &str, cancelled: &dyn Fn() -> bool) -> Outcome {
    input.focus();
    let set = input.set_value(message) && input.wait_until(&mut || input.value().trim() == message);
    if !set {
        if cancelled() {
            return Outcome::Cancelled;
        }
        if !input.can_type() || !input.paste(message) {
            return Outcome::NotSent;
        }
        input.wait_until(&mut || input.value().trim() == message);
    }
    let value = input.value();
    if value.trim() != message {
        return if is_empty_draft(&value, &input.placeholder()) {
            Outcome::NotSent
        } else {
            Outcome::DraftInProgress
        };
    }
    if cancelled() {
        return Outcome::Cancelled;
    }
    if !input.can_send() || !input.send() {
        return Outcome::NotSent;
    }
    if input.wait_until(&mut || !input.value().contains(message)) {
        Outcome::Sent
    } else {
        Outcome::Unconfirmed
    }
}

fn take_back(input: &impl ChatInput, message: &str) {
    if input.set_value("") && input.wait_until(&mut || input.value().trim() != message) {
        return;
    }
    if input.value().trim() == message && input.can_type() {
        input.erase();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    const NOTICE: &str = "I'm using Anarlog to record and transcribe this meeting.";

    type Change = Box<dyn FnMut(&mut String)>;

    struct Fake {
        value: RefCell<String>,
        takes_value: bool,
        focused: Cell<bool>,
        clears_on_send: bool,
        slow_paste: bool,
        pending_paste: RefCell<Option<String>>,
        sends: Cell<usize>,
        meanwhile: RefCell<Option<Change>>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                value: RefCell::new(String::new()),
                takes_value: false,
                focused: Cell::new(true),
                clears_on_send: true,
                slow_paste: false,
                pending_paste: RefCell::new(None),
                sends: Cell::new(0),
                meanwhile: RefCell::new(None),
            }
        }

        fn meanwhile(self, change: impl FnMut(&mut String) + 'static) -> Self {
            *self.meanwhile.borrow_mut() = Some(Box::new(change));
            self
        }
    }

    impl ChatInput for Fake {
        fn value(&self) -> String {
            self.value.borrow().clone()
        }
        fn placeholder(&self) -> String {
            "Type a message".into()
        }
        fn set_value(&self, text: &str) -> bool {
            if self.takes_value {
                *self.value.borrow_mut() = text.into();
            }
            self.takes_value
        }
        fn focus(&self) {}
        fn can_type(&self) -> bool {
            self.focused.get()
        }
        fn paste(&self, text: &str) -> bool {
            if self.slow_paste {
                *self.pending_paste.borrow_mut() = Some(text.into());
            } else {
                self.value.borrow_mut().push_str(text);
            }
            true
        }
        fn erase(&self) -> bool {
            self.value.borrow_mut().clear();
            true
        }
        fn can_send(&self) -> bool {
            self.focused.get()
        }
        fn send(&self) -> bool {
            self.sends.set(self.sends.get() + 1);
            if self.clears_on_send {
                self.value.borrow_mut().clear();
            }
            true
        }
        fn wait_until(&self, ready: &mut dyn FnMut() -> bool) -> bool {
            for _ in 0..3 {
                if ready() {
                    return true;
                }
                if let Some(text) = self.pending_paste.borrow_mut().take() {
                    self.value.borrow_mut().push_str(&text);
                }
                if let Some(change) = self.meanwhile.borrow_mut().as_mut() {
                    change(&mut self.value.borrow_mut());
                }
            }
            ready()
        }
    }

    fn not_cancelled() -> bool {
        false
    }

    #[test]
    fn sends_the_notice_with_one_return() {
        let input = Fake::new();
        assert_eq!(deliver(&input, NOTICE, &not_cancelled), Outcome::Sent);
        assert_eq!(input.sends.get(), 1);
    }

    #[test]
    fn a_return_the_app_never_confirms_is_unconfirmed_and_pressed_once() {
        let input = Fake {
            clears_on_send: false,
            ..Fake::new()
        };
        assert_eq!(
            deliver(&input, NOTICE, &not_cancelled),
            Outcome::Unconfirmed
        );
        assert_eq!(input.sends.get(), 1);
        assert_eq!(input.value(), "");
    }

    #[test]
    fn leaves_a_draft_typed_while_the_app_came_to_the_front() {
        let input = Fake::new();
        *input.value.borrow_mut() = "one sec".into();
        assert_eq!(
            deliver(&input, NOTICE, &not_cancelled),
            Outcome::DraftInProgress
        );
        assert_eq!(input.value(), "one sec");
        assert_eq!(input.sends.get(), 0);
    }

    #[test]
    fn leaves_the_text_to_the_person_who_typed_while_the_paste_landed() {
        let input = Fake {
            slow_paste: true,
            ..Fake::new()
        }
        .meanwhile(|value| {
            if value.as_str() == NOTICE {
                value.push_str(" Also, wait");
            }
        });
        assert_eq!(
            deliver(&input, NOTICE, &not_cancelled),
            Outcome::DraftInProgress
        );
        assert_eq!(input.value(), format!("{NOTICE} Also, wait"));
        assert_eq!(input.sends.get(), 0);
    }

    #[test]
    fn a_stop_before_return_takes_the_notice_back() {
        let input = Fake::new();
        let checks = Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() > 2
        };
        assert_eq!(deliver(&input, NOTICE, &cancelled), Outcome::Cancelled);
        assert_eq!(input.sends.get(), 0);
        assert_eq!(input.value(), "");
    }

    #[test]
    fn a_stop_after_return_cannot_turn_it_into_cancelled() {
        let input = Fake {
            takes_value: true,
            clears_on_send: false,
            ..Fake::new()
        };
        let cancelled = || input.sends.get() > 0;
        assert_eq!(deliver(&input, NOTICE, &cancelled), Outcome::Unconfirmed);
        assert_eq!(input.sends.get(), 1);
    }

    #[test]
    fn presses_nothing_once_the_person_switched_away() {
        let input = Fake {
            takes_value: true,
            ..Fake::new()
        };
        input.focused.set(false);
        assert_eq!(deliver(&input, NOTICE, &not_cancelled), Outcome::NotSent);
        assert_eq!(input.sends.get(), 0);
        assert_eq!(input.value(), "");
    }
}

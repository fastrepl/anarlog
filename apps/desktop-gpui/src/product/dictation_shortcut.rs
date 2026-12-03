//! `settings/dictation-shortcut.tsx`: recording a dictation shortcut stores modifiers plus the
//! DOM `KeyboardEvent.code` ("Control+Alt+KeyD"), the format the shortcut plugin parses.

use gpui::Keystroke;

/// What a key press does while recording.
#[derive(Debug, PartialEq, Eq)]
pub enum Recorded {
    Cancel,
    Ignore,
    Shortcut(String),
}

pub fn record(keystroke: &Keystroke) -> Recorded {
    let key = keystroke.key.as_str();
    if matches!(key, "escape" | "tab") {
        return Recorded::Cancel;
    }
    let Some(code) = code(key) else {
        return Recorded::Ignore;
    };
    let modifiers = &keystroke.modifiers;
    let parts = [
        (modifiers.control, "Control"),
        (modifiers.alt, "Alt"),
        (modifiers.shift, "Shift"),
        (modifiers.platform, "Super"),
    ]
    .into_iter()
    .filter(|(held, _)| *held)
    .map(|(_, name)| name.to_owned())
    .chain([code])
    .collect::<Vec<_>>();
    Recorded::Shortcut(parts.join("+"))
}

/// The DOM `code` for a GPUI key name, or `None` for modifiers and unmapped keys.
fn code(key: &str) -> Option<String> {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphabetic() {
            return Some(format!("Key{}", c.to_ascii_uppercase()));
        }
        if c.is_ascii_digit() {
            return Some(format!("Digit{c}"));
        }
        let named = match c {
            '-' => "Minus",
            '=' => "Equal",
            '[' => "BracketLeft",
            ']' => "BracketRight",
            '\\' => "Backslash",
            ';' => "Semicolon",
            '\'' => "Quote",
            ',' => "Comma",
            '.' => "Period",
            '/' => "Slash",
            '`' => "Backquote",
            _ => return None,
        };
        return Some(named.into());
    }
    if let Some(number) = key.strip_prefix('f')
        && number.parse::<u8>().is_ok_and(|n| (1..=24).contains(&n))
    {
        return Some(format!("F{number}"));
    }
    let named = match key {
        "space" => "Space",
        "enter" => "Enter",
        "backspace" => "Backspace",
        "delete" => "Delete",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "insert" => "Insert",
        _ => return None,
    };
    Some(named.into())
}

/// The key caps shown for a stored shortcut.
pub fn labels(shortcut: &str) -> Vec<String> {
    if shortcut.trim().is_empty() {
        return Vec::new();
    }
    let mac = cfg!(target_os = "macos");
    shortcut
        .split('+')
        .map(|key| {
            match key {
                "Control" => {
                    if mac {
                        "⌃"
                    } else {
                        "Ctrl"
                    }
                }
                "Alt" => {
                    if mac {
                        "⌥"
                    } else {
                        "Alt"
                    }
                }
                "Shift" => {
                    if mac {
                        "⇧"
                    } else {
                        "Shift"
                    }
                }
                "Super" | "Meta" => {
                    if mac {
                        "⌘"
                    } else {
                        "Super"
                    }
                }
                "CommandOrControl" => {
                    if mac {
                        "⌘"
                    } else {
                        "Ctrl"
                    }
                }
                "Fn" => crate::i18n::t_static(crate::i18n::active_locale(), "Fn / Globe"),
                "RightCommand" => {
                    crate::i18n::t_static(crate::i18n::active_locale(), "Right Command")
                }
                "ArrowLeft" => "←",
                "ArrowRight" => "→",
                "ArrowUp" => "↑",
                "ArrowDown" => "↓",
                key => {
                    return key
                        .strip_prefix("Key")
                        .or_else(|| key.strip_prefix("Digit"))
                        .unwrap_or(key)
                        .to_owned();
                }
            }
            .to_owned()
        })
        .collect()
}

/// The key caps shown for a portal-assigned trigger description (such as KDE's `Ctrl+Alt+Space`
/// or GNOME's `<Control><Alt>space`).
pub fn portal_labels(trigger: &str) -> Vec<String> {
    let trimmed = trigger.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let format_token = |token: &str| match token.trim() {
        "CTRL" | "Ctrl" | "Control" | "Primary" => "Ctrl".to_owned(),
        "ALT" | "Alt" => "Alt".to_owned(),
        "SHIFT" | "Shift" => "Shift".to_owned(),
        "LOGO" | "Super" | "SUPER" | "Meta" | "META" => "Super".to_owned(),
        "space" => "Space".to_owned(),
        other => other.to_owned(),
    };
    if trimmed.starts_with('<') {
        let mut parts = Vec::new();
        let mut rest = trimmed;
        while let Some(after_open) = rest.strip_prefix('<') {
            let Some((modifier, tail)) = after_open.split_once('>') else {
                break;
            };
            if !modifier.is_empty() {
                parts.push(format_token(modifier));
            }
            rest = tail;
        }
        if !rest.trim().is_empty() {
            parts.push(format_token(rest));
        }
        if !parts.is_empty() {
            return parts;
        }
    }
    if trimmed == "+" {
        return vec!["+".to_owned()];
    }
    let mut parts = Vec::new();
    let mut rest = trimmed;
    while let Some((head, tail)) = rest.split_once('+') {
        let token = head.trim();
        if !token.is_empty() {
            parts.push(format_token(token));
        }
        rest = tail.trim_start();
        if rest == "+" {
            parts.push("+".to_owned());
            return parts;
        }
    }
    let last = rest.trim();
    if !last.is_empty() {
        parts.push(format_token(last));
    }
    if parts.is_empty() {
        vec![trimmed.to_owned()]
    } else {
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(text: &'static str) -> Recorded {
        record(&Keystroke::parse(text).unwrap())
    }

    #[test]
    fn recorded_keys_use_dom_codes_and_validate_like_shipping() {
        assert_eq!(
            press("ctrl-alt-d"),
            Recorded::Shortcut("Control+Alt+KeyD".into())
        );
        assert_eq!(
            press("cmd-shift-space"),
            Recorded::Shortcut("Shift+Super+Space".into())
        );
        assert_eq!(press("escape"), Recorded::Cancel);
        assert_eq!(press("ctrl-escape"), Recorded::Cancel);
        let Recorded::Shortcut(plain) = press("d") else {
            panic!("a letter records");
        };
        assert!(crate::dictation::shortcut::validate(&plain).is_err());
        assert!(crate::dictation::shortcut::validate("Control+Alt+KeyD").is_ok());
        assert!(crate::dictation::shortcut::validate("Shift+Super+Space").is_ok());
        assert!(crate::dictation::shortcut::validate("not-a-shortcut").is_err());
        assert_eq!(labels("Control+Alt+KeyD")[2], "D");
        assert!(labels("").is_empty());
        assert_eq!(
            labels("CommandOrControl+Shift+KeyR"),
            if cfg!(target_os = "macos") {
                vec!["⌘", "⇧", "R"]
            } else {
                vec!["Ctrl", "Shift", "R"]
            }
        );
        assert_eq!(portal_labels("Meta+Shift+D"), vec!["Super", "Shift", "D"]);
        assert_eq!(
            portal_labels("<Control><Alt>space"),
            vec!["Ctrl", "Alt", "Space"]
        );
    }

    #[test]
    fn portal_labels_preserve_literal_plus_key() {
        assert_eq!(portal_labels("Ctrl++"), vec!["Ctrl", "+"]);
        assert_eq!(portal_labels("Ctrl + +"), vec!["Ctrl", "+"]);
        assert_eq!(portal_labels("+"), vec!["+"]);
        assert_eq!(
            portal_labels("Ctrl+Alt+Space"),
            vec!["Ctrl", "Alt", "Space"]
        );
    }
}

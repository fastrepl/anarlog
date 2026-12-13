//! Inserting the transcript into the field that was focused when dictation started. On macOS
//! this is shipping's own Swift path (`crates/dictation-ui-macos`): the Accessibility selected
//! text, falling back to a clipboard-preserving Command-V.

use desktop_runtime::{Result, ServiceError};

const MAX_TEXT_BYTES: usize = 100_000;

pub trait Insertion: Send + Sync {
    /// Remembers the focused editable field and returns a token for it.
    fn capture(&self) -> Result<String>;
    fn insert(&self, target: &str, text: &str) -> Result<()>;
}

/// Shipping's `insert_text` command checks.
pub fn validate(text: &str) -> Result<()> {
    if text.contains('\0') {
        return Err(ServiceError::Failed(
            "Dictation text contains an unsupported NUL character".into(),
        ));
    }
    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
        return Err(ServiceError::Failed(
            "Dictation text is empty or too long".into(),
        ));
    }
    Ok(())
}

pub struct NativeInsertion;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "windows")]
mod windows;

/// What to tell the person when the macOS capture, which names its reason, finds no field.
#[cfg(any(target_os = "macos", test))]
fn capture_failure(reason: &str, os_version: &str) -> String {
    match reason {
        "access" => {
            let pane = crate::platform::permissions::accessibility_pane(os_version);
            // From macOS 27.3 the grant can be limited to apps the person chooses.
            let scope = if pane == "System & App Protection Override" {
                ", including the app you're dictating into"
            } else {
                ""
            };
            format!(
                "Turn on Anarlog in System Settings > Privacy & Security > {pane}{scope}. If it's already on, quit and reopen Anarlog."
            )
        }
        "secure" => "Dictation doesn't type into password fields.".into(),
        _ => "Click into a text field, then start dictation again.".into(),
    }
}

#[cfg(target_os = "macos")]
impl Insertion for NativeInsertion {
    fn capture(&self) -> Result<String> {
        anlg_dictation_ui_macos::capture_target().map_err(|reason| {
            ServiceError::Failed(capture_failure(&reason, &anlg_host::os_version()).into())
        })
    }

    fn insert(&self, target: &str, text: &str) -> Result<()> {
        validate(text)?;
        anlg_dictation_ui_macos::insert_text(target, text)
            .map_err(|error| ServiceError::Failed(error.into()))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
impl Insertion for NativeInsertion {
    fn capture(&self) -> Result<String> {
        Err(ServiceError::Unsupported(
            "Dictation text insertion is not available on this platform yet.".into(),
        ))
    }

    fn insert(&self, _: &str, text: &str) -> Result<()> {
        validate(text)?;
        self.capture().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_access_names_the_pane_of_the_running_macos_and_no_field_is_not_an_access_problem() {
        for (os_version, pane) in [
            ("26.4", "Privacy & Security > Accessibility."),
            (
                "27.2.1",
                "Privacy & Security > Device Control and Data Access.",
            ),
            (
                "27.3",
                "Privacy & Security > System & App Protection Override, including the app you're dictating into.",
            ),
        ] {
            assert!(
                capture_failure("access", os_version).contains(pane),
                "{os_version}"
            );
        }
        for reason in ["none", "secure"] {
            assert!(!capture_failure(reason, "27.2.1").contains("System Settings"));
        }
        assert_ne!(
            capture_failure("none", "27.2.1"),
            capture_failure("secure", "27.2.1")
        );
    }

    #[test]
    fn rejects_empty_oversized_and_nul_text() {
        assert!(validate("Hello there.").is_ok());
        assert!(validate("").is_err());
        assert!(validate("a\0b").is_err());
        assert!(validate(&"a".repeat(MAX_TEXT_BYTES + 1)).is_err());
        assert!(validate(&"a".repeat(MAX_TEXT_BYTES)).is_ok());
    }
}

use std::time::Duration;

pub use crate::meeting_automation::NativeMeetingApp;

#[cfg(any(target_os = "macos", test))]
pub(crate) mod matching;

#[cfg(any(target_os = "macos", test))]
mod send;

#[cfg(target_os = "macos")]
mod macos;

pub const MAX_NOTICE_CHARS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    NoCall,
    ChatUnavailable,
    DraftInProgress,
    NotSent,
    Cancelled,
    Unconfirmed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Sent => "sent",
            Outcome::NoCall => "no_call",
            Outcome::ChatUnavailable => "chat_unavailable",
            Outcome::DraftInProgress => "draft_in_progress",
            Outcome::NotSent => "not_sent",
            Outcome::Cancelled => "cancelled",
            Outcome::Unconfirmed => "unconfirmed",
        }
    }

    pub fn may_have_sent(self) -> bool {
        matches!(self, Outcome::Sent | Outcome::Unconfirmed)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Accessibility permission is required to post in the meeting chat")]
    PermissionRequired,
    #[error("the notice must be 1 to {MAX_NOTICE_CHARS} characters")]
    InvalidMessage,
    #[cfg(not(target_os = "macos"))]
    #[error("Posting in a meeting chat is unsupported on this platform")]
    Unsupported,
    #[error("Meeting chat accessibility action failed: {0}")]
    Accessibility(String),
}

#[cfg(target_os = "macos")]
impl From<crate::meeting_automation::macos::AxFailure> for Error {
    fn from(failure: crate::meeting_automation::macos::AxFailure) -> Self {
        Error::Accessibility(failure.0)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn validate_notice(message: &str) -> Result<&str> {
    let message = message.trim();
    if message.is_empty() || message.chars().count() > MAX_NOTICE_CHARS {
        return Err(Error::InvalidMessage);
    }
    Ok(message)
}

#[cfg(target_os = "macos")]
pub fn post_notice(
    app: NativeMeetingApp,
    pid: i32,
    message: &str,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome> {
    let message = validate_notice(message)?;
    macos::post_notice(app, pid, message, timeout, cancelled)
}

#[cfg(not(target_os = "macos"))]
pub fn post_notice(
    _app: NativeMeetingApp,
    _pid: i32,
    message: &str,
    _timeout: Duration,
    _cancelled: &dyn Fn() -> bool,
) -> Result<Outcome> {
    validate_notice(message)?;
    Err(Error::Unsupported)
}

#[cfg(target_os = "macos")]
pub fn bundle_id_of(pid: i32) -> Option<String> {
    crate::meeting_automation::macos::applications::bundle_id_of(pid)
}

#[cfg(not(target_os = "macos"))]
pub fn bundle_id_of(_pid: i32) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_are_one_to_five_hundred_characters() {
        assert_eq!(validate_notice("  hello  ").unwrap(), "hello");
        assert!(validate_notice("   ").is_err());
        assert!(validate_notice(&"a".repeat(MAX_NOTICE_CHARS)).is_ok());
        assert!(validate_notice(&"é".repeat(MAX_NOTICE_CHARS + 1)).is_err());
    }

    #[test]
    fn only_sent_and_unconfirmed_may_have_sent() {
        let all = [
            Outcome::Sent,
            Outcome::NoCall,
            Outcome::ChatUnavailable,
            Outcome::DraftInProgress,
            Outcome::NotSent,
            Outcome::Cancelled,
            Outcome::Unconfirmed,
        ];
        let may: Vec<_> = all.into_iter().filter(|o| o.may_have_sent()).collect();
        assert_eq!(may, vec![Outcome::Sent, Outcome::Unconfirmed]);
    }
}

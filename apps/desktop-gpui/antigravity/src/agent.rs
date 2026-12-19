use std::path::Path;

use tokio::sync::mpsc;

use crate::{Error, Runtime};

pub use desktop_acp::{Incoming, browser_command};

pub const SIGN_IN_PREFIX: &str = "Open the following link to authenticate the ACP server: ";
const MAX_URL: usize = 16 * 1024;
const STOPPED: &str = "Google Antigravity stopped unexpectedly.";

const REMOVED_ENV: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "AGY_LLM_GATEWAY_URL",
    "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "ANTIGRAVITY_HARNESS_PATH",
    "BROWSER",
    "PYTHONUNBUFFERED",
];

pub type Agent = desktop_acp::Agent<Error>;
pub type Call = desktop_acp::Call<Error>;

pub fn into_error(call: Call) -> Error {
    match call {
        Call::Rpc { code: -32000, .. } => Error::SignInRequired,
        Call::Rpc { message, .. } => {
            Error::Failed(format!("Google Antigravity: {}", truncate(&message, 300)))
        }
        Call::Stopped(error) => error,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the one place the agent process is created"
)]
fn command(runtime: &Runtime) -> tokio::process::Command {
    #[cfg_attr(not(windows), expect(unused_mut))]
    let mut command = tokio::process::Command::new(&runtime.program);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

pub fn spawn(
    runtime: &Runtime,
    profile: &Path,
    cwd: &Path,
    sign_in: Option<mpsc::UnboundedSender<String>>,
) -> Result<Agent, Error> {
    let mut command = command(runtime);
    command.args(&runtime.args).current_dir(cwd);
    for key in REMOVED_ENV {
        command.env_remove(key);
    }
    command
        .env("GEMINI_HOME", profile)
        .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
        .env("BROWSER", browser_command())
        .env("PYTHONUNBUFFERED", "1");
    if let Some(harness) = &runtime.harness {
        command.env("ANTIGRAVITY_HARNESS_PATH", harness);
    }
    Agent::spawn(
        command,
        desktop_acp::Options {
            stopped: Error::Failed(STOPPED.into()),
            too_large: Error::Failed("Google Antigravity sent a message that is too large.".into()),
            denied: "Anarlog doesn't give Google Antigravity tools or files.",
            on_line: Box::new(move |line| links(line, sign_in.as_ref())),
        },
    )
    .map_err(|error| Error::Failed(format!("Couldn't start Google Antigravity: {error}")))
}

fn links(line: &str, sign_in: Option<&mpsc::UnboundedSender<String>>) -> desktop_acp::Line<Error> {
    let Some(raw) = line.strip_prefix(SIGN_IN_PREFIX) else {
        return desktop_acp::Line::Other;
    };
    match (sign_in, sign_in_url(raw.trim_end_matches(['\r', '\n']))) {
        (Some(sign_in), Some(link)) => {
            let _ = sign_in.send(link);
            desktop_acp::Line::Handled
        }
        (Some(_), None) => desktop_acp::Line::Close(Error::Failed(
            "Google Antigravity returned an invalid Google sign-in link.".into(),
        )),
        (None, _) => desktop_acp::Line::Close(Error::SignInRequired),
    }
}

pub fn sign_in_url(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > MAX_URL || raw.chars().any(char::is_whitespace) {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    let single = |name: &str| {
        let mut values = url.query_pairs().filter(|(key, _)| key == name);
        let first = values.next()?.1.into_owned();
        values.next().is_none().then_some(first)
    };
    let state = single("state")?;
    let redirect = url::Url::parse(&single("redirect_uri")?).ok()?;
    let valid = url.scheme() == "https"
        && url.host_str() == Some("accounts.google.com")
        && url.port().is_none()
        && url.path() == "/o/oauth2/v2/auth"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && single("response_type").as_deref() == Some("code")
        && !state.is_empty()
        && state.len() <= 512
        && redirect.scheme() == "http"
        && redirect.host_str() == Some("127.0.0.1")
        && redirect.port().is_some_and(|port| port >= 1024)
        && redirect.path() == "/"
        && redirect.query().is_none();
    valid.then(|| raw.to_owned())
}

fn truncate(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "https://accounts.google.com/o/oauth2/v2/auth?response_type=code&client_id=c&redirect_uri=http%3A%2F%2F127.0.0.1%3A43701%2F&scope=s&state=abc&code_challenge=x";

    #[test]
    fn only_google_oauth_links_back_to_this_computer_are_sign_in_links() {
        assert_eq!(sign_in_url(LINK).as_deref(), Some(LINK));
        for link in [
            LINK.replace("accounts.google.com", "accounts.google.com.evil.test"),
            LINK.replace("https://", "http://"),
            LINK.replace("127.0.0.1%3A43701", "example.com%3A43701"),
            LINK.replace("43701", "80"),
            LINK.replace("&state=abc", ""),
            LINK.replace("&state=abc", "&state=abc&state=def"),
            LINK.replace("response_type=code", "response_type=token"),
            format!("{LINK}#fragment"),
            format!("{LINK} trailing"),
        ] {
            assert_eq!(sign_in_url(&link), None, "{link}");
        }
    }
}

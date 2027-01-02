use std::path::Path;

use crate::{Error, Runtime};

const STOPPED: &str = "Grok Build stopped unexpectedly.";
const MAX_URL: usize = 16 * 1024;

const REMOVED_ENV: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENROUTER_API_KEY",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "DISABLE_TELEMETRY",
    "BROWSER",
];

const SET_ENV: &[(&str, &str)] = &[
    ("GROK_DISABLE_API_KEY_AUTH", "1"),
    ("GROK_DISABLE_AUTOUPDATER", "1"),
    ("GROK_SESSION_SEARCH", "0"),
    ("GROK_SESSION_RECAP", "0"),
    ("GROK_TURN_SUMMARY", "0"),
    ("GROK_FEEDBACK_ENABLED", "0"),
    ("GROK_BACKEND_SEARCH", "0"),
    ("GROK_TELEMETRY_TRACE_UPLOAD", "0"),
    ("DISABLE_TELEMETRY", "1"),
];

pub type Agent = desktop_acp::Agent<Error>;
pub type Call = desktop_acp::Call<Error>;

pub fn into_error(call: Call) -> Error {
    match call {
        Call::Rpc { code: -32000, .. } => Error::SignInRequired,
        Call::Rpc { message, .. } => {
            Error::Failed(format!("Grok Build: {}", truncate(&message, 300)))
        }
        Call::Stopped(error) => error,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the one place the Grok Build process is created"
)]
fn command(runtime: &Runtime) -> tokio::process::Command {
    #[cfg_attr(not(windows), expect(unused_mut))]
    let mut command = tokio::process::Command::new(&runtime.program);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

pub fn spawn(runtime: &Runtime, home: &Path, cwd: &Path) -> Result<Agent, Error> {
    let mut command = command(runtime);
    command.args(&runtime.args).current_dir(cwd);
    for (key, _) in std::env::vars_os() {
        let inherited = key
            .to_str()
            .is_some_and(|key| key.starts_with("GROK_") || key.starts_with("XAI_"));
        if inherited {
            command.env_remove(key);
        }
    }
    for key in REMOVED_ENV {
        command.env_remove(key);
    }
    for (key, value) in SET_ENV {
        command.env(key, value);
    }
    command
        .env("GROK_HOME", home)
        .env("BROWSER", desktop_acp::browser_command());
    Agent::spawn(
        command,
        desktop_acp::Options {
            stopped: Error::Failed(STOPPED.into()),
            too_large: Error::Failed("Grok Build sent a message that is too large.".into()),
            denied: "Anarlog doesn't give Grok Build tools or files.",
            on_line: Box::new(|_| desktop_acp::Line::Other),
        },
    )
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Error::NotInstalled,
        _ => Error::Failed(format!("Couldn't start Grok Build: {error}")),
    })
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
        && url.host_str() == Some("auth.x.ai")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && single("response_type").as_deref() == Some("code")
        && !state.is_empty()
        && state.len() <= 512
        && redirect.scheme() == "http"
        && redirect.host_str() == Some("127.0.0.1")
        && redirect.port().is_some_and(|port| port >= 1024)
        && redirect.path() == "/callback"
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

    const LINK: &str = "https://auth.x.ai/oauth2/authorize?response_type=code&client_id=c&redirect_uri=http%3A%2F%2F127.0.0.1%3A56121%2Fcallback&scope=s&code_challenge=x&code_challenge_method=S256&state=abc&nonce=n";

    #[test]
    fn only_xai_oauth_links_back_to_this_computer_are_sign_in_links() {
        assert_eq!(sign_in_url(LINK).as_deref(), Some(LINK));
        for link in [
            LINK.replace("auth.x.ai", "auth.x.ai.evil.test"),
            LINK.replace("https://", "http://"),
            LINK.replace("127.0.0.1%3A56121", "example.com%3A56121"),
            LINK.replace("56121", "80"),
            LINK.replace("%2Fcallback", "%2Fother"),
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

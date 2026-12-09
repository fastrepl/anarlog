//! One `antigravity-acp` process spoken to over the Agent Client Protocol: newline-delimited
//! JSON-RPC on stdin and stdout. The agent prints its Google sign-in link as a plain line instead
//! of a message, so both output streams are watched for it.

use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin},
    sync::{Mutex as AsyncMutex, mpsc, oneshot},
};

use crate::{Error, Runtime};

/// The line the agent writes, on stdout or stderr depending on its version, when it starts a
/// Google sign-in.
pub const SIGN_IN_PREFIX: &str = "Open the following link to authenticate the ACP server: ";
const MAX_LINE: usize = 16 * 1024 * 1024;
const MAX_STDERR_LINE: usize = 64 * 1024;
const MAX_URL: usize = 16 * 1024;
const STOPPED: &str = "Google Antigravity stopped unexpectedly.";

/// Environment that could pick another sign-in, account or runtime than Anarlog's own profile.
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

/// A request that failed: the agent's JSON-RPC error, or the process went away.
#[derive(Debug)]
pub enum Call {
    Rpc { code: i64, message: String },
    Stopped(Error),
}

impl Call {
    /// The agent answers `-32000` when it has no usable Google sign-in.
    pub fn into_error(self) -> Error {
        match self {
            Self::Rpc { code: -32000, .. } => Error::SignInRequired,
            Self::Rpc { message, .. } => {
                Error::Failed(format!("Google Antigravity: {}", truncate(&message, 300)))
            }
            Self::Stopped(error) => error,
        }
    }
}

/// What the agent sent on its own: a `session/update`, or a request for a tool Anarlog never
/// grants (permissions, files, terminals).
pub enum Incoming {
    Update(Value),
    ToolRequest,
}

#[derive(Default)]
struct State {
    pending: HashMap<u64, oneshot::Sender<Result<Value, Call>>>,
    closed: Option<Error>,
}

impl State {
    fn close(&mut self, error: Error) {
        let error = self.closed.get_or_insert(error).clone();
        for (_, waiter) in self.pending.drain() {
            let _ = waiter.send(Err(Call::Stopped(error.clone())));
        }
    }
}

type Shared = Arc<Mutex<State>>;
type Stdin = Arc<AsyncMutex<Option<ChildStdin>>>;

pub struct Agent {
    child: Child,
    stdin: Stdin,
    state: Shared,
    next_id: AtomicU64,
    incoming: Option<mpsc::UnboundedReceiver<Incoming>>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "the one place the agent process is created"
)]
fn command(runtime: &Runtime) -> tokio::process::Command {
    #[cfg_attr(not(windows), expect(unused_mut))]
    let mut command = tokio::process::Command::new(&runtime.program);
    // A Windows release build has no console, so a console program would open a window.
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

/// A command Python's `webbrowser` runs instead of a browser and that reports success, so the
/// agent never opens a page by itself. Anarlog opens the link it prints when a person signs in.
pub fn browser_command() -> String {
    if cfg!(windows) {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        // `webbrowser` splits this with `shlex`, which reads backslashes as escapes.
        format!(
            "{}/System32/cmd.exe /d /c exit 0 %s",
            root.replace('\\', "/")
        )
    } else {
        ["/usr/bin/true", "/bin/true"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .unwrap_or("true")
            .into()
    }
}

impl Agent {
    /// Starts the agent on `profile`, its private `GEMINI_HOME`. Sign-in links go to
    /// `sign_in`; without it a link means the saved sign-in is gone, and every call fails with
    /// [`Error::SignInRequired`].
    pub fn spawn(
        runtime: &Runtime,
        profile: &Path,
        cwd: &Path,
        sign_in: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<Self, Error> {
        let mut command = command(runtime);
        command
            .args(&runtime.args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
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
        let mut child = command.spawn().map_err(|error| {
            Error::Failed(format!("Couldn't start Google Antigravity: {error}"))
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Failed(STOPPED.into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| Error::Failed(STOPPED.into()))?;
        let stdin: Stdin = Arc::new(AsyncMutex::new(child.stdin.take()));
        let state = Shared::default();
        let (incoming_tx, incoming) = mpsc::unbounded_channel();
        let links = Links {
            state: state.clone(),
            sign_in,
        };
        tokio::spawn(read_stdout(
            BufReader::new(stdout),
            state.clone(),
            stdin.clone(),
            incoming_tx,
            links.clone(),
        ));
        tokio::spawn(read_stderr(BufReader::new(stderr), links));
        Ok(Self {
            child,
            stdin,
            state,
            next_id: AtomicU64::new(1),
            incoming: Some(incoming),
        })
    }

    /// What the agent sends on its own. Taken once, so it can be read while a request waits.
    pub fn incoming(&mut self) -> mpsc::UnboundedReceiver<Incoming> {
        self.incoming.take().expect("incoming is taken once")
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, Call> {
        self.send(method, params).await?.await
    }

    /// Writes a request and returns its reply still to come, so the caller knows the whole
    /// request went out.
    pub async fn send(
        &self,
        method: &str,
        params: Value,
    ) -> Result<impl Future<Output = Result<Value, Call>> + '_, Call> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.state.lock().expect("agent state");
            if let Some(error) = &state.closed {
                return Err(Call::Stopped(error.clone()));
            }
            state.pending.insert(id, tx);
        }
        let sent = write(
            &self.stdin,
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .await;
        if sent.is_err() {
            self.state.lock().expect("agent state").pending.remove(&id);
            return Err(Call::Stopped(self.closed_error()));
        }
        Ok(async move {
            rx.await
                .unwrap_or_else(|_| Err(Call::Stopped(self.closed_error())))
        })
    }

    pub async fn notify(&self, method: &str, params: Value) {
        let _ = write(
            &self.stdin,
            &json!({"jsonrpc": "2.0", "method": method, "params": params}),
        )
        .await;
    }

    fn closed_error(&self) -> Error {
        self.state
            .lock()
            .expect("agent state")
            .closed
            .clone()
            .unwrap_or_else(|| Error::Failed(STOPPED.into()))
    }

    /// Lets the agent exit by closing its input, then stops it if it hasn't within 2 seconds, so
    /// cleanup after a quit fits in the runtime's shutdown grace.
    pub async fn close(mut self) {
        self.stdin.lock().await.take();
        if tokio::time::timeout(Duration::from_secs(2), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }
}

async fn write(stdin: &Stdin, message: &Value) -> std::io::Result<()> {
    let mut line = message.to_string();
    line.push('\n');
    let mut stdin = stdin.lock().await;
    let pipe = stdin
        .as_mut()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
    pipe.write_all(line.as_bytes()).await?;
    pipe.flush().await
}

#[derive(Clone)]
struct Links {
    state: Shared,
    sign_in: Option<mpsc::UnboundedSender<String>>,
}

impl Links {
    fn found(&self, raw: &str) {
        let link = sign_in_url(raw.trim_end_matches(['\r', '\n']));
        let mut state = self.state.lock().expect("agent state");
        match (&self.sign_in, link) {
            (Some(sign_in), Some(link)) => {
                let _ = sign_in.send(link);
            }
            (Some(_), None) => state.close(Error::Failed(
                "Google Antigravity returned an invalid Google sign-in link.".into(),
            )),
            (None, _) => state.close(Error::SignInRequired),
        }
    }
}

async fn read_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<bool> {
    line.clear();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if too_long {
                Err(std::io::ErrorKind::InvalidData.into())
            } else {
                Ok(!line.is_empty())
            };
        }
        let (end, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        if line.len() + end > limit {
            too_long = true;
        } else {
            line.extend_from_slice(&available[..end]);
        }
        reader.consume(end);
        if done {
            return if too_long {
                Err(std::io::ErrorKind::InvalidData.into())
            } else {
                Ok(true)
            };
        }
    }
}

async fn read_stdout(
    mut reader: impl AsyncBufRead + Unpin,
    state: Shared,
    stdin: Stdin,
    incoming: mpsc::UnboundedSender<Incoming>,
    links: Links,
) {
    let mut line = Vec::new();
    let stopped = loop {
        match read_line(&mut reader, &mut line, MAX_LINE).await {
            Ok(true) => {}
            Ok(false) => break Error::Failed(STOPPED.into()),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                break Error::Failed("Google Antigravity sent a message that is too large.".into());
            }
            Err(_) => break Error::Failed(STOPPED.into()),
        }
        let text = String::from_utf8_lossy(&line);
        if let Some(link) = text.strip_prefix(SIGN_IN_PREFIX) {
            links.found(link);
            continue;
        }
        // Anything else that isn't a message, like a runtime warning, is not part of the protocol.
        let Ok(message) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        dispatch(message, &state, &stdin, &incoming).await;
    };
    state.lock().expect("agent state").close(stopped);
}

async fn dispatch(
    message: Value,
    state: &Shared,
    stdin: &Stdin,
    incoming: &mpsc::UnboundedSender<Incoming>,
) {
    let method = message["method"].as_str();
    match (method, message.get("id")) {
        (None, Some(id)) => {
            let Some(id) = id.as_u64() else { return };
            let result = match message.get("error") {
                Some(error) => Err(Call::Rpc {
                    code: error["code"].as_i64().unwrap_or(0),
                    message: error["message"].as_str().unwrap_or_default().to_owned(),
                }),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            if let Some(waiter) = state.lock().expect("agent state").pending.remove(&id) {
                let _ = waiter.send(result);
            }
        }
        (Some(method), Some(id)) => {
            // Meeting notes never need the agent's tools: deny every one and say so.
            let reply = if method == "session/request_permission" {
                json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "cancelled"}}})
            } else {
                json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32601,
                    "message": "Anarlog doesn't give Google Antigravity tools or files.",
                }})
            };
            let _ = write(stdin, &reply).await;
            let _ = incoming.send(Incoming::ToolRequest);
        }
        (Some("session/update"), None) => {
            let _ = incoming.send(Incoming::Update(
                message.get("params").cloned().unwrap_or(Value::Null),
            ));
        }
        _ => {}
    }
}

async fn read_stderr(mut reader: impl AsyncBufRead + Unpin, links: Links) {
    let mut line = Vec::new();
    loop {
        match read_line(&mut reader, &mut line, MAX_STDERR_LINE).await {
            Ok(true) => {}
            Ok(false) => return,
            // A long diagnostic line can't be a sign-in link; skip it.
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(_) => return,
        }
        let text = String::from_utf8_lossy(&line);
        if let Some(link) = text.strip_prefix(SIGN_IN_PREFIX) {
            links.found(link);
        }
    }
}

/// The agent's Google sign-in link, if it is one: Google's OAuth page answering to a loopback
/// address on this computer.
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

    #[tokio::test]
    async fn lines_over_the_limit_fail_without_reading_them_whole() {
        let data = format!("{}\nnext\n", "x".repeat(100));
        let mut reader = BufReader::with_capacity(16, data.as_bytes());
        let mut line = Vec::new();
        assert!(read_line(&mut reader, &mut line, 50).await.is_err());
        assert!(read_line(&mut reader, &mut line, 50).await.unwrap());
        assert_eq!(line, b"next\n");
        assert!(!read_line(&mut reader, &mut line, 50).await.unwrap());
    }
}

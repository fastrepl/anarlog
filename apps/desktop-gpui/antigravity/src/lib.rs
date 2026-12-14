//! Google Antigravity as an AI provider. Anarlog runs Google's official `antigravity-acp` agent,
//! signs it in through the agent's own Google sign-in into a profile only Anarlog uses, and asks
//! it for one reply at a time over the Agent Client Protocol. Anarlog never reads the agent's
//! tokens or calls Google itself.

mod agent;
pub mod release;
mod runtime;

pub use agent::{SIGN_IN_PREFIX, browser_command, sign_in_url};
pub use runtime::{Runtime, Source};

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use agent::{Agent, Call, Incoming};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
/// Starting the agent and opening a session, before any reply.
const START_TIMEOUT: Duration = Duration::from_secs(120);
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const MAX_ACCOUNT_BYTES: u64 = 256 * 1024;
/// Transcripts are untrusted text, so the agent is told to answer from them alone. Any tool it
/// tries anyway ends the reply.
const GUARD: &str = "Use only the input below. Do not use tools, read or write files, run commands, browse, or ask questions.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// No Google sign-in in Anarlog's profile, or it expired.
    SignInRequired,
    /// Neither a compatible `antigravity-acp` on `PATH` nor a downloaded one.
    NotInstalled,
    /// Google publishes no build of the agent for this computer.
    Unsupported,
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignInRequired => f.write_str(
                "Sign in to Google Antigravity again in Settings → AI → Summaries and chat.",
            ),
            Self::NotInstalled => {
                f.write_str("Set up Google Antigravity in Settings → AI → Summaries and chat.")
            }
            Self::Unsupported => {
                f.write_str("Google doesn't publish Google Antigravity for this computer.")
            }
            Self::Cancelled => f.write_str("Cancelled."),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
}

/// The signed-in account's models, as the agent listed them at sign-in.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub models: Vec<Model>,
    #[serde(default)]
    pub default_model: Option<String>,
}

pub enum Event {
    Text(String),
    Reasoning(String),
}

/// Everything under `root` belongs to Anarlog: `profile` is the agent's `GEMINI_HOME` with its
/// Google sign-in, `runtime` the downloaded agent, `account.json` the model list.
#[derive(Clone)]
pub struct Antigravity {
    root: PathBuf,
    client_version: String,
    /// Sign-in, sign-out and runtime changes wait for replies in flight, and replies for them.
    lock: Arc<RwLock<()>>,
    /// Cancelled when Anarlog quits.
    closing: CancellationToken,
}

impl Antigravity {
    pub fn new(root: PathBuf, client_version: impl Into<String>) -> Self {
        Self {
            root,
            client_version: client_version.into(),
            lock: Arc::default(),
            closing: CancellationToken::new(),
        }
    }

    /// For Anarlog's quit: stops sign-in and replies in flight, and returns once each has
    /// stopped its agent and deleted its conversation. Nothing starts afterwards.
    pub async fn close(&self) {
        self.closing.cancel();
        let _idle = self.lock.write().await;
    }

    /// Resolves once `cancel` fires or Anarlog quits.
    async fn stopped(&self, cancel: &CancellationToken) {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = self.closing.cancelled() => {}
        }
    }

    fn profile(&self) -> PathBuf {
        self.root.join("profile")
    }

    fn runtimes(&self) -> PathBuf {
        self.root.join("runtime")
    }

    fn account_path(&self) -> PathBuf {
        self.root.join("account.json")
    }

    /// A compatible `antigravity-acp` on `PATH`, else the downloaded agent.
    pub async fn runtime(&self) -> Result<Runtime, Error> {
        // Checking a PATH agent starts it, which mustn't happen once quit begins.
        if self.closing.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let profile = self.profile();
        prepare_profile(&profile)?;
        let found = tokio::select! {
            biased;
            _ = self.closing.cancelled() => return Err(Error::Cancelled),
            found = runtime::from_path(&profile, &self.client_version) => found,
        };
        if let Some(runtime) = found {
            return Ok(runtime);
        }
        if release::current().is_none() {
            return Err(Error::Unsupported);
        }
        runtime::managed(&self.runtimes()).ok_or(Error::NotInstalled)
    }

    /// Where the agent would come from, found without starting it. A `PATH` agent is only
    /// checked once it's used, through [`Antigravity::runtime`].
    pub fn located(&self) -> Result<Source, Error> {
        if runtime::path_candidate().is_some() {
            return Ok(Source::Path);
        }
        if release::current().is_none() {
            return Err(Error::Unsupported);
        }
        runtime::managed(&self.runtimes())
            .map(|_| Source::Managed)
            .ok_or(Error::NotInstalled)
    }

    /// Whether Anarlog's own download is on disk, which Remove deletes.
    pub fn downloaded(&self) -> bool {
        runtime::managed(&self.runtimes()).is_some()
    }

    /// Downloads Google's archive (`release::current()`), checks its size and SHA-256, unpacks it and
    /// starts it once to check it is the agent. `progress` gets bytes received and expected.
    pub async fn install(
        &self,
        asset: &release::Asset,
        client: &reqwest::Client,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
        cancel: &CancellationToken,
    ) -> Result<Runtime, Error> {
        let _changing = tokio::select! {
            biased;
            _ = self.stopped(cancel) => return Err(Error::Cancelled),
            changing = self.lock.write() => changing,
        };
        let profile = self.profile();
        prepare_profile(&profile)?;
        runtime::install(
            &self.runtimes(),
            &profile,
            asset,
            client,
            progress,
            cancel,
            &self.client_version,
        )
        .await
    }

    /// Deletes the downloaded agent. The Google sign-in stays in the profile.
    pub async fn remove_runtime(&self) -> Result<(), Error> {
        let _changing = self.lock.write().await;
        remove_dir(&self.runtimes())
            .await
            .map_err(|error| Error::Failed(format!("Couldn't remove Google Antigravity: {error}")))
    }

    pub fn account(&self) -> Option<Account> {
        let path = self.account_path();
        let metadata = std::fs::metadata(&path).ok()?;
        if metadata.len() > MAX_ACCOUNT_BYTES {
            return None;
        }
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    fn save_account(&self, account: &Account) -> Result<(), Error> {
        let bytes =
            serde_json::to_vec(account).map_err(|error| Error::Failed(error.to_string()))?;
        std::fs::write(self.account_path(), bytes)
            .map_err(|error| Error::Failed(format!("Couldn't save the model list: {error}")))
    }

    fn forget_account(&self) -> std::io::Result<()> {
        match std::fs::remove_file(self.account_path()) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// Runs the agent's own Google sign-in (`oauth-personal`). `on_link` gets the sign-in page
    /// to open; Google sends the browser back to the agent on this computer.
    pub async fn sign_in(
        &self,
        runtime: &Runtime,
        on_link: &(dyn Fn(String) + Send + Sync),
        cancel: &CancellationToken,
    ) -> Result<Account, Error> {
        let _changing = tokio::select! {
            biased;
            _ = self.stopped(cancel) => return Err(Error::Cancelled),
            changing = self.lock.write() => changing,
        };
        let profile = self.profile();
        prepare_profile(&profile)?;
        let cwd = workspace()?;
        let (links_tx, mut links) = mpsc::unbounded_channel();
        let agent = Agent::spawn(runtime, &profile, cwd.path(), Some(links_tx))?;
        let mut session = None;
        let signing_in = async {
            let info = within(START_TIMEOUT, initialize(&agent, &self.client_version)).await?;
            let offered = info["authMethods"]
                .as_array()
                .is_some_and(|methods| methods.iter().any(|m| m["id"] == "oauth-personal"));
            if !offered {
                return Err(Error::Failed(
                    "This version of Google Antigravity doesn't offer Google sign-in.".into(),
                ));
            }
            let authenticate = agent.request("authenticate", json!({"methodId": "oauth-personal"}));
            let deadline = tokio::time::sleep(SIGN_IN_TIMEOUT);
            tokio::pin!(authenticate, deadline);
            loop {
                tokio::select! {
                    reply = &mut authenticate => {
                        reply.map_err(|call| match call {
                            Call::Rpc { message, .. } => Error::Failed(format!(
                                "Google sign-in didn't finish: {message}"
                            )),
                            Call::Stopped(error) => error,
                        })?;
                        break;
                    }
                    Some(link) = links.recv() => on_link(link),
                    _ = &mut deadline => {
                        return Err(Error::Failed("Google sign-in timed out. Try again.".into()));
                    }
                }
            }
            // The agent holds a sign-in from here on, so Sign out stays offered even if listing
            // the models fails.
            self.save_account(&Account::default())?;
            within(START_TIMEOUT, list_models(&agent, cwd.path(), &mut session)).await
        };
        let result = tokio::select! {
            biased;
            _ = self.stopped(cancel) => Err(Error::Cancelled),
            result = signing_in => result,
        };
        agent.close().await;
        let cleaned = remove_session_files(&profile, session.as_deref()).await;
        let account = result.and_then(|account| self.save_account(&account).map(|()| account));
        // A failed deletion is reported even after a sign-in that worked or was cancelled; one
        // that worked keeps its model list.
        cleaned.and(account)
    }

    /// Signs the agent out through its own `logout` when a runtime is there, then deletes the
    /// profile, so no Google sign-in stays on disk either way. The `logout` is best effort; the
    /// deletion isn't.
    pub async fn sign_out(&self, runtime: Option<&Runtime>) -> Result<(), Error> {
        let _changing = tokio::select! {
            biased;
            _ = self.closing.cancelled() => return Err(Error::Cancelled),
            changing = self.lock.write() => changing,
        };
        let profile = self.profile();
        if let Some(runtime) = runtime
            && profile.exists()
            && prepare_profile(&profile).is_ok()
            && let Ok(cwd) = workspace()
            && let Ok(agent) = Agent::spawn(runtime, &profile, cwd.path(), None)
        {
            let logout = async {
                let info = initialize(&agent, &self.client_version).await?;
                if info["agentCapabilities"]["auth"].get("logout").is_some() {
                    agent
                        .request("logout", json!({}))
                        .await
                        .map_err(Call::into_error)?;
                }
                Ok::<_, Error>(())
            };
            // Quit skips the agent's logout; deleting the profile below still signs out.
            tokio::select! {
                biased;
                _ = self.closing.cancelled() => {}
                _ = tokio::time::timeout(Duration::from_secs(30), logout) => {}
            }
            agent.close().await;
        }
        // The account file is what offers Sign out again, so it goes only with the profile.
        remove_dir(&profile).await.map_err(|error| {
            Error::Failed(format!("Couldn't remove the Google sign-in: {error}"))
        })?;
        self.forget_account()
            .map_err(|error| Error::Failed(format!("Couldn't remove the Google sign-in: {error}")))
    }

    /// One reply from `model` (the agent's default when empty), streamed into `events`.
    /// `instructions` go to the agent's system prompt when it accepts them, else ahead of the
    /// prompt.
    pub async fn generate(
        &self,
        runtime: &Runtime,
        model: &str,
        instructions: &str,
        prompt: &str,
        events: &mpsc::UnboundedSender<Event>,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let _using = tokio::select! {
            biased;
            _ = self.stopped(cancel) => return Err(Error::Cancelled),
            using = self.lock.read() => using,
        };
        let profile = self.profile();
        prepare_profile(&profile)?;
        let cwd = workspace()?;
        let mut agent = Agent::spawn(runtime, &profile, cwd.path(), None)?;
        let mut incoming = agent.incoming();
        let mut session = None;
        let result = async {
            let started = within(START_TIMEOUT, async {
                let info = initialize(&agent, &self.client_version).await?;
                let meta = &info["agentCapabilities"]["_meta"]["antigravity"];
                let appends = meta["systemPrompt"]["append"] == true;
                let mut params = json!({"cwd": cwd.path(), "mcpServers": []});
                if appends && !instructions.is_empty() {
                    params["_meta"] =
                        json!({"antigravity": {"systemPrompt": {"append": instructions}}});
                }
                let created = agent
                    .request("session/new", params)
                    .await
                    .map_err(Call::into_error)?;
                let id = session_id(&created)?;
                session = Some(id.clone());
                select_model(&agent, &id, &created, model).await?;
                Ok((id, appends))
            });
            // A Stop before the prompt goes out keeps the transcript from the agent.
            let (id, appends) = tokio::select! {
                biased;
                _ = self.stopped(cancel) => return Err(Error::Cancelled),
                started = started => started?,
            };
            let mut text = String::from(GUARD);
            if !appends && !instructions.is_empty() {
                text.push_str("\n\n");
                text.push_str(instructions);
            }
            text.push_str("\n\n");
            text.push_str(prompt);
            let mut reply = Reply {
                session: &id,
                events,
                bytes: 0,
            };
            let deadline = tokio::time::sleep(REPLY_TIMEOUT);
            tokio::pin!(deadline);
            let late = || Error::Failed("Google Antigravity didn't answer in time.".into());
            // A Stop while the prompt is still being written leaves half a message, so nothing
            // more is written before the agent is closed.
            let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]});
            let prompt = tokio::select! {
                biased;
                _ = self.stopped(cancel) => return Err(Error::Cancelled),
                sent = agent.send("session/prompt", params) => sent.map_err(Call::into_error)?,
                _ = &mut deadline => return Err(late()),
            };
            tokio::pin!(prompt);
            let done = loop {
                tokio::select! {
                    biased;
                    _ = self.stopped(cancel) => {
                        let notice = agent.notify("session/cancel", json!({"sessionId": id}));
                        let _ = tokio::time::timeout(Duration::from_secs(1), notice).await;
                        return Err(Error::Cancelled);
                    }
                    done = &mut prompt => break done.map_err(Call::into_error)?,
                    Some(message) = incoming.recv() => reply.handle(message)?,
                    _ = &mut deadline => return Err(late()),
                }
            };
            // Updates sent before the reply are queued ahead of it.
            while let Ok(message) = incoming.try_recv() {
                reply.handle(message)?;
            }
            match done["stopReason"].as_str() {
                Some("end_turn") => Ok(()),
                Some("cancelled") => Err(Error::Cancelled),
                Some("refusal") => Err(Error::Failed(
                    "Google Antigravity declined to answer this request.".into(),
                )),
                Some("max_tokens" | "max_turn_requests") => Err(Error::Failed(
                    "Google Antigravity's reply was cut off before it finished.".into(),
                )),
                other => Err(Error::Failed(format!(
                    "Google Antigravity ended the reply without finishing it ({}).",
                    other.unwrap_or("no reason given")
                ))),
            }
        }
        .await;
        agent.close().await;
        let cleaned = remove_session_files(&profile, session.as_deref()).await;
        if result == Err(Error::SignInRequired) {
            let _ = self.forget_account();
        }
        // A failed deletion is reported even over a Stop: the conversation is still on disk.
        cleaned.and(result)
    }
}

struct Reply<'a> {
    session: &'a str,
    events: &'a mpsc::UnboundedSender<Event>,
    bytes: usize,
}

impl Reply<'_> {
    fn handle(&mut self, message: Incoming) -> Result<(), Error> {
        let update = match message {
            Incoming::ToolRequest => return Err(tool_attempt()),
            Incoming::Update(update) => update,
        };
        if update["sessionId"] != self.session {
            return Ok(());
        }
        let update = &update["update"];
        let text = || {
            (update["content"]["type"] == "text")
                .then(|| update["content"]["text"].as_str())
                .flatten()
                .unwrap_or_default()
                .to_owned()
        };
        let event = match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => Event::Text(text()),
            Some("agent_thought_chunk") => Event::Reasoning(text()),
            Some("tool_call" | "tool_call_update") => return Err(tool_attempt()),
            _ => return Ok(()),
        };
        let (Event::Text(chunk) | Event::Reasoning(chunk)) = &event;
        self.bytes += chunk.len();
        if self.bytes > MAX_REPLY_BYTES {
            return Err(Error::Failed(
                "Google Antigravity's reply was too long.".into(),
            ));
        }
        let _ = self.events.send(event);
        Ok(())
    }
}

async fn within<T>(
    limit: Duration,
    work: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
        Err(Error::Failed(
            "Google Antigravity didn't respond in time.".into(),
        ))
    })
}

fn tool_attempt() -> Error {
    Error::Failed(
        "Google Antigravity tried to use a tool, which Anarlog doesn't allow, so the reply was stopped."
            .into(),
    )
}

pub(crate) async fn initialize(agent: &Agent, client_version: &str) -> Result<Value, Error> {
    agent
        .request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false,
                },
                "clientInfo": {"name": "anarlog", "title": "Anarlog", "version": client_version},
            }),
        )
        .await
        .map_err(Call::into_error)
}

fn session_id(created: &Value) -> Result<String, Error> {
    created["sessionId"]
        .as_str()
        .filter(|id| is_session_id(id))
        .map(str::to_owned)
        .ok_or_else(|| Error::Failed("Google Antigravity didn't start a session.".into()))
}

fn is_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

async fn list_models(
    agent: &Agent,
    cwd: &Path,
    session: &mut Option<String>,
) -> Result<Account, Error> {
    let created = agent
        .request("session/new", json!({"cwd": cwd, "mcpServers": []}))
        .await
        .map_err(Call::into_error)?;
    *session = Some(session_id(&created)?);
    Ok(account(&created))
}

/// The `model` select among the session's config options, where the agent lists its models.
fn model_option(created: &Value) -> Option<&Value> {
    created["configOptions"].as_array()?.iter().find(|option| {
        (option["id"] == "model" || option["configId"] == "model") && option["type"] == "select"
    })
}

pub(crate) fn account(created: &Value) -> Account {
    let mut models = Vec::new();
    let mut default_model = None;
    if let Some(option) = model_option(created) {
        default_model = option["currentValue"].as_str().map(str::to_owned);
        let mut stack: Vec<&Value> = option["options"].as_array().into_iter().flatten().collect();
        stack.reverse();
        while let Some(entry) = stack.pop() {
            if let Some(group) = entry["options"].as_array() {
                stack.extend(group.iter().rev());
            } else if let Some(id) = entry["value"].as_str() {
                let name = entry["name"].as_str().unwrap_or(id);
                models.push(Model {
                    id: id.into(),
                    name: name.into(),
                });
            }
        }
    } else if let Some(available) = created["models"]["availableModels"].as_array() {
        default_model = created["models"]["currentModelId"]
            .as_str()
            .map(str::to_owned);
        models = available
            .iter()
            .filter_map(|model| {
                let id = model["modelId"].as_str()?;
                Some(Model {
                    id: id.into(),
                    name: model["name"].as_str().unwrap_or(id).into(),
                })
            })
            .collect();
    }
    let mut seen = std::collections::HashSet::new();
    models.retain(|model| seen.insert(model.id.clone()));
    Account {
        models,
        default_model,
    }
}

/// Switches the session to `model`. A model the account doesn't offer is an error, never a
/// quiet switch to another one.
async fn select_model(
    agent: &Agent,
    session: &str,
    created: &Value,
    model: &str,
) -> Result<(), Error> {
    let listed = account(created);
    if model.is_empty() || listed.default_model.as_deref() == Some(model) {
        return Ok(());
    }
    if !listed.models.iter().any(|entry| entry.id == model) {
        return Err(Error::Failed(format!(
            "{model} isn't available for this Google account. Choose another model in Settings → AI → Summaries and chat."
        )));
    }
    let request = if model_option(created).is_some() {
        agent.request(
            "session/set_config_option",
            json!({"sessionId": session, "configId": "model", "value": model}),
        )
    } else {
        agent.request(
            "session/set_model",
            json!({"sessionId": session, "modelId": model}),
        )
    };
    request.await.map(drop).map_err(Call::into_error)
}

/// A private, empty working directory: the agent has nothing to read there.
fn workspace() -> Result<tempfile::TempDir, Error> {
    tempfile::Builder::new()
        .prefix("anarlog-antigravity-")
        .tempdir()
        .map_err(|error| Error::Failed(format!("Couldn't prepare Google Antigravity: {error}")))
}

/// Creates the agent's private profile and pins its sign-in to the personal Google account, so
/// an API key or another method in the environment is never used.
fn prepare_profile(profile: &Path) -> Result<(), Error> {
    let failed = |error: std::io::Error| {
        Error::Failed(format!("Couldn't prepare Google Antigravity: {error}"))
    };
    let settings = profile.join("antigravity-acp");
    for dir in [profile, settings.as_path()] {
        std::fs::create_dir_all(dir).map_err(failed)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(failed)?;
        }
    }
    std::fs::write(
        settings.join("settings.json"),
        "{\"auth\":{\"type\":\"oauth-personal\"}}\n",
    )
    .map_err(failed)
}

/// The agent keeps each conversation in the profile; a reply's transcript shouldn't outlive it.
async fn remove_session_files(profile: &Path, id: Option<&str>) -> Result<(), Error> {
    let Some(id) = id.filter(|id| is_session_id(id)) else {
        return Ok(());
    };
    let data = profile.join("antigravity-acp");
    let conversations = data.join("conversations");
    let mut files: Vec<_> = [".db", ".db-wal", ".db-shm", ".db-journal", ".meta"]
        .iter()
        .map(|suffix| conversations.join(format!("{id}{suffix}")))
        .collect();
    files.push(data.join("annotations").join(format!("{id}.pbtxt")));
    let mut removed = remove_dir(&data.join("brain").join(id)).await;
    for file in files {
        removed = removed.and(match tokio::fs::remove_file(file).await {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        });
    }
    removed.map_err(|error| {
        Error::Failed(format!(
            "Couldn't delete Google Antigravity's copy of the conversation: {error}"
        ))
    })
}

async fn remove_dir(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_come_from_the_model_select_including_groups() {
        let created = json!({
            "sessionId": "s",
            "configOptions": [
                {"id": "mode", "type": "select", "currentValue": "default", "options": [{"value": "default", "name": "Default"}]},
                {"id": "model", "type": "select", "currentValue": "gemini-3-flash", "options": [
                    {"value": "gemini-3-flash", "name": "Gemini 3 Flash"},
                    {"group": "older", "name": "Older", "options": [{"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"}]},
                ]},
            ],
            "models": {"currentModelId": "ignored", "availableModels": [{"modelId": "ignored", "name": "Ignored"}]},
        });
        let listed = account(&created);
        assert_eq!(listed.default_model.as_deref(), Some("gemini-3-flash"));
        assert_eq!(
            listed
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["gemini-3-flash", "gemini-2.5-pro"]
        );
        let legacy = account(
            &json!({"models": {"currentModelId": "a", "availableModels": [{"modelId": "a", "name": "A"}, {"modelId": "b"}]}}),
        );
        assert_eq!(
            legacy.models[1],
            Model {
                id: "b".into(),
                name: "b".into()
            }
        );
    }
}

mod agent;

pub use agent::sign_in_url;

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use agent::{Agent, Call, into_error};
use desktop_acp::Incoming;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
const START_TIMEOUT: Duration = Duration::from_secs(120);
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const MAX_ACCOUNT_BYTES: u64 = 256 * 1024;
const SIGN_IN_METHOD: &str = "grok.com";
const SIGNED_IN_METHOD: &str = "cached_token";
const ARGS: &[&str] = &[
    "--no-auto-update",
    "--disable-web-search",
    "agent",
    "--no-leader",
    "stdio",
];
const GUARD: &str = "Use only the input below. Do not use tools, read or write files, run commands, browse, or ask questions.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    SignInRequired,
    NotInstalled,
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignInRequired => {
                f.write_str("Sign in to Grok Build again in Settings → Intelligence.")
            }
            Self::NotInstalled => f.write_str(
                "Install Grok Build from xAI (docs.grok.com/build), then set it up in Settings → Intelligence.",
            ),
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Runtime {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl Runtime {
    pub fn locate(path: Option<&OsStr>, home: Option<&Path>) -> Option<Self> {
        let name = if cfg!(windows) { "grok.exe" } else { "grok" };
        let on_path = path
            .into_iter()
            .flat_map(std::env::split_paths)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name));
        let installed = home.map(|home| home.join(".grok").join("bin").join(name));
        on_path
            .chain(installed)
            .find(|program| is_executable(program))
            .map(|program| Self {
                program,
                args: ARGS.iter().map(|arg| (*arg).to_owned()).collect(),
            })
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    metadata.is_file()
}

#[derive(Clone)]
pub struct GrokBuild {
    root: PathBuf,
    client_version: String,
    lock: Arc<RwLock<()>>,
    closing: CancellationToken,
}

impl GrokBuild {
    pub fn new(root: PathBuf, client_version: impl Into<String>) -> Self {
        Self {
            root,
            client_version: client_version.into(),
            lock: Arc::default(),
            closing: CancellationToken::new(),
        }
    }

    pub async fn close(&self) {
        self.closing.cancel();
        let _idle = self.lock.write().await;
    }

    async fn stopped(&self, cancel: &CancellationToken) {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = self.closing.cancelled() => {}
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn account_path(&self) -> PathBuf {
        self.root.join("account.json")
    }

    pub fn runtime(&self) -> Result<Runtime, Error> {
        if self.closing.is_cancelled() {
            return Err(Error::Cancelled);
        }
        Runtime::locate(
            std::env::var_os("PATH").as_deref(),
            dirs::home_dir().as_deref(),
        )
        .ok_or(Error::NotInstalled)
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
        let home = self.home();
        prepare_home(&home)?;
        let cwd = workspace()?;
        let agent = agent::spawn(runtime, &home, cwd.path())?;
        let signing_in = async {
            let info = within(START_TIMEOUT, initialize(&agent, &self.client_version)).await?;
            if !offers(&info, SIGN_IN_METHOD) {
                return Err(Error::Failed(
                    "This version of Grok Build doesn't offer Grok sign-in.".into(),
                ));
            }
            let authenticate = agent.request(
                "authenticate",
                json!({"methodId": SIGN_IN_METHOD, "_meta": {"use_oauth": true}}),
            );
            let link = sign_in_link(&agent);
            let deadline = tokio::time::sleep(SIGN_IN_TIMEOUT);
            tokio::pin!(authenticate, link, deadline);
            let mut linked = false;
            loop {
                tokio::select! {
                    reply = &mut authenticate => {
                        reply.map_err(|call| match call {
                            Call::Rpc { message, .. } => Error::Failed(format!(
                                "Grok sign-in didn't finish: {message}"
                            )),
                            Call::Stopped(error) => error,
                        })?;
                        break;
                    }
                    link = &mut link, if !linked => {
                        linked = true;
                        on_link(link?);
                    }
                    _ = &mut deadline => {
                        return Err(Error::Failed("Grok sign-in timed out. Try again.".into()));
                    }
                }
            }
            self.save_account(&Account::default())?;
            within(START_TIMEOUT, list_models(&agent, cwd.path())).await
        };
        let result = tokio::select! {
            biased;
            _ = self.stopped(cancel) => Err(Error::Cancelled),
            result = signing_in => result,
        };
        agent.close().await;
        let cleaned = remove_session_files(&home, cwd.path()).await;
        let account = result.and_then(|account| self.save_account(&account).map(|()| account));
        cleaned.and(account)
    }

    pub async fn sign_out(&self, runtime: Option<&Runtime>) -> Result<(), Error> {
        let _changing = tokio::select! {
            biased;
            _ = self.closing.cancelled() => return Err(Error::Cancelled),
            changing = self.lock.write() => changing,
        };
        let home = self.home();
        if let Some(runtime) = runtime
            && home.exists()
            && let Ok(cwd) = workspace()
            && let Ok(agent) = agent::spawn(runtime, &home, cwd.path())
        {
            let logout = async {
                initialize(&agent, &self.client_version).await?;
                agent
                    .request("_x.ai/auth/logout", json!({"scope": null}))
                    .await
                    .map_err(into_error)?;
                Ok::<_, Error>(())
            };
            tokio::select! {
                biased;
                _ = self.closing.cancelled() => {}
                _ = tokio::time::timeout(Duration::from_secs(30), logout) => {}
            }
            agent.close().await;
        }
        let failed = |error: std::io::Error| {
            Error::Failed(format!("Couldn't remove the Grok Build sign-in: {error}"))
        };
        remove_dir(&home).await.map_err(failed)?;
        self.forget_account().map_err(failed)
    }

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
        let home = self.home();
        prepare_home(&home)?;
        let cwd = workspace()?;
        let mut agent = agent::spawn(runtime, &home, cwd.path())?;
        let mut incoming = agent.incoming();
        let result = async {
            let started = within(START_TIMEOUT, async {
                let info = initialize(&agent, &self.client_version).await?;
                if !offers(&info, SIGNED_IN_METHOD) {
                    return Err(Error::SignInRequired);
                }
                agent
                    .request(
                        "authenticate",
                        json!({"methodId": SIGNED_IN_METHOD, "_meta": {"headless": true}}),
                    )
                    .await
                    .map_err(|call| match call {
                        Call::Rpc { .. } => Error::SignInRequired,
                        Call::Stopped(error) => error,
                    })?;
                let created = agent
                    .request("session/new", json!({"cwd": cwd.path(), "mcpServers": []}))
                    .await
                    .map_err(into_error)?;
                let id = session_id(&created)?;
                select_model(&agent, &id, &created, model).await?;
                Ok(id)
            });
            let id = tokio::select! {
                biased;
                _ = self.stopped(cancel) => return Err(Error::Cancelled),
                started = started => started?,
            };
            let mut text = String::from(GUARD);
            if !instructions.is_empty() {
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
            let late = || Error::Failed("Grok Build didn't answer in time.".into());
            let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]});
            let prompt = tokio::select! {
                biased;
                _ = self.stopped(cancel) => return Err(Error::Cancelled),
                sent = agent.send("session/prompt", params) => sent.map_err(into_error)?,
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
                    done = &mut prompt => break done.map_err(into_error)?,
                    Some(message) = incoming.recv() => reply.handle(message)?,
                    _ = &mut deadline => return Err(late()),
                }
            };
            while let Ok(message) = incoming.try_recv() {
                reply.handle(message)?;
            }
            match done["stopReason"].as_str() {
                Some("end_turn") => Ok(()),
                Some("cancelled") => Err(Error::Cancelled),
                Some("refusal") => Err(Error::Failed(
                    "Grok Build declined to answer this request.".into(),
                )),
                Some("max_tokens" | "max_turn_requests") => Err(Error::Failed(
                    "Grok Build's reply was cut off before it finished.".into(),
                )),
                other => Err(Error::Failed(format!(
                    "Grok Build ended the reply without finishing it ({}).",
                    other.unwrap_or("no reason given")
                ))),
            }
        }
        .await;
        agent.close().await;
        let cleaned = remove_session_files(&home, cwd.path()).await;
        if result == Err(Error::SignInRequired) {
            let _ = self.forget_account();
        }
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
            return Err(Error::Failed("Grok Build's reply was too long.".into()));
        }
        let _ = self.events.send(event);
        Ok(())
    }
}

async fn within<T>(
    limit: Duration,
    work: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| Err(Error::Failed("Grok Build didn't respond in time.".into())))
}

fn tool_attempt() -> Error {
    Error::Failed(
        "Grok Build tried to use a tool, which Anarlog doesn't allow, so the reply was stopped."
            .into(),
    )
}

async fn initialize(agent: &Agent, client_version: &str) -> Result<Value, Error> {
    let info = agent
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
        .map_err(into_error)?;
    if info["_meta"]["grokShell"] != true {
        return Err(Error::Failed(
            "The grok program Anarlog found isn't xAI's Grok Build.".into(),
        ));
    }
    Ok(info)
}

fn offers(info: &Value, method: &str) -> bool {
    info["authMethods"]
        .as_array()
        .is_some_and(|methods| methods.iter().any(|entry| entry["id"] == method))
}

async fn sign_in_link(agent: &Agent) -> Result<String, Error> {
    loop {
        let reply = agent
            .request("_x.ai/auth/get_url", json!({}))
            .await
            .map_err(into_error)?;
        if let Some(raw) = reply["auth_url"].as_str() {
            return sign_in_url(raw).ok_or_else(|| {
                Error::Failed("Grok Build returned an invalid xAI sign-in link.".into())
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn session_id(created: &Value) -> Result<String, Error> {
    created["sessionId"]
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .map(str::to_owned)
        .ok_or_else(|| Error::Failed("Grok Build didn't start a session.".into()))
}

async fn list_models(agent: &Agent, cwd: &Path) -> Result<Account, Error> {
    let created = agent
        .request("session/new", json!({"cwd": cwd, "mcpServers": []}))
        .await
        .map_err(into_error)?;
    session_id(&created)?;
    Ok(account(&created))
}

fn first_party(id: &str) -> bool {
    id.starts_with("grok-")
}

fn current_model(created: &Value) -> Option<&str> {
    created["models"]["currentModelId"].as_str()
}

fn account(created: &Value) -> Account {
    let mut models: Vec<Model> = created["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let id = model["modelId"].as_str().filter(|id| first_party(id))?;
            Some(Model {
                id: id.into(),
                name: model["name"].as_str().unwrap_or(id).into(),
            })
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    models.retain(|model| seen.insert(model.id.clone()));
    let default_model = current_model(created)
        .filter(|id| models.iter().any(|model| model.id == *id))
        .map(str::to_owned);
    Account {
        models,
        default_model,
    }
}

async fn select_model(
    agent: &Agent,
    session: &str,
    created: &Value,
    model: &str,
) -> Result<(), Error> {
    let listed = account(created);
    let chosen = if model.is_empty() {
        listed
            .default_model
            .clone()
            .or_else(|| listed.models.first().map(|entry| entry.id.clone()))
            .ok_or_else(|| {
                Error::Failed("Grok Build didn't offer a Grok model for this account.".into())
            })?
    } else if listed.models.iter().any(|entry| entry.id == model) {
        model.to_owned()
    } else {
        return Err(Error::Failed(format!(
            "{model} isn't a Grok model available to this account. Choose another model in Settings → Intelligence."
        )));
    };
    if current_model(created) == Some(chosen.as_str()) {
        return Ok(());
    }
    agent
        .request(
            "session/set_model",
            json!({"sessionId": session, "modelId": chosen}),
        )
        .await
        .map(drop)
        .map_err(into_error)
}

fn workspace() -> Result<tempfile::TempDir, Error> {
    tempfile::Builder::new()
        .prefix("anarlog-grok-")
        .tempdir()
        .map_err(|error| Error::Failed(format!("Couldn't prepare Grok Build: {error}")))
}

fn prepare_home(home: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(home)
        .map_err(|error| Error::Failed(format!("Couldn't prepare Grok Build: {error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| Error::Failed(format!("Couldn't prepare Grok Build: {error}")))?;
    }
    Ok(())
}

fn session_dirname(cwd: &str) -> String {
    cwd.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

async fn remove_session_files(home: &Path, cwd: &Path) -> Result<(), Error> {
    let mut cwds = vec![cwd.to_string_lossy().into_owned()];
    if let Ok(real) = std::fs::canonicalize(cwd) {
        cwds.push(real.to_string_lossy().into_owned());
    }
    let sessions = home.join("sessions");
    let mut removed = Ok(());
    if let Ok(entries) = std::fs::read_dir(&sessions) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let marker = std::fs::read_to_string(path.join(".cwd")).unwrap_or_default();
            let ours = cwds
                .iter()
                .any(|cwd| session_dirname(cwd) == name || marker.trim_end() == cwd);
            if ours {
                removed = removed.and(remove_dir(&path).await);
            }
        }
    }
    removed.map_err(|error| {
        Error::Failed(format!(
            "Couldn't delete Grok Build's copy of the conversation: {error}"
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
    fn session_folders_are_named_the_way_grok_build_names_them() {
        assert_eq!(
            session_dirname("/tmp/anarlog-grok-o37lyyj8"),
            "%2Ftmp%2Fanarlog-grok-o37lyyj8"
        );
    }

    #[test]
    fn only_first_party_grok_models_are_offered() {
        let created = json!({
            "sessionId": "s",
            "models": {"currentModelId": "claude-sonnet-5", "availableModels": [
                {"modelId": "grok-4.6", "name": "Grok 4.6"},
                {"modelId": "claude-sonnet-5", "name": "Claude Sonnet 5"},
                {"modelId": "gpt-6", "name": "GPT-6"},
                {"modelId": "grok-4.5"},
            ]},
        });
        let listed = account(&created);
        assert_eq!(
            listed.models,
            [
                Model {
                    id: "grok-4.6".into(),
                    name: "Grok 4.6".into()
                },
                Model {
                    id: "grok-4.5".into(),
                    name: "grok-4.5".into()
                },
            ]
        );
        assert_eq!(listed.default_model, None);
    }

    #[test]
    fn grok_is_found_on_path_or_where_xais_installer_puts_it() {
        let path_dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "grok.exe" } else { "grok" };
        let installed = home.path().join(".grok").join("bin");
        std::fs::create_dir_all(&installed).unwrap();
        let executable = |path: &Path| {
            std::fs::write(path, "").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        };
        let search = std::env::join_paths([path_dir.path()]).unwrap();

        assert_eq!(Runtime::locate(Some(&search), Some(home.path())), None);

        executable(&installed.join(name));
        let found = Runtime::locate(Some(&search), Some(home.path())).unwrap();
        assert_eq!(found.program, installed.join(name));
        assert_eq!(
            found.args,
            [
                "--no-auto-update",
                "--disable-web-search",
                "agent",
                "--no-leader",
                "stdio"
            ]
        );

        executable(&path_dir.path().join(name));
        assert_eq!(
            Runtime::locate(Some(&search), Some(home.path()))
                .unwrap()
                .program,
            path_dir.path().join(name)
        );
    }
}

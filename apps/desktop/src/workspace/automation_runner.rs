use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::Duration,
};

use anlg_agent_access::MeetingExport;
use anlg_db_execute::DbExecutor;
use desktop_runtime::{
    CancellationToken, Reply, Result, RuntimeHandle, ServiceError, Services, SessionId,
};
use futures::future::BoxFuture;
use reqwest::{Client, Method, StatusCode, Url};
use serde_json::{Value, json};

use super::{
    automations::{already_processed, workflow_configured},
    mutations::{NOW, decode_json_text, failure, statement, transaction},
    open_note::brief::{BriefOutcome, CrmSourceFilter},
};
use crate::product::local::export::sanitize_file_name;

fn active_runs() -> &'static Mutex<HashSet<String>> {
    static RUNS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    RUNS.get_or_init(Mutex::default)
}

pub(crate) struct RunGuard(String);

impl RunGuard {
    fn acquire(workflow: &str, session: &SessionId) -> Result<Self> {
        let key = format!("{workflow}:{}", session.0);
        if !active_runs()
            .lock()
            .map_err(|_| failure("Automation execution state is unavailable"))?
            .insert(key.clone())
        {
            return Err(failure("This automation is already running for the note"));
        }
        Ok(Self(key))
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Ok(mut runs) = active_runs().lock() {
            runs.remove(&self.0);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    BeforeMeeting,
    NoteEnhanced,
    MeetingCompleted,
}

pub fn matching_workflows(
    runtime: &RuntimeHandle,
    trigger: Trigger,
    session: SessionId,
) -> Result<Reply<Vec<Arc<str>>>> {
    runtime.read(
        desktop_runtime::CancellationToken::new(),
        move |services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT value_json FROM app_settings WHERE id='automation_workflows'".into(),
                    vec![],
                )
                .await
                .map_err(failure)?;
            let Some(raw) = rows.first().and_then(|row| row["value_json"].as_str()) else {
                return Ok(Vec::new());
            };
            let workflows = decode_json_text(raw)?;
            let trigger = match trigger {
                Trigger::BeforeMeeting => "before_meeting",
                Trigger::NoteEnhanced => "note_enhanced",
                Trigger::MeetingCompleted => "meeting_completed",
            };
            let workflows = workflows
                .as_array()
                .ok_or_else(|| failure("Invalid automation workflow storage"))?;
            if workflows.len() > 100 {
                return Err(failure("Automation dispatch exceeds 100 workflows"));
            }
            Ok(workflows
                .iter()
                .filter(|workflow| {
                    workflow["enabled"] == true
                        && workflow["trigger"] == trigger
                        && workflow_configured(workflow)
                        && !already_processed(workflow, &session.0)
                })
                .filter_map(|workflow| workflow["id"].as_str().map(Arc::from))
                .collect())
        },
    )
}

type TokenProvider = Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<str>>> + Send + Sync>;

#[derive(Clone)]
pub struct AutomationClient {
    client: Client,
    base: Url,
    token_provider: TokenProvider,
    sender: Arc<str>,
}

impl AutomationClient {
    pub fn new(base: &str, access_token: Arc<str>, sender: Arc<str>) -> Result<Self> {
        let token_provider: TokenProvider = Arc::new(move || {
            let token = access_token.clone();
            Box::pin(async move { Ok(token) })
        });
        Self::with_token_provider(base, token_provider, sender)
    }

    pub fn with_token_provider(
        base: &str,
        token_provider: TokenProvider,
        sender: Arc<str>,
    ) -> Result<Self> {
        let base = Url::parse(base).map_err(failure)?;
        if (base.scheme() != "https"
            && !(base.scheme() == "http"
                && crate::product::providers::is_private_network_url(&base)))
            || !base.username().is_empty()
            || base.password().is_some()
        {
            return Err(failure("Automation API requires HTTPS"));
        }
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(failure)?;
        Ok(Self {
            client,
            base,
            token_provider,
            sender,
        })
    }

    async fn acquire_token(&self) -> Result<Arc<str>> {
        (self.token_provider)().await
    }

    pub(super) async fn lookup<T, Fut>(
        mut self,
        runtime: RuntimeHandle,
        turn: Arc<tokio::sync::Mutex<()>>,
        work: impl FnOnce(Self) -> Fut + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let turn = turn.lock_owned().await;
        let start = move |services: Services| async move {
            let token = self.acquire_token().await?;
            self.token_provider = Arc::new(move || {
                let token = token.clone();
                Box::pin(async move { Ok(token) })
            });
            let request = work(self);
            Ok(tokio::spawn(async move {
                let _turn = turn;
                let quitting = services.shutdown_requested;
                let result = quitting.run_until_cancelled(request).await;
                result.unwrap_or(Err(ServiceError::Cancelled))
            }))
        };
        let request = runtime.submit(start)?.receive().await?;
        request.await.map_err(failure)?
    }

    async fn send_status_with_token(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        token: &str,
    ) -> Result<(StatusCode, Value)> {
        let url = self.base.join(path).map_err(failure)?;
        let mut request = self.client.request(method, url).bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| failure("Automation API could not be reached"))?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| failure("Automation response was interrupted"))?
        {
            if bytes.len() + chunk.len() > 1024 * 1024 {
                return Err(failure("Automation response exceeds 1 MiB"));
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            let parsed = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap_or(Value::Null)
            };
            return Ok((status, parsed));
        }
        let parsed = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).map_err(failure)?
        };
        Ok((status, parsed))
    }

    async fn request_with_token(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        token: &str,
    ) -> Result<Value> {
        let (status, parsed) = self
            .send_status_with_token(method, path, body, token)
            .await?;
        if !status.is_success() {
            return Err(failure(format!(
                "Automation API returned HTTP {}",
                status.as_u16()
            )));
        }
        Ok(parsed)
    }

    async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let token = self.acquire_token().await?;
        self.request_with_token(method, path, body, token.as_ref())
            .await
    }

    async fn request_crm_with_token(
        &self,
        path: &str,
        body: Value,
        token: &str,
    ) -> Result<CrmCallOutcome> {
        let (status, parsed) = self
            .send_status_with_token(Method::POST, path, Some(body), token)
            .await?;
        match status {
            StatusCode::NOT_FOUND
                if parsed["error"]["code"].as_str() == Some("contact_not_found") =>
            {
                Ok(CrmCallOutcome::NotFound)
            }
            StatusCode::CONFLICT
                if parsed["error"]["code"].as_str() == Some("ambiguous_contact") =>
            {
                Ok(CrmCallOutcome::Ambiguous)
            }
            StatusCode::FAILED_DEPENDENCY => Ok(CrmCallOutcome::ReconnectRequired),
            status if status.is_success() => Ok(CrmCallOutcome::Ok(parsed)),
            status => Err(failure(format!(
                "Automation API returned HTTP {}",
                status.as_u16()
            ))),
        }
    }

    async fn request_crm(&self, path: &str, body: Value) -> Result<CrmCallOutcome> {
        let token = self.acquire_token().await?;
        self.request_crm_with_token(path, body, token.as_ref())
            .await
    }

    pub async fn crm_contact_context(&self, body: Value) -> Result<CrmCallOutcome> {
        self.request_crm("/crm/contact-context", body).await
    }

    async fn crm_log_note_with_token(&self, body: Value, token: &str) -> Result<CrmCallOutcome> {
        self.request_crm_with_token("/crm/log-note", body, token)
            .await
    }

    pub async fn connections(&self) -> Result<Vec<Connection>> {
        let response = self
            .request(Method::GET, "/nango/connections", None)
            .await?;
        Ok(response["connections"]
            .as_array()
            .ok_or_else(|| failure("Failed to load integrations"))?
            .iter()
            .filter_map(|row| {
                Some(Connection {
                    integration: row["integration_id"].as_str()?.into(),
                    id: row["connection_id"].as_str()?.into(),
                    reconnect: row["status"] == "reconnect_required",
                })
            })
            .collect())
    }

    pub async fn targets(&self, kind: TargetList) -> Result<Vec<Choice>> {
        let choice = |row: &Value, name: &str| {
            Some(Choice {
                id: row["id"].as_str()?.into(),
                name: row[name].as_str()?.into(),
                private: row["is_private"] == true,
            })
        };
        let (response, list, name) = match kind {
            TargetList::Slack => (
                self.request(Method::GET, "/messenger/slack/channels", None)
                    .await?,
                "channels",
                "name",
            ),
            TargetList::Linear(connection) => (
                self.request(
                    Method::POST,
                    "/ticket/linear/list-teams",
                    Some(json!({"connection_id": connection})),
                )
                .await?,
                "items",
                "name",
            ),
            TargetList::Notion(connection, query) => (
                self.request(
                    Method::POST,
                    "/notion/search-pages",
                    Some(json!({"connection_id": connection, "query": query})),
                )
                .await?,
                "pages",
                "title",
            ),
        };
        Ok(response[list]
            .as_array()
            .ok_or_else(|| failure("The integration returned no list"))?
            .iter()
            .filter_map(|row| choice(row, name))
            .collect())
    }

    async fn connection(&self, provider: &str) -> Result<String> {
        let connections = self
            .request(Method::GET, "/nango/connections", None)
            .await?;
        let connection = connections["connections"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["integration_id"] == provider))
            .ok_or_else(|| failure(format!("Connect {provider} before running this automation")))?;
        if connection["status"] == "reconnect_required" {
            return Err(failure(format!(
                "Reconnect {provider} before running this automation"
            )));
        }
        connection["connection_id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| failure("Connection response has no ID"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrmCallOutcome {
    Ok(Value),
    NotFound,
    Ambiguous,
    ReconnectRequired,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub integration: Arc<str>,
    pub id: Arc<str>,
    pub reconnect: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub id: Arc<str>,
    pub name: Arc<str>,
    pub private: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TargetList {
    Slack,
    Linear(Arc<str>),
    Notion(Arc<str>, Option<Arc<str>>),
}

pub fn run(
    runtime: &RuntimeHandle,
    workflow_id: Arc<str>,
    session: SessionId,
    client: Option<AutomationClient>,
) -> Result<Reply<String>> {
    runtime.service(move |database| async move {
        let _guard = RunGuard::acquire(&workflow_id, &session)?;
        let (workflow, export) = {
            let (workflow_id, session) = (workflow_id.clone(), session.clone());
            database
                .submit(move |services| async move {
                    let rows = services
                        .executor
                        .execute(
                            "SELECT value_json FROM app_settings WHERE id='automation_workflows'"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)?;
                    let raw = rows
                        .first()
                        .and_then(|row| row["value_json"].as_str())
                        .ok_or_else(|| failure("Automation was removed"))?;
                    let workflows = decode_json_text(raw)?;
                    let workflow = workflows
                        .as_array()
                        .and_then(|rows| rows.iter().find(|row| row["id"] == workflow_id.as_ref()))
                        .ok_or_else(|| failure("Automation was removed"))?
                        .clone();
                    if workflow["enabled"] != true {
                        return Err(failure("Enable this automation before running it"));
                    }
                    if !workflow_configured(&workflow) {
                        return Err(failure("Configure each automation step first"));
                    }
                    if already_processed(&workflow, &session.0) {
                        return Err(failure(
                            "This automation already processed the note; automatic replay is blocked",
                        ));
                    }
                    let export = anlg_agent_access::get_meeting_export(
                        services.db.pool(),
                        session.0.to_string(),
                    )
                    .await
                    .map_err(failure)?;
                    Ok((workflow, export))
                })?
                .receive()
                .await?
        };
        let steps = workflow["steps"]
            .as_array()
            .ok_or_else(|| failure("Invalid steps"))?;
        if steps.len() > 32 {
            return Err(failure("Automation exceeds 32 steps"));
        }
        let record = |event: RunEvent| {
            Ledger::Workflow(workflow_id.clone()).submit(&database, session.clone(), event)
        };
        let mut results = Vec::new();
        if client.is_none() && steps.iter().any(|step| step["type"] != "markdown_export") {
            record(RunEvent::Record("error", "Sign in to run this automation".into())).await?;
            return Err(failure("Sign in to run this automation"));
        }
        let quitting = || database.shutdown_requested.is_cancelled();
        if quitting() {
            return Err(failure("Anarlog is quitting; run the automation again later"));
        }
        record(RunEvent::Reserve(Some((
            "running",
            "Dispatch started; verify destinations before retrying an interrupted run".into(),
        ))))
        .await?;
        for (index, step) in steps.iter().enumerate() {
            let result = if quitting() {
                Err(StepFailure::non_retryable(failure(
                    "Anarlog quit before this step",
                )))
            } else {
                execute_step(
                    step,
                    &export,
                    client.as_ref(),
                    None,
                    &database.shutdown_requested,
                    &database.shutdown_cutoff,
                )
                .await
            };
            match result {
                Ok(detail) => results.push(detail),
                Err(step_failure) => {
                    if index == 0 && step_failure.retryable_before_write {
                        let _ = record(RunEvent::Release).await;
                    }
                    let detail = format!(
                        "Step {}: {}. Completed: {}. Verify destinations before allowing a retry.",
                        index + 1,
                        step_failure.error,
                        results.join(" · ")
                    );
                    record(RunEvent::Record("error", detail.clone())).await?;
                    return Err(failure(detail));
                }
            }
        }
        record(RunEvent::Record("success", results.join(" · "))).await?;
        Ok(results.join(" · "))
    })
}

enum Delivery {
    Open,
    Reserved,
}

enum RunEvent {
    Reserve(Option<(&'static str, String)>),
    Record(&'static str, String),
    Release,
}

fn transition(ids: &mut Vec<Value>, session: &SessionId, event: &RunEvent) -> Option<bool> {
    let delivery = if ids.iter().any(|id| id.as_str() == Some(&session.0)) {
        Delivery::Reserved
    } else {
        Delivery::Open
    };
    match (delivery, event) {
        (Delivery::Reserved, RunEvent::Reserve(_)) => return None,
        (Delivery::Open, RunEvent::Reserve(_)) => {
            ids.push(json!(session.0));
            ids.drain(..ids.len().saturating_sub(50));
        }
        (Delivery::Reserved, RunEvent::Release) => ids.retain(|id| id.as_str() != Some(&session.0)),
        (Delivery::Open, RunEvent::Release) | (_, RunEvent::Record(..)) => return Some(false),
    }
    Some(true)
}

enum Ledger {
    Workflow(Arc<str>),
    Starter(&'static str),
}

impl Ledger {
    fn submit(
        self,
        runtime: &Services,
        session: SessionId,
        event: RunEvent,
    ) -> impl Future<Output = Result<()>> + 'static {
        let reply = runtime.submit(move |services| async move {
            self.apply(&services.executor, session, event).await
        });
        async move { reply?.receive().await }
    }

    async fn apply(self, executor: &DbExecutor, session: SessionId, event: RunEvent) -> Result<()> {
        let key = match &self {
            Self::Workflow(_) => "automation_workflows",
            Self::Starter(key) => key,
        };
        let rows = executor
            .execute(
                "SELECT value_json FROM app_settings WHERE id=?".into(),
                vec![json!(key)],
            )
            .await
            .map_err(failure)?;
        let raw = rows.first().and_then(|row| row["value_json"].as_str());
        let id = match self {
            Self::Workflow(id) => id,
            Self::Starter(key) => {
                let stored = raw.and_then(|raw| serde_json::from_str(raw).ok());
                let mut ids = nested(stored.unwrap_or_default())
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                return match transition(&mut ids, &session, &event) {
                    None => Err(failure("This automation already ran for the note")),
                    Some(false) => Ok(()),
                    Some(true) => {
                        super::automations::set_settings(
                            executor,
                            vec![(key, json!(Value::Array(ids).to_string()))],
                        )
                        .await
                    }
                };
            }
        };
        let raw = raw.ok_or(ServiceError::Conflict)?;
        let mut workflows = decode_json_text(raw)?;
        let workflow = workflows
            .as_array_mut()
            .and_then(|rows| rows.iter_mut().find(|row| row["id"] == id.as_ref()))
            .ok_or(ServiceError::Conflict)?;
        let mut ids = workflow["processedSessionIds"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let changed = transition(&mut ids, &session, &event).ok_or(ServiceError::Conflict)?;
        match event {
            RunEvent::Reserve(Some((status, detail))) | RunEvent::Record(status, detail) => {
                let date = executor
                    .execute(format!("SELECT {NOW} AS value"), vec![])
                    .await
                    .map_err(failure)?;
                workflow["lastRun"] = json!({"at":date[0]["value"],"status":status,"detail":detail,"sessionId":session.0});
            }
            RunEvent::Reserve(None) | RunEvent::Release if !changed => return Ok(()),
            RunEvent::Reserve(None) | RunEvent::Release => {}
        }
        if changed {
            workflow["processedSessionIds"] = json!(ids);
        }
        let encoded = serde_json::to_string(&workflows).map_err(failure)?;
        let encoded = if serde_json::from_str::<Value>(raw).is_ok_and(|value| value.is_string()) {
            json!(encoded).to_string()
        } else {
            encoded
        };
        transaction(executor,vec![statement(format!("UPDATE app_settings SET value_json=?,updated_at={NOW} WHERE id='automation_workflows' AND value_json=?"),vec![json!(encoded),json!(raw)],Some(1))]).await
    }
}

pub fn allow_retry(
    runtime: &RuntimeHandle,
    workflow_id: Arc<str>,
    session: SessionId,
) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let _guard = RunGuard::acquire(&workflow_id, &session)?;
        Ledger::Workflow(workflow_id)
            .apply(&services.executor, session, RunEvent::Release)
            .await
    })
}

struct StepFailure {
    error: ServiceError,
    retryable_before_write: bool,
}

impl StepFailure {
    fn non_retryable(error: ServiceError) -> Self {
        Self {
            error,
            retryable_before_write: false,
        }
    }

    fn retryable(error: ServiceError) -> Self {
        Self {
            error,
            retryable_before_write: true,
        }
    }
}

impl From<ServiceError> for StepFailure {
    fn from(error: ServiceError) -> Self {
        Self::non_retryable(error)
    }
}

async fn cancellable_request<T>(
    cancel: &CancellationToken,
    message: &'static str,
    request: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(failure(message)),
        result = request => result,
    }
}

struct StarterReservation {
    runtime: Services,
    key: &'static str,
    session: SessionId,
}

impl StarterReservation {
    async fn reserve(&self) -> Result<()> {
        Ledger::Starter(self.key)
            .submit(&self.runtime, self.session.clone(), RunEvent::Reserve(None))
            .await
    }

    async fn release(&self) -> Result<()> {
        Ledger::Starter(self.key)
            .submit(&self.runtime, self.session.clone(), RunEvent::Release)
            .await
    }
}

#[cfg(test)]
type AfterReserveHook = (
    std::sync::mpsc::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[cfg(test)]
fn after_reserve_hooks() -> &'static Mutex<std::collections::HashMap<SessionId, AfterReserveHook>> {
    static HOOKS: OnceLock<Mutex<std::collections::HashMap<SessionId, AfterReserveHook>>> =
        OnceLock::new();
    HOOKS.get_or_init(Mutex::default)
}

#[cfg(test)]
pub(super) struct AfterReserveGuard(SessionId);

#[cfg(test)]
impl Drop for AfterReserveGuard {
    fn drop(&mut self) {
        if let Ok(mut hooks) = after_reserve_hooks().lock() {
            hooks.remove(&self.0);
        }
    }
}

#[cfg(test)]
pub(super) fn pause_after_reserve_for_test(
    session: SessionId,
) -> (
    std::sync::mpsc::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    AfterReserveGuard,
) {
    let (reserved_tx, reserved_rx) = std::sync::mpsc::channel();
    let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
    after_reserve_hooks()
        .lock()
        .unwrap()
        .insert(session.clone(), (reserved_tx, continue_rx));
    (reserved_rx, continue_tx, AfterReserveGuard(session))
}

async fn reserve_or_abort(
    reservation: Option<&StarterReservation>,
    shutdown_requested: &CancellationToken,
) -> Result<()> {
    if shutdown_requested.is_cancelled() {
        return Err(failure("Anarlog quit before this step"));
    }
    let Some(reservation) = reservation else {
        return Ok(());
    };
    reservation.reserve().await?;
    #[cfg(test)]
    if let Some((reserved_tx, continue_rx)) = after_reserve_hooks()
        .lock()
        .ok()
        .and_then(|mut hooks| hooks.remove(&reservation.session))
    {
        let _ = reserved_tx.send(());
        let _ = continue_rx.await;
    }
    if shutdown_requested.is_cancelled() {
        if let Err(error) = reservation.release().await {
            tracing::warn!(
                %error,
                key = reservation.key,
                "failed to release cancelled starter reservation"
            );
        }
        return Err(failure("Anarlog quit before this step"));
    }
    Ok(())
}

async fn acquire_token_for_write(
    client: &AutomationClient,
    reservation: Option<&StarterReservation>,
    shutdown_requested: &CancellationToken,
    shutdown_cutoff: &CancellationToken,
    writes_started: bool,
) -> std::result::Result<Arc<str>, StepFailure> {
    let (cancel, cancel_msg) = if writes_started {
        (shutdown_cutoff, "Anarlog quit before this step finished")
    } else {
        (shutdown_requested, "Anarlog quit before this step")
    };
    match cancellable_request(cancel, cancel_msg, client.acquire_token()).await {
        Ok(token) => Ok(token),
        Err(error) => {
            if !writes_started {
                if let Some(reservation) = reservation
                    && let Err(release_error) = reservation.release().await
                {
                    tracing::warn!(
                        error = %release_error,
                        key = reservation.key,
                        "failed to release starter reservation after pre-dispatch token failure"
                    );
                }
                return Err(StepFailure::retryable(error));
            }
            Err(StepFailure::non_retryable(error))
        }
    }
}

async fn execute_step(
    step: &Value,
    export: &MeetingExport,
    client: Option<&AutomationClient>,
    reservation: Option<StarterReservation>,
    shutdown_requested: &CancellationToken,
    shutdown_cutoff: &CancellationToken,
) -> std::result::Result<String, StepFailure> {
    let kind = step["type"].as_str().unwrap_or("");
    if kind == "markdown_export" {
        return write_export(step, export).map_err(StepFailure::non_retryable);
    }
    let client = client.ok_or_else(|| failure("Sign in to run this automation"))?;
    let target = step["target"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| failure("Choose an automation target"))?;
    let summary = export
        .meeting
        .summaries
        .first()
        .filter(|summary| !summary.markdown.trim().is_empty());
    let date = export
        .meeting
        .started_at
        .get(..10)
        .filter(|date| !date.is_empty())
        .unwrap_or_else(|| export.meeting.created_at.get(..10).unwrap_or(""));
    match kind {
        "slack_recap" => {
            let summary = summary.ok_or_else(|| failure("No meeting summary is available yet"))?;
            let prefix = format!("*{}*\n\n", export.meeting.title);
            let suffix = format!("\n\n_Sent by {} via Anarlog_", client.sender);
            let budget = 40000usize.saturating_sub(prefix.chars().count() + suffix.chars().count());
            let body = summary.markdown.chars().take(budget).collect::<String>();
            reserve_or_abort(reservation.as_ref(), shutdown_requested)
                .await
                .map_err(StepFailure::retryable)?;
            let token = acquire_token_for_write(
                client,
                reservation.as_ref(),
                shutdown_requested,
                shutdown_cutoff,
                false,
            )
            .await?;
            cancellable_request(
                shutdown_cutoff,
                "Anarlog quit before this step finished",
                client.request_with_token(
                    Method::POST,
                    "/messenger/slack/messages",
                    Some(json!({"channel":target,"text":format!("{prefix}{body}{suffix}")})),
                    token.as_ref(),
                ),
            )
            .await?;
        }
        "notion_update" => {
            let summary = summary.ok_or_else(|| failure("No meeting summary is available yet"))?;
            let connection = cancellable_request(
                shutdown_requested,
                "Anarlog quit before this step",
                client.connection("notion"),
            )
            .await
            .map_err(StepFailure::retryable)?;
            reserve_or_abort(reservation.as_ref(), shutdown_requested)
                .await
                .map_err(StepFailure::retryable)?;
            let token = acquire_token_for_write(
                client,
                reservation.as_ref(),
                shutdown_requested,
                shutdown_cutoff,
                false,
            )
            .await?;
            cancellable_request(
                shutdown_cutoff,
                "Anarlog quit before this step finished",
                client.request_with_token(
                    Method::POST,
                    "/notion/append-update",
                    Some(json!({"connection_id":connection,"page_id":target,"heading":format!("{date} — {}",export.meeting.title),"markdown":summary.markdown})),
                    token.as_ref(),
                ),
            )
            .await?;
        }
        "linear_issues" => {
            let items = export
                .meeting
                .action_items
                .iter()
                .filter(|item| {
                    item.completed_at.is_none()
                        && !matches!(item.status.as_str(), "done" | "completed")
                        && !item.text.trim().is_empty()
                })
                .take(10)
                .collect::<Vec<_>>();
            if items.is_empty() {
                return Ok("no action items found for this meeting".into());
            }
            let connection = cancellable_request(
                shutdown_requested,
                "Anarlog quit before this step",
                client.connection("linear"),
            )
            .await
            .map_err(StepFailure::retryable)?;
            reserve_or_abort(reservation.as_ref(), shutdown_requested)
                .await
                .map_err(StepFailure::retryable)?;
            for (created, item) in items.iter().enumerate() {
                if shutdown_requested.is_cancelled() {
                    if created == 0
                        && let Some(reservation) = &reservation
                        && let Err(error) = reservation.release().await
                    {
                        tracing::warn!(
                            %error,
                            key = reservation.key,
                            "failed to release cancelled starter reservation"
                        );
                    }
                    let err = failure(if created == 0 {
                        "Anarlog quit before this step".to_owned()
                    } else {
                        format!(
                            "Anarlog quit after creating {created} of {} Linear issues",
                            items.len()
                        )
                    });
                    return Err(if created == 0 {
                        StepFailure::retryable(err)
                    } else {
                        StepFailure::non_retryable(err)
                    });
                }
                let token = acquire_token_for_write(
                    client,
                    reservation.as_ref(),
                    shutdown_requested,
                    shutdown_cutoff,
                    created > 0,
                )
                .await
                .map_err(|mut step_failure| {
                    if created > 0 {
                        step_failure.error = failure(format!(
                            "{} after creating {created} of {} Linear issues",
                            step_failure.error,
                            items.len()
                        ));
                    }
                    step_failure
                })?;
                cancellable_request(
                    shutdown_cutoff,
                    "Anarlog quit before this step finished",
                    client.request_with_token(
                        Method::POST,
                        "/ticket/linear/create-issue",
                        Some(json!({"connection_id":connection,"team_id":target,"title":item.text,"description":format!("Action item from the Anarlog meeting \"{}\" ({date}).",export.meeting.title)})),
                        token.as_ref(),
                    ),
                )
                .await
                .map_err(|error| {
                    if created == 0 {
                        error
                    } else {
                        failure(format!(
                            "{error} after creating {created} of {} Linear issues",
                            items.len()
                        ))
                    }
                })?;
            }
            let team = step["target"]["name"].as_str().unwrap_or(target);
            return Ok(match items.len() {
                1 => format!("1 issue in {team}"),
                count => format!("{count} issues in {team}"),
            });
        }
        "crm_update" => {
            let summary = summary.ok_or_else(|| failure("No meeting summary is available yet"))?;
            let provider_name = step["target"]["name"].as_str().unwrap_or(target);
            let participants = collect_crm_participants(export, client.sender.as_ref());
            if participants.is_empty() {
                return Ok(format!("No attendees found for {provider_name}"));
            }
            let connection = cancellable_request(
                shutdown_requested,
                "Anarlog quit before this step",
                client.connection(target),
            )
            .await
            .map_err(StepFailure::retryable)?;
            reserve_or_abort(reservation.as_ref(), shutdown_requested)
                .await
                .map_err(StepFailure::retryable)?;
            let note_title = if export.meeting.title.trim().is_empty() {
                "Meeting note"
            } else {
                export.meeting.title.trim()
            };
            let occurred_at = if !export.meeting.started_at.is_empty() {
                Some(export.meeting.started_at.as_str())
            } else if !export.meeting.created_at.is_empty() {
                Some(export.meeting.created_at.as_str())
            } else {
                None
            };
            let body = format_crm_note_body(export, &summary.markdown);
            let mut logged_contacts = HashSet::new();
            let mut logged_count = 0usize;
            let mut ambiguous_attendees = Vec::new();
            for (email, name) in participants {
                if shutdown_requested.is_cancelled() {
                    if logged_count == 0
                        && let Some(reservation) = &reservation
                        && let Err(error) = reservation.release().await
                    {
                        tracing::warn!(
                            %error,
                            key = reservation.key,
                            "failed to release cancelled starter reservation"
                        );
                    }
                    let err = failure(if logged_count == 0 {
                        "Anarlog quit before this step".to_owned()
                    } else {
                        format!(
                            "Anarlog quit after logging notes on {logged_count} contacts in {provider_name}"
                        )
                    });
                    return Err(if logged_count == 0 {
                        StepFailure::retryable(err)
                    } else {
                        StepFailure::non_retryable(err)
                    });
                }
                let token = acquire_token_for_write(
                    client,
                    reservation.as_ref(),
                    shutdown_requested,
                    shutdown_cutoff,
                    logged_count > 0,
                )
                .await
                .map_err(|mut step_failure| {
                    if logged_count > 0 {
                        step_failure.error = failure(format!(
                            "{} after logging notes on {logged_count} contacts in {provider_name}",
                            step_failure.error
                        ));
                    }
                    step_failure
                })?;
                let attendee_label = name
                    .as_deref()
                    .or(email.as_deref())
                    .unwrap_or("attendee")
                    .to_owned();
                let mut payload = json!({
                    "provider": target,
                    "connection_id": connection,
                    "title": note_title,
                    "body": body,
                });
                if let Some(email) = email {
                    payload["email"] = json!(email);
                }
                if let Some(name) = name {
                    payload["name"] = json!(name);
                }
                if let Some(occurred_at) = occurred_at {
                    payload["occurred_at"] = json!(occurred_at);
                }
                let outcome = cancellable_request(
                    shutdown_cutoff,
                    "Anarlog quit before this step finished",
                    client.crm_log_note_with_token(payload, token.as_ref()),
                )
                .await
                .map_err(|error| {
                    if logged_count == 0 {
                        error
                    } else {
                        failure(format!(
                            "{error} after logging notes on {logged_count} contacts in {provider_name}"
                        ))
                    }
                })?;
                match outcome {
                    CrmCallOutcome::Ok(logged) => {
                        let contact_id =
                            logged["contactId"].as_str().unwrap_or_default().to_owned();
                        if contact_id.is_empty() || logged_contacts.insert(contact_id) {
                            logged_count += 1;
                        }
                    }
                    CrmCallOutcome::NotFound => continue,
                    CrmCallOutcome::Ambiguous => {
                        ambiguous_attendees.push(attendee_label);
                        continue;
                    }
                    CrmCallOutcome::ReconnectRequired => {
                        if logged_count == 0 {
                            if let Some(reservation) = &reservation
                                && let Err(error) = reservation.release().await
                            {
                                tracing::warn!(
                                    %error,
                                    key = reservation.key,
                                    "failed to release reconnect-rejected starter reservation"
                                );
                            }
                            return Err(StepFailure::retryable(failure(format!(
                                "Reconnect {provider_name} to continue logging notes"
                            ))));
                        }
                        return Err(StepFailure::non_retryable(failure(format!(
                            "Reconnect {provider_name} to continue logging notes (already logged on {logged_count} contacts)"
                        ))));
                    }
                }
            }
            let ambiguous_list = ambiguous_attendees.join(", ");
            return Ok(match (logged_count, ambiguous_attendees.is_empty()) {
                (0, true) => format!("No matching contacts found in {provider_name}"),
                (0, false) => format!(
                    "Skipped {ambiguous_list} in {provider_name} (multiple matching contacts)"
                ),
                (1, true) => format!("Logged note in {provider_name}"),
                (1, false) => format!(
                    "Logged note in {provider_name}; skipped {ambiguous_list} (multiple matching contacts)"
                ),
                (count, true) => format!("Logged note on {count} contacts in {provider_name}"),
                (count, false) => format!(
                    "Logged note on {count} contacts in {provider_name}; skipped {ambiguous_list} (multiple matching contacts)"
                ),
            });
        }
        "pre_meeting_brief" => {
            return Err(StepFailure::non_retryable(failure(
                "Pre-meeting brief steps run before a meeting starts",
            )));
        }
        "google_drive_export" => {
            return Err(StepFailure::non_retryable(failure(
                "Google Drive export is not available in this app yet",
            )));
        }
        _ => {
            return Err(StepFailure::non_retryable(failure(
                "Unknown automation step",
            )));
        }
    }
    let name = step["target"]["name"].as_str().unwrap_or(target);
    Ok(if kind == "slack_recap" {
        format!("#{name}")
    } else {
        name.to_owned()
    })
}

struct StarterRun {
    trigger: Trigger,
    kind: &'static str,
    enabled: &'static str,
    target: &'static str,
    last_run: &'static str,
    processed: Option<&'static str>,
}

const STARTERS: [StarterRun; 5] = [
    StarterRun {
        trigger: Trigger::MeetingCompleted,
        kind: "markdown_export",
        enabled: "automation_markdown_export_enabled",
        target: "automation_markdown_export_directory",
        last_run: "automation_markdown_export_last_run",
        processed: None,
    },
    StarterRun {
        trigger: Trigger::NoteEnhanced,
        kind: "crm_update",
        enabled: "automation_crm_update_enabled",
        target: "automation_crm_update_target",
        last_run: "automation_crm_update_last_run",
        processed: Some("automation_crm_update_processed"),
    },
    StarterRun {
        trigger: Trigger::NoteEnhanced,
        kind: "slack_recap",
        enabled: "automation_slack_recap_enabled",
        target: "automation_slack_recap_channel",
        last_run: "automation_slack_recap_last_run",
        processed: Some("automation_slack_recap_processed"),
    },
    StarterRun {
        trigger: Trigger::NoteEnhanced,
        kind: "linear_issues",
        enabled: "automation_linear_issues_enabled",
        target: "automation_linear_issues_team",
        last_run: "automation_linear_issues_last_run",
        processed: Some("automation_linear_issues_processed"),
    },
    StarterRun {
        trigger: Trigger::NoteEnhanced,
        kind: "notion_update",
        enabled: "automation_notion_update_enabled",
        target: "automation_notion_update_page",
        last_run: "automation_notion_update_last_run",
        processed: Some("automation_notion_update_processed"),
    },
];

pub fn run_starters(
    runtime: &RuntimeHandle,
    trigger: Trigger,
    session: SessionId,
    client: Option<AutomationClient>,
) -> Result<Reply<Vec<String>>> {
    runtime.service(move |database| async move {
        let rows = database
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "SELECT id, value_json FROM app_settings WHERE id LIKE 'automation\\_%' ESCAPE '\\'"
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)
            })?
            .receive()
            .await?;
        let setting = |key: &str| starter_setting(&rows, key);
        let mut export = None;
        let mut messages = Vec::new();
        for StarterRun {
            trigger: when,
            kind,
            enabled,
            target,
            last_run,
            processed,
        } in STARTERS
        {
            if database.shutdown_requested.is_cancelled() {
                break;
            }
            if when != trigger || setting(enabled) != true {
                continue;
            }
            let step = match (kind, setting(target)) {
                ("markdown_export", Value::String(directory)) if !directory.trim().is_empty() => {
                    json!({"type": kind, "directory": directory.trim()})
                }
                ("markdown_export", _) => continue,
                _ => match nested(setting(target)) {
                    target if target["id"].is_string() && target["name"].is_string() => {
                        json!({"type": kind, "target": target})
                    }
                    _ => continue,
                },
            };
            if processed.is_some_and(|key| delivered(&setting(key), &session)) {
                continue;
            }
            let _guard = RunGuard::acquire(kind, &session)?;
            if export.is_none() {
                let session = session.clone();
                export = Some(
                    database
                        .submit(move |services| async move {
                            anlg_agent_access::get_meeting_export(
                                services.db.pool(),
                                session.0.to_string(),
                            )
                            .await
                            .map_err(failure)
                        })?
                        .receive()
                        .await?,
                );
            }
            let reservation = processed.map(|key| StarterReservation {
                runtime: database.clone(),
                key,
                session: session.clone(),
            });
            let result = execute_step(
                &step,
                export.as_ref().unwrap(),
                client.as_ref(),
                reservation,
                &database.shutdown_requested,
                &database.shutdown_cutoff,
            )
            .await;
            let (status, detail) = match &result {
                Ok(detail) => ("success", detail.clone()),
                Err(failure) => ("error", failure.error.to_string()),
            };
            record_starter_last_run(&database, last_run, status, detail.clone()).await?;
            messages.push(detail);
        }
        Ok(messages)
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BriefAutomationSchedule {
    pub max_lead_minutes: Option<u32>,
    pub(crate) crm_filter: CrmSourceFilter,
}

pub const AUTO_BRIEF_LEAD_MINUTES: u32 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BriefAccess {
    pub auto: bool,
    pub automations: bool,
}

pub fn brief_access(setting: impl Fn(&str) -> Value, pro: bool) -> BriefAccess {
    let text = |key: &str| setting(key).as_str().unwrap_or_default().trim().to_owned();
    let provider = text("current_llm_provider");
    let ready = setting("intelligence_disabled") != Value::Bool(true)
        && !provider.is_empty()
        && !text("current_llm_model").is_empty()
        && (pro || !matches!(provider.as_str(), "anarlog" | "hyprnote"));
    BriefAccess {
        auto: ready && setting("auto_pre_meeting_brief") != Value::Bool(false),
        automations: ready && pro,
    }
}

#[derive(Default)]
pub struct PreparingBrief(Vec<Arc<str>>);

impl gpui::Global for PreparingBrief {}

impl PreparingBrief {
    pub fn set(events: impl IntoIterator<Item = Arc<str>>, cx: &mut gpui::App) {
        let events: Vec<Arc<str>> = events.into_iter().collect();
        if cx.try_global::<Self>().map(|preparing| &preparing.0) != Some(&events) {
            cx.set_global(Self(events));
        }
    }

    pub fn running(cx: &gpui::App) -> Option<&Arc<str>> {
        cx.try_global::<Self>()?.0.first()
    }

    pub fn contains(event_id: &str, cx: &gpui::App) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|preparing| preparing.0.iter().any(|id| id.as_ref() == event_id))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum OpenedMeeting {
    AwaitingBrief(Arc<str>),
    Edited(Arc<str>),
}

#[derive(Default)]
pub struct OpenedMeetings(HashMap<gpui::EntityId, OpenedMeeting>);

impl gpui::Global for OpenedMeetings {}

impl OpenedMeetings {
    pub fn set(view: gpui::EntityId, meeting: Option<OpenedMeeting>, cx: &mut gpui::App) {
        let current = cx
            .try_global::<Self>()
            .and_then(|opened| opened.0.get(&view));
        if current == meeting.as_ref() {
            return;
        }
        let opened = &mut cx.default_global::<Self>().0;
        match meeting {
            Some(meeting) => opened.insert(view, meeting),
            None => opened.remove(&view),
        };
    }

    pub fn edited(cx: &gpui::App) -> HashSet<Arc<str>> {
        let Some(opened) = cx.try_global::<Self>() else {
            return HashSet::new();
        };
        opened
            .0
            .values()
            .filter_map(|meeting| match meeting {
                OpenedMeeting::Edited(id) => Some(id.clone()),
                OpenedMeeting::AwaitingBrief(_) => None,
            })
            .collect()
    }

    pub fn awaiting_brief(cx: &gpui::App) -> HashSet<Arc<str>> {
        let Some(opened) = cx.try_global::<Self>() else {
            return HashSet::new();
        };
        let edited = Self::edited(cx);
        opened
            .0
            .values()
            .filter_map(|meeting| match meeting {
                OpenedMeeting::AwaitingBrief(id) if !edited.contains(id) => Some(id.clone()),
                _ => None,
            })
            .collect()
    }
}

pub(crate) fn hold_pre_meeting_brief(session: &SessionId) -> Option<RunGuard> {
    RunGuard::acquire("pre_meeting_brief", session).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreMeetingBriefRun {
    Written,
    DoneNoOp,
    RetryLater,
}

pub fn brief_automation_schedule(
    runtime: &RuntimeHandle,
) -> Result<Reply<BriefAutomationSchedule>> {
    runtime.read(
        desktop_runtime::CancellationToken::new(),
        move |services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT id, value_json FROM app_settings WHERE id IN (
                        'automation_pre_meeting_brief_enabled',
                        'automation_pre_meeting_brief_config',
                        'automation_workflows'
                    )"
                    .into(),
                    vec![],
                )
                .await
                .map_err(failure)?;
            let configs = collect_active_brief_configs(&rows, None);
            let max_lead_minutes = configs.iter().map(|config| config.lead_minutes).max();
            let crm_filter = CrmSourceFilter::merge(
                configs
                    .into_iter()
                    .flat_map(|config| config.crm_sources.into_iter()),
            );
            Ok(BriefAutomationSchedule {
                max_lead_minutes,
                crm_filter,
            })
        },
    )
}

enum BriefSource {
    Starter,
    Workflow(Arc<str>),
    Auto,
}

struct BriefConfigEntry {
    source: BriefSource,
    lead_minutes: u32,
    crm_sources: Vec<Option<String>>,
}

impl BriefConfigEntry {
    fn auto() -> Self {
        Self {
            source: BriefSource::Auto,
            lead_minutes: AUTO_BRIEF_LEAD_MINUTES,
            crm_sources: vec![Some("none".into())],
        }
    }
}

fn collect_active_brief_configs(
    rows: &[Value],
    existing_session: Option<&SessionId>,
) -> Vec<BriefConfigEntry> {
    let setting = |key: &str| starter_setting(rows, key);
    let mut configs = Vec::new();
    if setting("automation_pre_meeting_brief_enabled") == true
        && existing_session.is_none_or(|session| {
            !delivered(&setting("automation_pre_meeting_brief_processed"), session)
        })
    {
        let (lead_minutes, crm) = super::automations::parse_brief_config(
            setting("automation_pre_meeting_brief_config")
                .as_str()
                .unwrap_or_default(),
        );
        configs.push(BriefConfigEntry {
            source: BriefSource::Starter,
            lead_minutes,
            crm_sources: vec![crm],
        });
    }
    if let Some(raw) = setting("automation_workflows").as_str()
        && let Ok(workflows) = serde_json::from_str::<Value>(raw)
    {
        for workflow in workflows.as_array().into_iter().flatten() {
            if workflow["enabled"] != true
                || workflow["trigger"] != "before_meeting"
                || !workflow_configured(workflow)
                || existing_session.is_some_and(|session| already_processed(workflow, &session.0))
            {
                continue;
            }
            let Some(id) = workflow["id"].as_str().map(Arc::<str>::from) else {
                continue;
            };
            let mut max_lead: Option<u32> = None;
            let mut crm_sources = Vec::new();
            for step in workflow["steps"].as_array().into_iter().flatten() {
                if step["type"] == "pre_meeting_brief" {
                    let lead_minutes = step["leadMinutes"]
                        .as_u64()
                        .and_then(|m| u32::try_from(m).ok())
                        .filter(|m| (1..=120).contains(m))
                        .unwrap_or(super::automations::DEFAULT_BRIEF_LEAD_MINUTES);
                    max_lead = Some(max_lead.map_or(lead_minutes, |best| best.max(lead_minutes)));
                    let crm = step["crmProvider"]
                        .as_str()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_owned);
                    crm_sources.push(crm);
                }
            }
            if let Some(lead_minutes) = max_lead {
                configs.push(BriefConfigEntry {
                    source: BriefSource::Workflow(id),
                    lead_minutes,
                    crm_sources,
                });
            }
        }
    }
    configs
}

async fn record_brief_outcome(
    database: &Services,
    configs: &[BriefConfigEntry],
    session: Option<&SessionId>,
    status: &'static str,
    detail: &str,
    reserve: bool,
) {
    for config in configs {
        match &config.source {
            BriefSource::Auto => {}
            BriefSource::Starter => {
                if reserve
                    && let Some(session) = session
                    && let Err(error) = Ledger::Starter("automation_pre_meeting_brief_processed")
                        .submit(database, session.clone(), RunEvent::Reserve(None))
                        .await
                {
                    tracing::warn!(%error, "failed to reserve pre-meeting brief starter");
                }
                if let Err(error) = record_starter_last_run(
                    database,
                    "automation_pre_meeting_brief_last_run",
                    status,
                    detail.to_owned(),
                )
                .await
                {
                    tracing::warn!(%error, "failed to record pre-meeting brief starter status");
                }
            }
            BriefSource::Workflow(workflow_id) => {
                if let Some(session) = session
                    && let Err(error) = Ledger::Workflow(workflow_id.clone())
                        .submit(
                            database,
                            session.clone(),
                            if reserve {
                                RunEvent::Reserve(Some((status, detail.to_owned())))
                            } else {
                                RunEvent::Record(status, detail.to_owned())
                            },
                        )
                        .await
                {
                    tracing::warn!(
                        %error,
                        workflow_id = %workflow_id,
                        "failed to record pre-meeting brief workflow run"
                    );
                }
            }
        }
    }
}

fn combine_cancellation(
    caller: &CancellationToken,
    shutdown: &CancellationToken,
) -> (CancellationToken, Option<tokio::task::JoinHandle<()>>) {
    let combined = CancellationToken::new();
    if caller.is_cancelled() || shutdown.is_cancelled() {
        combined.cancel();
        return (combined, None);
    }
    let caller = caller.clone();
    let shutdown = shutdown.clone();
    let target = combined.clone();
    let forwarder = tokio::spawn(async move {
        tokio::select! {
            _ = caller.cancelled() => target.cancel(),
            _ = shutdown.cancelled() => target.cancel(),
            _ = target.cancelled() => {}
        }
    });
    (combined, Some(forwarder))
}

pub fn run_pre_meeting_briefs(
    runtime: &RuntimeHandle,
    ai: Arc<crate::meeting::ai::AiServices>,
    session: SessionId,
    client: Option<AutomationClient>,
    minutes_until_start: i64,
) -> Result<Reply<PreMeetingBriefRun>> {
    run_pre_meeting_briefs_with_options(
        runtime,
        ai,
        session,
        client,
        minutes_until_start,
        None,
        CancellationToken::new(),
    )
}

pub fn run_pre_meeting_briefs_with_options(
    runtime: &RuntimeHandle,
    ai: Arc<crate::meeting::ai::AiServices>,
    session: SessionId,
    client: Option<AutomationClient>,
    minutes_until_start: i64,
    start_ms: Option<i64>,
    cancel: CancellationToken,
) -> Result<Reply<PreMeetingBriefRun>> {
    let handle = runtime.clone();
    runtime.service(move |database| async move {
        let rows = database
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "SELECT id, value_json FROM app_settings WHERE id LIKE 'automation\\_%' ESCAPE '\\'"
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)
            })?
            .receive()
            .await?;
        let active = collect_active_brief_configs(&rows, Some(&session));
        if active.is_empty() {
            return Ok(PreMeetingBriefRun::DoneNoOp);
        }
        if !active
            .iter()
            .any(|config| minutes_until_start <= i64::from(config.lead_minutes))
        {
            return Ok(PreMeetingBriefRun::RetryLater);
        }

        let crm_filter = CrmSourceFilter::merge(
            active
                .iter()
                .flat_map(|config| config.crm_sources.iter().cloned()),
        );
        let _guard = RunGuard::acquire("pre_meeting_brief", &session)?;
        let (combined_cancel, forwarder) =
            combine_cancellation(&cancel, &database.shutdown_requested);
        let outcome = super::open_note::brief::prepare_brief_for_session(
            &handle,
            &ai,
            client.as_ref(),
            session.clone(),
            &crm_filter,
            start_ms,
            combined_cancel,
        )
        .await;
        if let Some(forwarder) = forwarder {
            forwarder.abort();
        }
        match outcome {
            Ok(BriefOutcome::Written) => {
                record_brief_outcome(
                    &database,
                    &active,
                    Some(&session),
                    "success",
                    "Prepared pre-meeting brief",
                    true,
                )
                .await;
                Ok(PreMeetingBriefRun::Written)
            }
            Ok(BriefOutcome::SkippedNonEmpty) => {
                record_brief_outcome(
                    &database,
                    &active,
                    Some(&session),
                    "success",
                    "Skipped: note already has content",
                    true,
                )
                .await;
                Ok(PreMeetingBriefRun::DoneNoOp)
            }
            Ok(
                BriefOutcome::SkippedNoContext
                | BriefOutcome::SkippedExpired
                | BriefOutcome::SkippedCleared,
            ) => Ok(PreMeetingBriefRun::DoneNoOp),
            Ok(BriefOutcome::SkippedRescheduled | BriefOutcome::DeferredMissingClient)
            | Err(ServiceError::Cancelled) => Ok(PreMeetingBriefRun::RetryLater),
            Err(error) => {
                record_brief_outcome(
                    &database,
                    &active,
                    Some(&session),
                    "error",
                    &error.to_string(),
                    false,
                )
                .await;
                Err(error)
            }
        }
    })
}

pub fn run_pre_meeting_briefs_for_event(
    runtime: &RuntimeHandle,
    ai: Arc<crate::meeting::ai::AiServices>,
    event_id: Arc<str>,
    viewer: Option<Arc<str>>,
    client: Option<AutomationClient>,
    minutes_until_start: i64,
    start_ms: Option<i64>,
    access: BriefAccess,
    cancel: CancellationToken,
) -> Result<Reply<PreMeetingBriefRun>> {
    let handle = runtime.clone();
    runtime.service(move |database| async move {
        let existing_session = {
            let event_id = event_id.clone();
            database
                .submit(move |services| async move {
                    super::calendar::find_event_session(&services.executor, &event_id).await
                })?
                .receive()
                .await?
        };
        let rows = database
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "SELECT id, value_json FROM app_settings
                         WHERE id LIKE 'automation\\_%' ESCAPE '\\'
                            OR id IN ('intelligence_disabled', 'auto_pre_meeting_brief')"
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)
            })?
            .receive()
            .await?;
        if starter_setting(&rows, "intelligence_disabled") == true {
            return Ok(PreMeetingBriefRun::DoneNoOp);
        }
        let mut active = if access.automations {
            collect_active_brief_configs(&rows, existing_session.as_ref())
        } else {
            Vec::new()
        };
        if access.auto && starter_setting(&rows, "auto_pre_meeting_brief") != false {
            active.push(BriefConfigEntry::auto());
        }
        if active.is_empty() {
            return Ok(PreMeetingBriefRun::DoneNoOp);
        }
        if !active
            .iter()
            .any(|config| minutes_until_start <= i64::from(config.lead_minutes))
        {
            return Ok(PreMeetingBriefRun::RetryLater);
        }

        let crm_filter = CrmSourceFilter::merge(
            active
                .iter()
                .flat_map(|config| config.crm_sources.iter().cloned()),
        );
        let guard_session = existing_session
            .clone()
            .unwrap_or_else(|| SessionId(format!("event:{event_id}").into()));
        let Some(_guard) = hold_pre_meeting_brief(&guard_session) else {
            return Ok(PreMeetingBriefRun::RetryLater);
        };
        let (combined_cancel, forwarder) =
            combine_cancellation(&cancel, &database.shutdown_requested);
        let auto_only = active
            .iter()
            .all(|config| matches!(config.source, BriefSource::Auto));
        let outcome = super::open_note::brief::prepare_brief_for_event(
            &handle,
            &ai,
            client.as_ref(),
            event_id,
            viewer,
            &crm_filter,
            start_ms,
            auto_only,
            combined_cancel,
        )
        .await;
        if let Some(forwarder) = forwarder {
            forwarder.abort();
        }
        match outcome {
            Ok((BriefOutcome::Written, session)) => {
                record_brief_outcome(
                    &database,
                    &active,
                    session.as_ref(),
                    "success",
                    "Prepared pre-meeting brief",
                    true,
                )
                .await;
                Ok(PreMeetingBriefRun::Written)
            }
            Ok((BriefOutcome::SkippedNonEmpty, session)) => {
                record_brief_outcome(
                    &database,
                    &active,
                    session.as_ref(),
                    "success",
                    "Skipped: note already has content",
                    true,
                )
                .await;
                Ok(PreMeetingBriefRun::DoneNoOp)
            }
            Ok((
                BriefOutcome::SkippedNoContext
                | BriefOutcome::SkippedExpired
                | BriefOutcome::SkippedCleared,
                _,
            )) => Ok(PreMeetingBriefRun::DoneNoOp),
            Ok((BriefOutcome::SkippedRescheduled | BriefOutcome::DeferredMissingClient, _))
            | Err(ServiceError::Cancelled) => Ok(PreMeetingBriefRun::RetryLater),
            Err(error) => {
                record_brief_outcome(
                    &database,
                    &active,
                    existing_session.as_ref(),
                    "error",
                    &error.to_string(),
                    false,
                )
                .await;
                Err(error)
            }
        }
    })
}

async fn record_starter_last_run(
    database: &Services,
    last_run_key: &'static str,
    status: &str,
    detail: String,
) -> Result<()> {
    let record = json!({
        "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "status": status,
        "detail": detail,
    });
    database
        .submit(move |services| async move {
            super::automations::set_settings(
                &services.executor,
                vec![(last_run_key, json!(record.to_string()))],
            )
            .await
        })?
        .receive()
        .await
}

fn collect_crm_participants(
    export: &MeetingExport,
    sender_email: &str,
) -> Vec<(Option<String>, Option<String>)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for participant in &export.meeting.participants {
        let email = participant.email.trim();
        let name = participant.display_name.trim();
        if !sender_email.is_empty() && email.eq_ignore_ascii_case(sender_email) {
            continue;
        }
        if email.is_empty() && name.is_empty() {
            continue;
        }
        let dedupe_key = if !email.is_empty() {
            email.to_ascii_lowercase()
        } else {
            format!("name:{}", name.to_ascii_lowercase())
        };
        if !seen.insert(dedupe_key) {
            continue;
        }
        out.push((
            (!email.is_empty()).then(|| email.to_owned()),
            (!name.is_empty()).then(|| name.to_owned()),
        ));
        if out.len() >= 5 {
            break;
        }
    }
    out
}

fn format_crm_note_body(export: &MeetingExport, summary_markdown: &str) -> String {
    let mut sections = vec![summary_markdown.trim().to_owned()];
    let items: Vec<&str> = export
        .meeting
        .action_items
        .iter()
        .filter(|item| {
            item.completed_at.is_none()
                && !matches!(item.status.as_str(), "done" | "completed")
                && !item.text.trim().is_empty()
        })
        .map(|item| item.text.trim())
        .take(10)
        .collect();
    if !items.is_empty() {
        let bullets = items
            .into_iter()
            .map(|item| format!("- {item}"))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("Action items:\n{bullets}"));
    }
    sections.join("\n\n")
}

fn starter_setting(rows: &[Value], key: &str) -> Value {
    rows.iter()
        .find(|row| row["id"] == key)
        .and_then(|row| serde_json::from_str(row["value_json"].as_str()?).ok())
        .unwrap_or(Value::Null)
}

fn nested(setting: Value) -> Value {
    setting
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .unwrap_or(Value::Null)
}

fn delivered(processed: &Value, session: &SessionId) -> bool {
    nested(processed.clone())
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(&session.0)))
}

fn write_export(step: &Value, export: &MeetingExport) -> Result<String> {
    let directory = step["directory"]
        .as_str()
        .filter(|directory| !directory.trim().is_empty())
        .ok_or_else(|| failure("Choose an export directory"))?;
    let options = &step["options"];
    let include = |key| options[key].as_bool().unwrap_or(true);
    let mut filtered = export.clone();
    if !include("include_memo") {
        filtered.meeting.note = None;
    }
    if !include("include_summary") {
        filtered.meeting.summaries.clear();
    }
    if !include("include_transcript") {
        filtered.transcripts.clear();
    }
    if !include("include_action_items") {
        filtered.meeting.action_items.clear();
    }
    if filtered.meeting.note.is_none()
        && filtered.meeting.summaries.is_empty()
        && filtered.transcripts.is_empty()
        && filtered.meeting.action_items.is_empty()
    {
        return Err(failure("No selected content to export"));
    }
    let date = export
        .meeting
        .started_at
        .get(..10)
        .filter(|date| !date.is_empty())
        .unwrap_or_else(|| export.meeting.created_at.get(..10).unwrap_or(""));
    let title = if export.meeting.title.trim().is_empty() {
        "Untitled meeting"
    } else {
        export.meeting.title.trim()
    };
    let custom = options["filename"].as_str().unwrap_or("").trim();
    let stem = if custom.is_empty() {
        format!("{date} {title}")
    } else {
        custom
            .split("{title}")
            .map(|part| part.replace("{date}", date))
            .collect::<Vec<_>>()
            .join(title)
    };
    let stem = if stem.to_lowercase().ends_with(".md") {
        &stem[..stem.len() - 3]
    } else {
        &stem
    };
    let id = &export.meeting.id;
    let short_id = id.chars().take(8).collect::<String>();
    let short_id = include("include_id_suffix").then_some(short_id.as_str());
    let header = format!("# {title}\n\n- ID: `{id}`\n- Date:");
    let directory = PathBuf::from(directory);
    static EXPORTING: Mutex<()> = Mutex::new(());
    let _exporting = EXPORTING.lock().unwrap_or_else(PoisonError::into_inner);
    std::fs::create_dir_all(&directory).map_err(failure)?;
    let path = directory.join(markdown_file_name(stem, short_id));
    let legacy = short_id
        .is_none_or(|short_id| !short_id.contains(['/', '\\', ':']))
        .then(|| directory.join(legacy_markdown_file_name(stem, short_id)))
        .filter(|legacy| *legacy != path)
        .and_then(|legacy| Some((export_permissions(&legacy, id, &header)?, legacy)));
    let exists = if legacy.is_some() {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                return Err(failure(
                    "Both the old and the new export filename exist; remove one",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(failure(error)),
        }
    } else {
        match std::fs::read_to_string(&path) {
            Ok(content) if is_export_of(&content, id) => true,
            Ok(_) => return Err(failure("Export filename belongs to another file")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(failure(error)),
        }
    };
    let mut temporary = tempfile::Builder::new()
        .prefix(".anlg-export-")
        .tempfile_in(&directory)
        .map_err(failure)?;
    temporary
        .write_all(format!("{}\n", filtered.to_markdown()).as_bytes())
        .map_err(failure)?;
    temporary.as_file().sync_all().map_err(failure)?;
    let permissions = if exists {
        Some(std::fs::metadata(&path).map_err(failure)?.permissions())
    } else {
        legacy.as_ref().map(|(permissions, _)| permissions.clone())
    };
    if let Some(permissions) = permissions {
        temporary
            .as_file()
            .set_permissions(permissions)
            .map_err(failure)?;
    }
    if exists {
        temporary.persist(&path).map_err(failure)?;
    } else {
        temporary.persist_noclobber(&path).map_err(failure)?;
    }
    if let Some((_, legacy)) = legacy {
        remove_legacy_export(&directory, &legacy, id, &header)?;
    }
    Ok(path.to_string_lossy().into_owned())
}

fn is_export_of(content: &str, id: &str) -> bool {
    let marker = format!("- ID: `{id}`");
    let mut lines = content.lines();
    lines.find(|line| line.starts_with("- ID: `")) == Some(marker.as_str())
        && lines
            .next()
            .is_some_and(|line| line.starts_with("- Date: "))
}

fn export_permissions(path: &Path, id: &str, header: &str) -> Option<std::fs::Permissions> {
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut content = String::new();
    file.read_to_string(&mut content).ok()?;
    let comment = format!("<!-- anarlog:legacy-markdown-export {id:?} -->\n\n");
    let date = content
        .strip_prefix(comment.as_str())
        .unwrap_or(&content)
        .strip_prefix(header)?;
    if !(date.is_empty() || date.starts_with([' ', '\n'])) {
        return None;
    }
    Some(file.metadata().ok()?.permissions())
}

fn remove_legacy_export(directory: &Path, legacy: &Path, id: &str, header: &str) -> Result<()> {
    let (_, claimed) = tempfile::Builder::new()
        .prefix(".anlg-export-")
        .tempfile_in(directory)
        .and_then(|file| file.keep().map_err(|error| error.error))
        .map_err(failure)?;
    if let Err(error) = std::fs::rename(legacy, &claimed) {
        let _ = std::fs::remove_file(&claimed);
        return match error.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(failure(error)),
        };
    }
    if export_permissions(&claimed, id, header).is_some() {
        return std::fs::remove_file(&claimed).map_err(failure);
    }
    std::fs::hard_link(&claimed, legacy)
        .and_then(|()| std::fs::remove_file(&claimed))
        .map_err(|error| failure(format!("Kept {} aside: {error}", claimed.display())))
}

fn markdown_file_name(stem: &str, short_id: Option<&str>) -> String {
    let mut safe = sanitize_file_name(stem, "Untitled meeting");
    while safe.len() > 180 {
        safe.pop();
    }
    let mut safe = sanitize_file_name(safe.trim_start_matches([' ', '.']), "Untitled meeting");
    if is_windows_device_name(&safe) {
        safe.insert(0, '_');
    }
    match short_id {
        Some(short_id) => format!("{safe} ({}).md", sanitize_file_name(short_id, "_")),
        None => format!("{safe}.md"),
    }
}

fn legacy_markdown_file_name(stem: &str, short_id: Option<&str>) -> String {
    let mut safe = stem
        .chars()
        .map(|ch| {
            if ch.is_control() || "<>:\"/\\|?*".contains(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect::<String>();
    while safe.len() > 180 {
        safe.pop();
    }
    safe = safe.trim_matches([' ', '.']).to_owned();
    if safe.is_empty() {
        safe = "Untitled meeting".into();
    }
    if is_windows_device_name(&safe) {
        safe.insert(0, '_');
    }
    match short_id {
        Some(short_id) => format!("{safe} [{short_id}].md"),
        None => format!("{safe}.md"),
    }
}

fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_briefs_follow_the_buttons_model_gate_and_their_own_switch() {
        let access = |settings: Value, pro: bool| brief_access(|key| settings[key].clone(), pro);
        let byok = json!({"current_llm_provider": "openai", "current_llm_model": "gpt-5"});
        let hosted = json!({"current_llm_provider": "anarlog", "current_llm_model": "auto"});

        assert_eq!(
            access(byok.clone(), false),
            BriefAccess {
                auto: true,
                automations: false
            }
        );
        assert_eq!(
            access(byok.clone(), true),
            BriefAccess {
                auto: true,
                automations: true
            }
        );
        assert!(!access(hosted.clone(), false).auto);
        assert!(access(hosted, true).auto);

        let mut off = byok.clone();
        off["auto_pre_meeting_brief"] = json!(false);
        assert_eq!(
            access(off, true),
            BriefAccess {
                auto: false,
                automations: true
            }
        );
        for blocked in [
            json!({"current_llm_provider": "openai", "current_llm_model": "gpt-5", "intelligence_disabled": true}),
            json!({"current_llm_provider": "openai", "current_llm_model": ""}),
            json!({"current_llm_provider": "", "current_llm_model": "gpt-5"}),
        ] {
            assert_eq!(
                access(blocked.clone(), true),
                BriefAccess {
                    auto: false,
                    automations: false
                },
                "{blocked}"
            );
        }
    }

    #[test]
    fn automation_client_accepts_https_and_local_network_http_only() {
        for allowed in [
            "https://api.anarlog.so",
            "http://localhost:8787",
            "http://127.0.0.1:8787",
            "http://[::1]:8787",
            "http://192.168.1.2:8787",
            "http://10.0.0.5:8787",
            "http://172.16.4.2:8787",
            "http://169.254.10.20:8787",
            "http://100.100.1.1:8787",
            "http://studio.local:8787",
            "http://[fd00::2]:8787",
            "http://[fe80::1]:8787",
            "http://[::ffff:192.168.1.2]:8787",
        ] {
            assert!(
                AutomationClient::new(allowed, "tok".into(), "Sender".into()).is_ok(),
                "expected allowed automation base URL: {allowed}"
            );
        }
        for rejected in [
            "http://api.anarlog.so",
            "http://8.8.8.8:8787",
            "http://172.32.0.1:8787",
            "http://[2606:4700::1111]:8787",
            "ftp://localhost:8787",
            "https://user:pass@api.anarlog.so",
        ] {
            assert!(
                AutomationClient::new(rejected, "tok".into(), "Sender".into()).is_err(),
                "expected rejected automation base URL: {rejected}"
            );
        }
    }

    #[test]
    fn ledger_transitions_reserve_once_release_on_request_and_keep_order_on_record() {
        let note = SessionId("note".into());
        let ids = |ids: &[&str]| ids.iter().map(|id| json!(id)).collect::<Vec<_>>();
        let older: Vec<String> = (0..50).map(|n| format!("older-{n}")).collect();
        let older: Vec<&str> = older.iter().map(String::as_str).collect();
        let capped: Vec<&str> = older[1..].iter().copied().chain(["note"]).collect();
        let record = || RunEvent::Record("success", "done".into());
        for (row, (from, event, outcome, to)) in [
            (
                ids(&[]),
                RunEvent::Reserve(None),
                Some(true),
                ids(&["note"]),
            ),
            (
                ids(&["other"]),
                RunEvent::Reserve(Some(("running", "started".into()))),
                Some(true),
                ids(&["other", "note"]),
            ),
            (
                ids(&["note"]),
                RunEvent::Reserve(None),
                None,
                ids(&["note"]),
            ),
            (
                ids(&["note"]),
                RunEvent::Reserve(Some(("running", "started".into()))),
                None,
                ids(&["note"]),
            ),
            (
                ids(&older),
                RunEvent::Reserve(None),
                Some(true),
                ids(&capped),
            ),
            (
                ids(&["note", "other"]),
                record(),
                Some(false),
                ids(&["note", "other"]),
            ),
            (ids(&["other"]), record(), Some(false), ids(&["other"])),
            (
                ids(&["other", "note"]),
                RunEvent::Release,
                Some(true),
                ids(&["other"]),
            ),
            (
                ids(&["note", "other", "note"]),
                RunEvent::Release,
                Some(true),
                ids(&["other"]),
            ),
            (
                ids(&["other"]),
                RunEvent::Release,
                Some(false),
                ids(&["other"]),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let mut ids = from;
            assert_eq!(transition(&mut ids, &note, &event), outcome, "row {row}");
            assert_eq!(ids, to, "row {row}");
        }
    }

    const NOTE_ID: &str = "0193a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";

    fn note(id: &str, title: &str) -> MeetingExport {
        serde_json::from_value(json!({
            "id": id,
            "title": title,
            "kind": "meeting",
            "status": "completed",
            "created_at": "2026-12-08T09:00:00Z",
            "updated_at": "2026-12-08T09:30:00Z",
            "started_at": "2026-12-08T09:00:00Z",
            "ended_at": "2026-12-08T09:30:00Z",
            "timezone": "UTC",
            "language": "en",
            "series_id": "",
            "note": {
                "id": "memo",
                "kind": "memo",
                "template_id": "",
                "title": "",
                "markdown": "Agenda",
                "sort_order": 0,
                "created_at": "",
                "updated_at": "",
            },
            "summaries": [],
            "participants": [],
            "action_items": [],
            "transcripts": [],
        }))
        .unwrap()
    }

    fn file_names(directory: &std::path::Path) -> Vec<String> {
        let mut names = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[test]
    fn markdown_export_file_names_keep_obsidian_wikilinks_working() {
        let directory = tempfile::tempdir().unwrap();
        let long = format!("{}\u{85}z", "a".repeat(178));
        let long_name = format!("{}_z.md", "a".repeat(178));
        for (title, options, expected) in [
            (
                "Weekly sync",
                json!(null),
                "2026-12-08 Weekly sync (0193a1b2).md",
            ),
            (
                "a[b]c#d^e|f/g\\h:i*j?k\"l<m>n\u{7}o",
                json!({"filename": "{title}", "include_id_suffix": false}),
                "a_b_c_d_e_f_g_h_i_j_k_l_m_n_o.md",
            ),
            (
                "Q4 plan — 日本 (draft) v1.2",
                json!({"include_id_suffix": false}),
                "2026-12-08 Q4 plan — 日本 (draft) v1.2.md",
            ),
            (
                "Retro",
                json!({"filename": "{date}-{title}.MD", "include_id_suffix": false}),
                "2026-12-08-Retro.md",
            ),
            (
                "Retro [ ]. ",
                json!({"filename": "{title}", "include_id_suffix": false}),
                "Retro _ _.md",
            ),
            (
                "...",
                json!({"filename": "{title}", "include_id_suffix": false}),
                "Untitled meeting.md",
            ),
            (
                long.as_str(),
                json!({"filename": "{title}", "include_id_suffix": false}),
                long_name.as_str(),
            ),
        ] {
            let step = json!({"type": "markdown_export", "directory": directory.path(), "options": options});
            let path = write_export(&step, &note(NOTE_ID, title)).unwrap();
            assert_eq!(Path::new(&path).file_name().unwrap(), expected, "{title}");
        }
        let step = json!({"type": "markdown_export", "directory": directory.path()});
        let path = write_export(&step, &note("ref#20/6-import", "Weekly sync")).unwrap();
        assert_eq!(
            Path::new(&path).file_name().unwrap(),
            "2026-12-08 Weekly sync (ref_20_6).md"
        );
    }

    #[test]
    fn markdown_export_replaces_its_bracketed_file_and_never_another_file() {
        let directory = tempfile::tempdir().unwrap();
        let step = json!({"type": "markdown_export", "directory": directory.path()});
        let export = note(NOTE_ID, "Weekly sync");
        let legacy = directory
            .path()
            .join("2026-12-08 Weekly sync [0193a1b2].md");
        let current = directory
            .path()
            .join("2026-12-08 Weekly sync (0193a1b2).md");
        std::fs::write(&legacy, format!("{}\n\nEdited\n", export.to_markdown())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        write_export(&step, &export).unwrap();
        assert_eq!(
            file_names(directory.path()),
            ["2026-12-08 Weekly sync (0193a1b2).md"]
        );
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            format!("{}\n", export.to_markdown())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&current).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o640);
        }

        let quoted =
            format!("# Weekly sync\nQuoted from it:\n\n- ID: `{NOTE_ID}`\n- Date: 2026-12-08\n");
        std::fs::write(&legacy, &quoted).unwrap();
        write_export(&step, &export).unwrap();
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), quoted);
        let header = format!("# Weekly sync\n\n- ID: `{NOTE_ID}`\n- Date:");
        remove_legacy_export(directory.path(), &legacy, NOTE_ID, &header).unwrap();
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), quoted);
        assert!(
            file_names(directory.path())
                .iter()
                .all(|name| !name.starts_with(".anlg-export-"))
        );
        #[cfg(unix)]
        {
            std::fs::remove_file(&legacy).unwrap();
            std::os::unix::fs::symlink(&current, &legacy).unwrap();
            write_export(&step, &export).unwrap();
            assert!(legacy.symlink_metadata().unwrap().is_symlink());
        }

        let imported = note("ref#2026-import", "Weekly\nsync");
        let old = directory
            .path()
            .join("2026-12-08 Weekly_sync [ref#2026].md");
        std::fs::write(
            &old,
            format!(
                "<!-- anarlog:legacy-markdown-export \"ref#2026-import\" -->\n\n{}\n",
                imported.to_markdown()
            ),
        )
        .unwrap();
        let path = write_export(&step, &imported).unwrap();
        assert!(!old.exists());
        assert_eq!(
            Path::new(&path).file_name().unwrap(),
            "2026-12-08 Weekly_sync (ref_2026).md"
        );

        let step = json!({
            "type": "markdown_export",
            "directory": directory.path(),
            "options": {"include_id_suffix": false},
        });
        let old = directory.path().join("2026-12-08 Plan #1.md");
        let new = directory.path().join("2026-12-08 Plan _1.md");
        let plan = note(NOTE_ID, "Plan #1");
        std::fs::write(&old, format!("{}\n", plan.to_markdown())).unwrap();
        std::fs::write(&new, &quoted).unwrap();
        assert!(write_export(&step, &plan).is_err());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), quoted);
        assert!(old.exists());

        let first = write_export(&step, &note(NOTE_ID, "Plan [draft]")).unwrap();
        let other = note("0193ffff-0000-7000-8000-000000000000", "Plan _draft_");
        let error = write_export(&step, &other).unwrap_err().to_string();
        assert!(error.contains("belongs to another file"), "{error}");
        assert!(
            std::fs::read_to_string(first)
                .unwrap()
                .contains(&format!("- ID: `{NOTE_ID}`"))
        );
    }

    #[tokio::test]
    async fn quitting_during_a_lookup_waits_only_for_a_sign_in_renewal() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let (asked, mut renewing) = tokio::sync::mpsc::unbounded_channel();
        let (renew, renewed) = tokio::sync::oneshot::channel::<()>();
        let renewed = Arc::new(tokio::sync::Mutex::new(renewed));
        let token_provider: TokenProvider = Arc::new(move || {
            asked.send(()).unwrap();
            let renewed = renewed.clone();
            Box::pin(async move {
                (&mut *renewed.lock().await).await.map_err(failure)?;
                Ok("synthetic".into())
            })
        });
        let client = AutomationClient::with_token_provider(
            "http://127.0.0.1:9",
            token_provider,
            "Fixture".into(),
        )
        .unwrap();
        let lookup = tokio::spawn(client.lookup(runtime.clone(), Arc::default(), |_| {
            futures::future::pending::<Result<()>>()
        }));
        renewing.recv().await.unwrap();

        let mut shutdown = tokio::spawn(async move { runtime.shutdown().await });
        let early = tokio::time::timeout(Duration::from_millis(300), &mut shutdown).await;
        assert!(early.is_err(), "a renewed sign-in must be saved first");
        renew.send(()).unwrap();
        assert!(matches!(
            lookup.await.unwrap(),
            Err(ServiceError::Cancelled)
        ));
        shutdown.await.unwrap().unwrap();
    }
}

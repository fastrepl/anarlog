pub mod calendar;
pub mod data;
pub mod developers;
pub mod developers_view;
pub mod export;
pub mod imports;
pub mod imports_view;
pub mod models;
pub mod storage;
#[cfg(test)]
mod tests;
mod transcript;
pub mod view;
pub mod webhooks;
pub mod whisper;

use std::{path::PathBuf, sync::Arc};

use anlg_calendar::CalendarProviderType;
use desktop_runtime::{Result, RuntimeHandle, ServiceError};
use futures::future::BoxFuture;

use super::services::{
    Action, Field, Mutation, Operation, Outcome, Panel, ProductServices, Request, Row, Surface,
};
use crate::platform::permissions::{NativePermissions, Permission, Status};

/// Permission row details that mean the grant is in place.
pub const PERMISSION_ALLOWED: &str = "Allowed";
pub const PERMISSION_NOT_REQUIRED: &str = "Not required";

pub fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

pub trait HostEffects: Send + Sync {
    fn flush_drafts(&self) -> BoxFuture<'static, Result<()>>;
    fn pause_writers(&self) -> BoxFuture<'static, Result<()>>;
    fn resume_writers(&self) -> BoxFuture<'static, Result<()>>;
    fn relaunch(&self) -> BoxFuture<'static, Result<()>>;
    fn use_model(
        &self,
        model: anlg_local_model::LocalModel,
        endpoint: String,
    ) -> BoxFuture<'static, Result<()>>;
}

#[derive(Clone)]
pub struct LocalServices {
    pub runtime: RuntimeHandle,
    pub cloud: Arc<dyn ProductServices>,
    pub host: Arc<dyn HostEffects>,
    pub permissions: NativePermissions,
    pub models: Arc<models::ModelService>,
    pub calendar: calendar::CalendarService,
    pub developers: developers::DeveloperTools,
    pub storage_root: PathBuf,
    pub database_dir: PathBuf,
    /// `None` when the data is the shipping app's, which must stay where it expects it.
    pub storage_pointer: Option<PathBuf>,
    /// The shipping app's `store.json` in a channel run.
    pub shipping_store: Option<Arc<anlg_desktop_identity::store_json::StoreJson>>,
}

impl ProductServices for LocalServices {
    fn storage_locations(&self) -> Option<super::services::StorageLocations> {
        Some(super::services::StorageLocations {
            data_dir: self.storage_root.clone(),
            database_dir: self.database_dir.clone(),
        })
    }

    fn load(&self, surface: Surface, request: Request) -> BoxFuture<'static, Result<Panel>> {
        if !owned(surface) {
            return self.cloud.load(surface, request);
        }
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .clone()
                .service(move |services| async move {
                    tokio::select! {
                        biased;
                        _ = services.shutdown_requested.cancelled() => Err(ServiceError::Cancelled),
                        panel = this.load_local(surface, request) => panel,
                    }
                })?
                .receive()
                .await
        })
    }

    fn perform(
        &self,
        surface: Surface,
        request: Request,
        mutation: Mutation,
    ) -> BoxFuture<'static, Result<Outcome>> {
        if !owned(surface)
            || matches!(
                mutation.operation.action,
                Action::ConnectImport
                    | Action::SyncImport
                    | Action::EnableCloudApi
                    | Action::BackfillCloudApi
                    | Action::CreateApiKey
                    | Action::CopyApiKey
                    | Action::RevokeApiKey
                    | Action::CreateWebhook
                    | Action::DeleteWebhook
                    | Action::SetWebhookActive
                    | Action::TestWebhook
            )
        {
            return self.cloud.perform(surface, request, mutation);
        }
        let this = self.clone();
        Box::pin(async move {
            this.runtime
                .clone()
                .service(
                    move |_| async move { this.perform_local(surface, request, mutation).await },
                )?
                .receive()
                .await
        })
    }
}

fn owned(surface: Surface) -> bool {
    matches!(
        surface,
        Surface::Onboarding
            | Surface::Permissions
            | Surface::Imports
            | Surface::Exports
            | Surface::Models
            | Surface::Calendar
            | Surface::Developers
            | Surface::Storage
    )
}

impl LocalServices {
    async fn load_local(&self, surface: Surface, request: Request) -> Result<Panel> {
        if request.cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let mut rows = Vec::new();
        let mut actions = Vec::new();
        let mut fields = Vec::new();
        let mut permissions_ready = false;
        match surface {
            Surface::Permissions => {
                let permissions = self.permissions.clone();
                let states = tokio::task::spawn_blocking(move || permission_rows(&permissions))
                    .await
                    .map_err(failure)?;
                permissions_ready = states
                    .iter()
                    .filter(|(id, _, _)| id != "calendar")
                    .all(|(_, _, status)| matches!(status, Status::Granted | Status::NotRequired));
                for (id, title, status) in states {
                    let detail = match status {
                        Status::Granted => PERMISSION_ALLOWED.into(),
                        Status::NotRequired => PERMISSION_NOT_REQUIRED.into(),
                        Status::Denied(error) => error,
                    };
                    rows.push(row(&id, title, &detail));
                    actions.push(operation(
                        &format!("{id}:request"),
                        "Allow access",
                        Action::RequestPermission,
                        Some(&id),
                    ));
                    actions.push(operation(
                        &format!("{id}:settings"),
                        "Open System Settings",
                        Action::OpenPermissionSettings,
                        Some(&id),
                    ));
                }
            }
            Surface::Onboarding => {
                let complete = data::setting_value(
                    &self.runtime,
                    crate::product::onboarding::NEEDED_KEY.into(),
                )
                .await?
                    == Some(serde_json::Value::Bool(false));
                rows.push(row("welcome", "Welcome to Anarlog", if complete { "Setup complete. Your welcome meeting is saved." } else { "Your private AI notepad for meetings. Set up permissions, connect your calendar, and bring your notes." }));
                actions.push(operation(
                    "complete",
                    "Open Anarlog",
                    Action::CompleteOnboarding,
                    None,
                ));
            }
            Surface::Imports => {
                rows.push(row("files", "Import from files", "Choose meeting JSON, CSV, Markdown, text, SRT or VTT. Up to 20 MB per file and 100 MB total. All selected meetings are committed together."));
                actions.push(operation(
                    "import",
                    "Choose files",
                    Action::ImportFiles,
                    None,
                ));
            }
            Surface::Exports => {
                rows.push(row("formats", "Export meeting", "Export your summary, memo and transcript. Canonical JSON preserves unknown document nodes and original transcript data."));
                fields.extend([
                    field("format", "Format", "pdf"),
                    field("memo", "Include memo", "false"),
                    field("summary", "Include summary", "true"),
                    field("transcript", "Include transcript", "false"),
                ]);
                actions.push(operation("export", "Export", Action::Export, None));
            }
            Surface::Models => {
                let prefs = crate::meeting::config::preferences(&self.runtime).await?;
                let stt_provider = prefs.text("current_stt_provider");
                let stt_model = prefs.text("current_stt_model");
                let llm_provider = prefs.text("current_llm_provider");
                let llm_model = prefs.text("current_llm_model");
                for model in models::ModelService::registry() {
                    let state = self.models.state(model.clone()).await?;
                    if state.unavailable == Some(models::NOT_IN_BUILD) && !state.installed {
                        continue;
                    }
                    let id = model.cli_name();
                    let in_process = matches!(
                        &model,
                        anlg_local_model::LocalModel::Soniqo(_)
                            | anlg_local_model::LocalModel::AppleSpeech(_)
                            | anlg_local_model::LocalModel::Whisper(_)
                    );
                    let selected = match &model {
                        anlg_local_model::LocalModel::Soniqo(_) => {
                            matches!(stt_provider.as_str(), "soniqo" | "anarlog" | "hyprnote")
                                && stt_model == id
                        }
                        anlg_local_model::LocalModel::AppleSpeech(_) => {
                            matches!(
                                stt_provider.as_str(),
                                "apple_speech" | "apple-speech" | "anarlog" | "hyprnote"
                            ) && stt_model == id
                        }
                        anlg_local_model::LocalModel::Whisper(_) => {
                            stt_provider == "local_file" && stt_model == id
                        }
                        anlg_local_model::LocalModel::GgufLlm(_) => {
                            llm_provider == "local" && llm_model == id
                        }
                        _ => false,
                    };
                    let locale = crate::i18n::active_locale();
                    let status = state.unavailable.unwrap_or(if state.installed {
                        "Downloaded"
                    } else {
                        "Not downloaded"
                    });
                    let mut details = vec![
                        crate::i18n::t_for(locale, &model.description()).into_owned(),
                        crate::i18n::t_static(locale, status).to_owned(),
                    ];
                    let activity = if in_process && state.in_use {
                        Some("In use")
                    } else if in_process && state.installed && selected {
                        Some("Active")
                    } else if state.running {
                        Some("Running")
                    } else {
                        None
                    };
                    if let Some(activity) = activity {
                        details.push(crate::i18n::t_static(locale, activity).to_owned());
                    }
                    match &state.progress {
                        Some(anlg_model_downloader::DownloadStatus::Downloading(percent)) => {
                            details.push(crate::i18n::tf_for(
                                locale,
                                "Downloading {percent}%",
                                &[("percent", &percent.to_string())],
                            ));
                        }
                        Some(anlg_model_downloader::DownloadStatus::Failed(error)) => {
                            details.push(crate::i18n::t_for(locale, error).into_owned());
                        }
                        _ => {}
                    }
                    rows.push(row(
                        id,
                        &crate::i18n::t_for(locale, &model.display_name()),
                        &details.join(" · "),
                    ));
                    let mut available = Vec::new();
                    if state.running {
                        available.push(("stop", "Stop", Action::StopModel));
                    } else if state.installed {
                        if !in_process || !selected {
                            available.push((
                                if in_process { "use" } else { "start" },
                                if in_process { "Use" } else { "Start" },
                                Action::StartModel,
                            ));
                        }
                        available.push(("delete", "Delete", Action::DeleteModel));
                    } else {
                        available.push(("download", "Download", Action::DownloadModel));
                        if matches!(
                            state.progress,
                            Some(anlg_model_downloader::DownloadStatus::Downloading(_))
                        ) {
                            available.push(("cancel", "Cancel download", Action::CancelDownload));
                        }
                    }
                    for (suffix, label, action) in available {
                        let mut op = operation(&format!("{id}:{suffix}"), label, action, Some(id));
                        if let Some(reason) = state.unavailable
                            && op.action != Action::DeleteModel
                        {
                            op.disabled_reason = Some(reason.into());
                        } else if state.in_use
                            && matches!(
                                op.action,
                                Action::DeleteModel | Action::CancelDownload | Action::StartModel
                            )
                        {
                            op.disabled_reason = Some(
                                "Finish the active recording before changing or deleting this model"
                                    .into(),
                            );
                        }
                        actions.push(op);
                    }
                }
            }
            Surface::Calendar => {
                let offset = self.calendar.page(&request.scope)?;
                let mut discovered = Vec::new();
                let connections = match self
                    .calendar
                    .server_connections(request.cancel.clone())
                    .await
                {
                    Ok(snapshot) => {
                        let (ready, deferred) = self
                            .calendar
                            .retire_missing_and_filter_connections(&self.runtime, &snapshot)
                            .await?;
                        for (provider, error) in deferred {
                            tracing::warn!(
                                ?provider,
                                %error,
                                "deferring calendar discovery until connection retirement succeeds"
                            );
                            rows.push(row(
                                &format!("retirement-status:{}", provider_id(provider)),
                                "Calendar account",
                                &error.to_string(),
                            ));
                        }
                        ready
                    }
                    Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
                    Err(error) => {
                        rows.push(row(
                            "connection-status",
                            "Calendar account",
                            &error.to_string(),
                        ));
                        Vec::new()
                    }
                };
                for provider in anlg_calendar::available_providers() {
                    let id = provider_id(provider);
                    rows.push(row(
                        id,
                        match provider {
                            CalendarProviderType::Apple => "Apple Calendar",
                            CalendarProviderType::Google => "Google Calendar",
                            CalendarProviderType::Outlook => "Outlook Calendar",
                        },
                        "Connect your calendar to see upcoming meetings",
                    ));
                    actions.push(operation(
                        &format!("{id}:connect"),
                        "Connect",
                        Action::ConnectCalendar,
                        Some(id),
                    ));
                    let ids: Vec<(String, Option<String>)> = if id == "apple" {
                        vec![("apple".into(), None)]
                    } else {
                        connections
                            .iter()
                            .filter(|entry| entry.provider == provider)
                            .map(|entry| {
                                (entry.connection_id.clone(), entry.account_identity.clone())
                            })
                            .collect()
                    };
                    for (connection, account_identity) in ids {
                        match self
                            .calendar
                            .discover_with_identity(
                                &self.runtime,
                                provider,
                                connection.clone(),
                                account_identity,
                                request.cancel.clone(),
                            )
                            .await
                        {
                            Ok(calendars) => {
                                self.calendar.record_discovery_success(
                                    provider,
                                    &connection,
                                    &calendars,
                                );
                                if calendars.is_empty() && id != "apple" {
                                    discovered.push(serde_json::json!({"id":format!("{id}:{connection}"),"name":format!("{id} account"),"connection_only":true,"provider":id,"connection":connection}));
                                }
                                discovered.extend(calendars);
                            }
                            Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
                            Err(error) => {
                                let issue = calendar::CalendarSyncIssue::from_error(&error);
                                self.calendar.set_discovery_issue(
                                    provider,
                                    &connection,
                                    Some(issue),
                                );
                                rows.push(row(
                                    &format!("{id}:{connection}"),
                                    "Calendar connection",
                                    issue.message(),
                                ));
                            }
                        }
                    }
                }
                discovered.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                let offset = offset.min(discovered.len().saturating_sub(1) / 24 * 24);
                let mut connections = std::collections::BTreeSet::new();
                for calendar in discovered.iter().skip(offset).take(24) {
                    let key = calendar["id"].as_str().ok_or(ServiceError::Conflict)?;
                    let enabled = calendar["enabled"].as_bool().unwrap_or(false);
                    if enabled {
                        match self
                            .calendar
                            .refresh(&self.runtime, key.into(), None, request.cancel.clone())
                            .await
                        {
                            Ok(()) => {
                                if let (Ok(provider), Some(connection)) = (
                                    parse_provider(calendar["provider"].as_str().unwrap_or("")),
                                    calendar["connection"].as_str(),
                                ) {
                                    self.calendar
                                        .set_calendar_issue(provider, connection, key, None);
                                }
                            }
                            Err(ServiceError::Cancelled) => return Err(ServiceError::Cancelled),
                            Err(error) => {
                                let issue = calendar::CalendarSyncIssue::from_error(&error);
                                if let (Ok(provider), Some(connection)) = (
                                    parse_provider(calendar["provider"].as_str().unwrap_or("")),
                                    calendar["connection"].as_str(),
                                ) {
                                    self.calendar.set_calendar_issue(
                                        provider,
                                        connection,
                                        key,
                                        Some(issue),
                                    );
                                }
                                rows.push(row(
                                    &format!("calendar-error:{key}"),
                                    calendar["name"].as_str().unwrap_or("Calendar"),
                                    issue.message(),
                                ));
                            }
                        }
                    }
                    rows.push(row(
                        key,
                        calendar["name"].as_str().unwrap_or("Untitled"),
                        if enabled { "Enabled" } else { "Disabled" },
                    ));
                    if calendar["connection_only"] != true {
                        actions.push(operation(
                            key,
                            if enabled { "Disable" } else { "Enable" },
                            Action::SelectProvider,
                            Some(key),
                        ));
                    }
                    if calendar["provider"] != "apple" {
                        connections.insert(format!(
                            "{}:{}",
                            calendar["provider"].as_str().unwrap_or(""),
                            calendar["connection"].as_str().unwrap_or("")
                        ));
                    }
                }
                for connection in connections {
                    actions.push(operation(
                        &format!("disconnect:{connection}"),
                        "Disconnect account",
                        Action::DisconnectCalendar,
                        Some(&connection),
                    ));
                }
                if offset > 0 {
                    actions.push(operation(
                        "previous-calendars",
                        "Previous",
                        Action::NextPage,
                        Some(&offset.saturating_sub(24).to_string()),
                    ));
                }
                if offset + 24 < discovered.len() {
                    actions.push(operation(
                        "next-calendars",
                        "Next",
                        Action::NextPage,
                        Some(&(offset + 24).to_string()),
                    ));
                }
            }
            Surface::Storage => {
                rows.push(row(
                    "storage",
                    "Where your notes and recordings are stored",
                    &self.storage_root.display().to_string(),
                ));
                if self.storage_pointer.is_some() {
                    rows.push(row("safe-copy","Change storage location","Copies and validates your data before switching. Original files remain available for rollback."));
                    actions.push(operation("move", "Change", Action::MoveStorage, None));
                }
            }
            _ => return Err(ServiceError::Conflict),
        }
        Ok(Panel {
            scope: request.scope,
            status: "".into(),
            rows: rows.into(),
            fields: fields.into(),
            operations: actions.into(),
            permissions_ready,
        })
    }

    async fn perform_local(
        &self,
        surface: Surface,
        request: Request,
        mutation: Mutation,
    ) -> Result<Outcome> {
        if request.cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let target = mutation.operation.target_id.as_deref().unwrap_or("");
        match (surface, &mutation.operation.action) {
            (Surface::Onboarding, Action::CompleteOnboarding) => {
                return crate::product::onboarding::complete(
                    &self.runtime,
                    self.shipping_store.clone(),
                )
                .await
                .map(Outcome::OpenSession);
            }
            (Surface::Permissions, Action::RequestPermission | Action::OpenPermissionSettings) => {
                let permission = permission(target)?;
                let native = self.permissions.clone();
                let settings = mutation.operation.action == Action::OpenPermissionSettings;
                tokio::task::spawn_blocking(move || {
                    if settings {
                        return native.open_settings(permission);
                    }
                    match native.request(permission) {
                        Status::Denied(error) => Err(failure(error)),
                        _ => Ok(()),
                    }
                })
                .await
                .map_err(failure)??;
            }
            (Surface::Imports, Action::ImportFiles | Action::RetryImport) => {
                let files = crate::platform::os::dialog(|| {
                    crate::platform::os::file_dialog()
                        .set_title("Import meetings")
                        .add_filter(
                            "Meeting exports",
                            &["json", "csv", "md", "markdown", "txt", "srt", "vtt"],
                        )
                        .pick_files()
                })
                .await
                .ok_or(ServiceError::Cancelled)?;
                let ids = data::import_files(
                    &self.runtime,
                    files.iter().map(|file| file.path().to_owned()).collect(),
                    request.cancel,
                )
                .await?;
                if let Some(id) = ids.into_iter().next() {
                    return Ok(Outcome::OpenSession(id));
                }
            }
            (Surface::Exports, Action::Export) => {
                self.host.flush_drafts().await?;
                let id = request
                    .scope
                    .session_id
                    .ok_or_else(|| failure("Open a meeting before exporting"))?;
                let options = export::ExportOptions {
                    format: match field_value(&mutation, "format") {
                        "pdf" => export::Format::Pdf,
                        "md" => export::Format::Markdown,
                        "txt" => export::Format::Text,
                        "org" => export::Format::Org,
                        "json" => export::Format::Canonical,
                        _ => return Err(failure("Unknown export format")),
                    },
                    memo: field_value(&mutation, "memo") == "true",
                    summary: field_value(&mutation, "summary") != "false",
                    transcript: field_value(&mutation, "transcript") == "true",
                    summary_id: None,
                };
                let meeting = data::snapshot(&self.runtime, id).await?;
                let file = crate::platform::os::dialog(|| {
                    crate::platform::os::file_dialog()
                        .set_title("Export meeting")
                        .set_file_name(format!(
                            "{}.{}",
                            anlg_meeting_import::safe_file_component(meeting.title()),
                            options.format.extension()
                        ))
                        .add_filter("Export", &[options.format.extension()])
                        .save_file()
                })
                .await
                .ok_or(ServiceError::Cancelled)?;
                if request.cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                tokio::task::spawn_blocking(move || {
                    export::export(&meeting, &options, file.path())
                })
                .await
                .map_err(failure)??;
            }
            (Surface::Models, action) => {
                let model = models::ModelService::resolve(target)?;
                match action {
                    Action::DownloadModel | Action::RetryDownload => {
                        self.models.download(model).await?
                    }
                    Action::CancelDownload => self.models.cancel(model).await?,
                    Action::DeleteModel => self.models.delete(model).await?,
                    Action::StartModel => {
                        self.models.stop_kind(&model).await?;
                        let endpoint = self.models.start(model.clone(), request.cancel).await?;
                        if let Err(error) = self.host.use_model(model.clone(), endpoint).await {
                            self.models.stop_kind(&model).await?;
                            return Err(error);
                        }
                    }
                    Action::StopModel => self.models.stop_kind(&model).await?,
                    _ => return Err(ServiceError::Conflict),
                }
            }
            (Surface::Calendar, Action::ConnectCalendar) => {
                let provider = parse_provider(target)?;
                if provider == CalendarProviderType::Apple {
                    let permissions = self.permissions.clone();
                    let status = tokio::task::spawn_blocking(move || {
                        permissions.request(Permission::Calendar)
                    })
                    .await
                    .map_err(failure)?;
                    if let Status::Denied(error) = status {
                        return Err(failure(error));
                    }
                } else {
                    self.calendar.auth.connect(provider, request.cancel).await?;
                }
            }
            (Surface::Calendar, Action::DisconnectCalendar) => {
                let (provider, connection) = target
                    .split_once(':')
                    .ok_or_else(|| failure("Missing calendar connection"))?;
                let provider_type = parse_provider(provider)?;
                self.calendar
                    .auth
                    .disconnect(provider_type, connection.into(), request.cancel)
                    .await?;
                self.calendar
                    .retire_disconnected_connection(&self.runtime, provider_type, connection.into())
                    .await?;
            }
            (Surface::Calendar, Action::SelectProvider) => {
                self.calendar
                    .toggle(&self.runtime, target.into(), request.cancel)
                    .await?;
            }
            (Surface::Calendar, Action::NextPage) => {
                self.calendar
                    .set_page(request.scope.clone(), target.parse().map_err(failure)?)?;
            }
            (Surface::Storage, Action::MoveStorage) => {
                let pointer = self.storage_pointer.clone().ok_or(ServiceError::Conflict)?;
                let target = crate::platform::os::dialog(|| {
                    crate::platform::os::file_dialog()
                        .set_title("Choose empty storage location")
                        .pick_folder()
                })
                .await
                .ok_or(ServiceError::Cancelled)?
                .path()
                .to_owned();
                self.host.flush_drafts().await?;
                self.host.pause_writers().await?;
                let root = self.storage_root.clone();
                let cancel = request.cancel;
                let result = tokio::task::spawn_blocking(move || {
                    let prepared = storage::PreparedMove::prepare(&root, &target, &cancel)?;
                    match prepared.commit(&pointer, &cancel) {
                        Ok(committed) => Ok(committed),
                        Err(error) => {
                            prepared.abort()?;
                            Err(error)
                        }
                    }
                })
                .await
                .map_err(failure)
                .and_then(|result| result);
                let committed = match result {
                    Ok(committed) => committed,
                    Err(error) => {
                        self.host.resume_writers().await?;
                        return Err(error);
                    }
                };
                if let Err(error) = self.host.relaunch().await {
                    tokio::task::spawn_blocking(move || committed.rollback())
                        .await
                        .map_err(failure)??;
                    self.host.resume_writers().await?;
                    return Err(error);
                }
            }
            _ => return Err(ServiceError::Conflict),
        }
        Ok(Outcome::Refresh)
    }
}

fn field_value<'a>(mutation: &'a Mutation, key: &str) -> &'a str {
    mutation
        .fields
        .iter()
        .find(|(id, _)| id.as_ref() == key)
        .map(|(_, value)| value.as_ref())
        .unwrap_or("")
}

pub fn operation(id: &str, label: &str, action: Action, target: Option<&str>) -> Operation {
    let confirmation = action.requires_confirmation().then(|| {
        format!("{label}? This changes your local installation or stored settings.").into()
    });
    Operation {
        id: id.into(),
        label: label.into(),
        action,
        target_id: target.map(Into::into),
        disabled_reason: None,
        confirmation,
    }
}

fn row(id: &str, title: &str, detail: &str) -> Row {
    Row {
        id: id.into(),
        title: title.into(),
        detail: detail.into(),
    }
}
fn field(id: &str, label: &str, value: &str) -> Field {
    Field {
        id: id.into(),
        label: label.into(),
        value: value.into(),
    }
}

fn permission(id: &str) -> Result<Permission> {
    match id {
        "microphone" => Ok(Permission::Microphone),
        "system_audio" => Ok(Permission::SystemAudio),
        "accessibility" => Ok(Permission::Accessibility),
        "calendar" => Ok(Permission::Calendar),
        _ => Err(ServiceError::Conflict),
    }
}

fn permission_rows(permissions: &NativePermissions) -> Vec<(String, &'static str, Status)> {
    [
        ("microphone", "Microphone", Permission::Microphone),
        ("system_audio", "System audio", Permission::SystemAudio),
        ("accessibility", "Accessibility", Permission::Accessibility),
        ("calendar", "Calendar", Permission::Calendar),
    ]
    .into_iter()
    .map(|(id, title, permission)| (id.into(), title, permissions.check(permission)))
    .collect()
}

fn provider_id(provider: CalendarProviderType) -> &'static str {
    match provider {
        CalendarProviderType::Apple => "apple",
        CalendarProviderType::Google => "google",
        CalendarProviderType::Outlook => "outlook",
    }
}

fn parse_provider(value: &str) -> Result<CalendarProviderType> {
    match value {
        "apple" => Ok(CalendarProviderType::Apple),
        "google" => Ok(CalendarProviderType::Google),
        "outlook" => Ok(CalendarProviderType::Outlook),
        _ => Err(failure("Unknown calendar provider")),
    }
}

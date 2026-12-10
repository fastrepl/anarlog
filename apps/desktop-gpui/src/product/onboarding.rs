//! First-run onboarding, ported from `apps/desktop/src/onboarding`: the step order, which
//! sections show, and the decisions each step makes. `view` renders it and `bgm` plays its
//! background music.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

use crate::product::local::failure;

mod bgm;
pub mod demo;
mod view;

pub use view::{OnboardingPreview, OnboardingView, State};

/// `packages/pricing/src/trial-policy.json`.
pub const PRO_TRIAL_DAYS: u32 = 7;
pub const WORK_EMAIL_TRIAL_DAYS: u32 = 30;
pub const REFERRAL_TRIAL_DAYS: u32 = 30;

/// Only a just-created account is offered a retry with a work email (`trial-start.ts`).
const SWITCHABLE_ACCOUNT_AGE_MS: i64 = 30 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialOffer {
    Referral,
    WorkEmail,
    PersonalEmail,
}

impl TrialOffer {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "referral" => Some(Self::Referral),
            "work_email" => Some(Self::WorkEmail),
            "personal_email" => Some(Self::PersonalEmail),
            _ => None,
        }
    }

    pub fn days(self) -> u32 {
        match self {
            Self::Referral => REFERRAL_TRIAL_DAYS,
            Self::WorkEmail => WORK_EMAIL_TRIAL_DAYS,
            Self::PersonalEmail => PRO_TRIAL_DAYS,
        }
    }
}

/// Parsed response from `GET /subscription/can-start-trial`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrialEligibility {
    pub can_start_trial: bool,
    pub offer: Option<TrialOffer>,
    pub trial_days: Option<u32>,
}

pub fn parse_trial_eligibility(value: &serde_json::Value) -> TrialEligibility {
    let can_start_trial = value["canStartTrial"].as_bool().unwrap_or(false);
    let offer = value["offer"].as_str().and_then(TrialOffer::parse);
    let trial_days = value["trialDays"]
        .as_u64()
        .and_then(|days| u32::try_from(days).ok())
        .or_else(|| offer.map(TrialOffer::days));
    TrialEligibility {
        can_start_trial,
        offer,
        trial_days,
    }
}

/// Parsed response from `POST /subscription/start-trial`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialStartOutcome {
    Started {
        offer: Option<TrialOffer>,
        trial_days: Option<u32>,
    },
    NotEligible,
}

pub fn parse_trial_start(value: &serde_json::Value) -> Option<TrialStartOutcome> {
    let started = value["started"].as_bool().unwrap_or(false);
    let reason = value["reason"].as_str();
    if started || reason == Some("started") {
        let offer = value["offer"].as_str().and_then(TrialOffer::parse);
        let trial_days = value["trialDays"]
            .as_u64()
            .and_then(|days| u32::try_from(days).ok())
            .or_else(|| offer.map(TrialOffer::days));
        Some(TrialStartOutcome::Started { offer, trial_days })
    } else if reason == Some("not_eligible")
        || value.get("started") == Some(&serde_json::json!(false))
    {
        Some(TrialStartOutcome::NotEligible)
    } else {
        None
    }
}

/// Pure switchability check against the timestamp when this app session first saw `account`.
pub fn is_switchable_at(created_at: Option<&str>, first_seen_ms: i64) -> bool {
    let Some(created_at) = created_at else {
        return false;
    };
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(created_at) else {
        return false;
    };
    let age = first_seen_ms - parsed.timestamp_millis();
    (0..SWITCHABLE_ACCOUNT_AGE_MS).contains(&age)
}

/// Measured from when this app session first saw the user, so the work-email choice does not
/// expire while it is on screen (shipping `isSwitchableAccount`).
pub fn is_switchable_account(user_id: &str, created_at: Option<&str>) -> bool {
    static FIRST_SEEN_AT: LazyLock<Mutex<HashMap<String, i64>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    if created_at.is_none() {
        return false;
    }
    let seen_at = {
        let mut seen = FIRST_SEEN_AT
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *seen
            .entry(user_id.to_owned())
            .or_insert_with(|| chrono::Utc::now().timestamp_millis())
    };
    is_switchable_at(created_at, seen_at)
}

/// `app_settings` key; a fresh profile has no row and needs onboarding (shipping's
/// `OnboardingNeeded2` store key defaults to true).
pub const NEEDED_KEY: &str = "onboarding_needed";

pub fn needed(stored: Option<&serde_json::Value>) -> bool {
    stored.and_then(serde_json::Value::as_bool).unwrap_or(true)
}

/// Finishes onboarding, and in a channel run also records it in `store.json`, where the
/// shipping app reads it after a rollback.
pub async fn complete(
    runtime: &desktop_runtime::RuntimeHandle,
    shipping: Option<std::sync::Arc<anlg_desktop_identity::store_json::StoreJson>>,
) -> desktop_runtime::Result<desktop_runtime::SessionId> {
    let welcome = crate::product::local::data::complete_onboarding(runtime).await?;
    if let Some(store) = shipping {
        use crate::shipping_store::{DESKTOP, ONBOARDING_NEEDED, write};
        runtime
            .service(move |_| write(store, DESKTOP, ONBOARDING_NEEDED, false.into()))?
            .receive()
            .await?;
    }
    Ok(welcome)
}

/// A channel run counts an onboarding the shipping app finished, which it records only in
/// `store.json`. Run before anything reads [`NEEDED_KEY`].
pub async fn import_shipping(
    runtime: &desktop_runtime::RuntimeHandle,
    store: std::sync::Arc<anlg_desktop_identity::store_json::StoreJson>,
) -> desktop_runtime::Result<()> {
    use crate::shipping_store::{DESKTOP, ONBOARDING_NEEDED};
    runtime
        .submit(move |services| async move {
            let stored = crate::shipping_store::read(store, DESKTOP, ONBOARDING_NEEDED).await?;
            if needed(stored.as_ref()) {
                return Ok(());
            }
            services
                .executor
                .execute(
                    "INSERT INTO app_settings (id, value_json) VALUES (?1, 'false') ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE app_settings.value_json IS NOT excluded.value_json".into(),
                    vec![serde_json::json!(NEEDED_KEY)],
                )
                .await
                .map(|_| ())
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        })?
        .receive()
        .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Permissions,
    Login,
    Calendar,
    Imports,
    Final,
}

/// `config.tsx`: only macOS asks for permissions up front.
pub fn steps(macos: bool) -> &'static [Step] {
    const MACOS: &[Step] = &[
        Step::Permissions,
        Step::Login,
        Step::Calendar,
        Step::Imports,
        Step::Final,
    ];
    if macos { MACOS } else { &MACOS[1..] }
}

pub fn next(steps: &[Step], step: Step) -> Option<Step> {
    let index = steps.iter().position(|candidate| *candidate == step)?;
    steps.get(index + 1).copied()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Completed,
    Active,
    Upcoming,
}

/// `getStepStatus`; `None` for a step this platform does not have.
pub fn section(steps: &[Step], step: Step, current: Step) -> Option<Section> {
    let index = steps.iter().position(|candidate| *candidate == step)?;
    let current = steps.iter().position(|candidate| *candidate == current)?;
    Some(match index.cmp(&current) {
        std::cmp::Ordering::Less => Section::Completed,
        std::cmp::Ordering::Equal => Section::Active,
        std::cmp::Ordering::Greater => Section::Upcoming,
    })
}

/// `PermissionStatus` from the permissions plugin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Access {
    #[default]
    NeverRequested,
    Denied,
    Authorized,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Permission {
    Microphone,
    SystemAudio,
    Accessibility,
    Calendar,
}

impl Permission {
    /// Row and target ids of the product permission service.
    pub fn id(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::SystemAudio => "system_audio",
            Self::Accessibility => "accessibility",
            Self::Calendar => "calendar",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionAction {
    Request,
    OpenSettings,
}

/// `handleAction` in `permissions.tsx`. On macOS a denied microphone or system-audio grant can
/// only be changed in System Settings; elsewhere the runtime retries the request.
pub fn permission_action(permission: Permission, access: Access, macos: bool) -> PermissionAction {
    let opens_settings_when_denied = macos && permission != Permission::Accessibility;
    if opens_settings_when_denied && access == Access::Denied {
        PermissionAction::OpenSettings
    } else {
        PermissionAction::Request
    }
}

/// The permissions step continues by itself once every listed grant is authorized.
pub fn permissions_complete(
    microphone: Access,
    system_audio: Access,
    accessibility: Access,
) -> bool {
    [microphone, system_audio, accessibility]
        .iter()
        .all(|access| *access == Access::Authorized)
}

/// The completed account section's title.
pub fn login_completed_title(signed_in: bool, skipped: bool) -> &'static str {
    if signed_in {
        "Signed in"
    } else if skipped {
        "Skipped"
    } else {
        "Account"
    }
}

/// An optional section's completed title: what it set up, or "Skipped" when it set up nothing.
pub fn optional_completed_title(done: bool, title: &'static str) -> &'static str {
    if done { title } else { "Skipped" }
}

/// `TrialPhase` from `account/trial.tsx`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrialPhase {
    Checking,
    Starting,
    AlreadyPaid,
    AlreadyTrialing,
    Choose { email: Option<Arc<str>> },
    Started { days: Option<u32> },
    NotEligible,
    Failed,
}

impl TrialPhase {
    /// How long the result stays on screen before the step continues; `None` while working
    /// or waiting for the user's personal-email vs work-email choice.
    pub fn continue_after_ms(&self) -> Option<u64> {
        match self {
            Self::Checking | Self::Starting | Self::Choose { .. } => None,
            Self::Started { .. } => Some(2500),
            Self::AlreadyPaid | Self::AlreadyTrialing | Self::Failed => Some(1500),
            Self::NotEligible => Some(0),
        }
    }
}

/// Entitlement claims of the signed-in account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Billing {
    pub paid: bool,
    pub trialing: bool,
}

/// What the account step does once it knows the account's billing state and trial offer.
pub fn trial_decision(
    billing: Billing,
    eligibility: TrialEligibility,
    switchable: bool,
    kept_personal: bool,
    email: Option<Arc<str>>,
) -> TrialPhase {
    if billing.paid && !billing.trialing {
        TrialPhase::AlreadyPaid
    } else if billing.trialing {
        TrialPhase::AlreadyTrialing
    } else if !eligibility.can_start_trial {
        TrialPhase::NotEligible
    } else if switchable && !kept_personal && eligibility.offer == Some(TrialOffer::PersonalEmail) {
        TrialPhase::Choose { email }
    } else {
        TrialPhase::Starting
    }
}

/// A calendar provider button's click (`handleConnect` in `calendar.tsx`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectAction {
    /// Signed out: go back to the account step and start sign-in.
    SignIn,
    Connect,
    /// A connect flow is already opening.
    Ignore,
}

pub fn connect_action(signed_in: bool, opening: bool) -> ConnectAction {
    if !signed_in {
        ConnectAction::SignIn
    } else if opening {
        ConnectAction::Ignore
    } else {
        ConnectAction::Connect
    }
}

/// The account step's other way to transcripts and summaries, offered where both run on the
/// Mac: Apple Speech and Apple Intelligence, with no account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnDevice {
    Offered,
    /// Waiting for Apple Speech's models, with download progress when macOS reports one.
    Preparing(Option<u8>),
    Failed,
    Chosen,
}

const AI_KEYS: [&str; 4] = [
    "current_stt_provider",
    "current_stt_model",
    "current_llm_provider",
    "current_llm_model",
];

/// The rows [`use_on_device`] writes, the same ones Settings' model choices write.
const ON_DEVICE: [(&str, &str); 5] = [
    ("current_stt_provider", "apple_speech"),
    (
        "current_stt_model",
        anlg_transcribe_speechanalyzer::MODEL_ID,
    ),
    ("current_llm_provider", "apple_foundation"),
    (
        "current_llm_model",
        crate::product::provider_catalog::APPLE_FOUNDATION_MODEL,
    ),
    ("current_llm_reasoning_effort", "default"),
];

/// Whether to offer [`OnDevice`]: Apple Speech can transcribe the language recordings use,
/// Apple Intelligence is on, Anarlog's AI isn't turned off, and managed settings lock neither
/// model choice.
pub async fn on_device_offered(runtime: &desktop_runtime::RuntimeHandle) -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let checked = async {
        let speech = runtime
            .service(|services| async move {
                let available = tokio::task::spawn_blocking(|| {
                    anlg_transcribe_speechanalyzer::AppleSpeechModel::Default
                        .is_available_on_current_platform()
                });
                tokio::select! {
                    biased;
                    _ = services.shutdown_requested.cancelled() => {
                        Err(desktop_runtime::ServiceError::Cancelled)
                    }
                    available = available => available.map_err(failure),
                }
            })?
            .receive()
            .await?
            && apple_speech_locale(runtime).await?.is_some();
        let intelligence = runtime
            .service(|services| async move {
                tokio::select! {
                    biased;
                    _ = services.shutdown_requested.cancelled() => {
                        Err(desktop_runtime::ServiceError::Cancelled)
                    }
                    availability = crate::meeting::foundation::availability() => Ok(matches!(
                        availability,
                        crate::meeting::foundation::Availability::Available
                    )),
                }
            })?
            .receive()
            .await?;
        let managed = runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "SELECT id FROM managed_app_settings WHERE id IN (?,?,?,?) LIMIT 1".into(),
                        AI_KEYS.iter().map(|key| serde_json::json!(key)).collect(),
                    )
                    .await
                    .map_err(failure)
            })?
            .receive()
            .await?;
        desktop_runtime::Result::Ok(
            speech && intelligence && managed.is_empty() && !intelligence_disabled(runtime).await?,
        )
    };
    checked.await.unwrap_or(false)
}

/// Anarlog's effective "AI off" setting, which leaves summaries unconfigured whatever the model.
async fn intelligence_disabled(
    runtime: &desktop_runtime::RuntimeHandle,
) -> desktop_runtime::Result<bool> {
    Ok(crate::meeting::config::preferences(runtime)
        .await?
        .value("intelligence_disabled")
        == &serde_json::Value::Bool(true))
}

/// The locale Apple Speech records in: the app's meeting languages matched against the
/// languages added in System Settings, as a recording resolves them. Recording checks the
/// primary System Settings language's model before it starts, so a meeting language other
/// than that one gets `None`: one download couldn't make both ready.
async fn apple_speech_locale(
    runtime: &desktop_runtime::RuntimeHandle,
) -> desktop_runtime::Result<Option<String>> {
    let languages = crate::meeting::config::preferences(runtime)
        .await?
        .languages()?;
    runtime
        .service(move |services| async move {
            let locale = tokio::task::spawn_blocking(move || {
                use anlg_transcribe_speechanalyzer as speech;
                let meeting = speech::resolve_session_locale(&languages)?;
                (speech::resolve_session_locale(&[]).as_ref() == Some(&meeting)).then_some(meeting)
            });
            tokio::select! {
                biased;
                _ = services.shutdown_requested.cancelled() => {
                    Err(desktop_runtime::ServiceError::Cancelled)
                }
                locale = locale => locale.map_err(failure),
            }
        })?
        .receive()
        .await
}

/// What a check of one locale's Apple Speech model leads to.
#[derive(Debug, PartialEq)]
enum SpeechModel {
    Ready,
    Downloading(Option<u8>),
    Start,
    Failed(String),
}

/// After this offer `started` the download, a model that is neither installed nor downloading
/// failed: macOS reports a failed download as idle on the next check, which must not start it
/// again.
fn speech_model(
    status: &str,
    progress: Option<u8>,
    error: Option<String>,
    started: bool,
) -> SpeechModel {
    match status {
        "ready" => SpeechModel::Ready,
        "downloading" => SpeechModel::Downloading(progress),
        _ if started => SpeechModel::Failed(
            error.unwrap_or_else(|| "Apple Speech couldn't download its language model.".into()),
        ),
        _ => SpeechModel::Start,
    }
}

/// Checks Apple Speech's model for [`apple_speech_locale`] and starts its download when nothing
/// is fetching it. Returns `None` once it's installed, else the download's progress.
pub async fn prepare_apple_speech(
    runtime: &desktop_runtime::RuntimeHandle,
    started: bool,
) -> desktop_runtime::Result<Option<Option<u8>>> {
    let locale = apple_speech_locale(runtime).await?.ok_or_else(|| {
        failure("Apple Speech can't transcribe the meeting language on this Mac.")
    })?;
    runtime
        .service(move |_| async move {
            tokio::task::spawn_blocking(move || {
                use anlg_transcribe_speechanalyzer as speech;
                let state = speech::model_download_state(&locale).map_err(failure)?;
                match speech_model(&state.status, state.progress_percent, state.error, started) {
                    SpeechModel::Ready => Ok(None),
                    SpeechModel::Downloading(progress) => Ok(Some(progress)),
                    SpeechModel::Start => {
                        speech::start_model_download(&locale).map_err(failure)?;
                        Ok(Some(None))
                    }
                    SpeechModel::Failed(error) => Err(failure(error)),
                }
            })
            .await
            .map_err(failure)?
        })?
        .receive()
        .await
}

/// The rows [`use_on_device`] writes, as they stand now. Fails when Anarlog's AI is turned
/// off, since the welcome note couldn't end in a summary.
async fn on_device_rows(
    runtime: &desktop_runtime::RuntimeHandle,
) -> desktop_runtime::Result<Vec<Option<String>>> {
    if intelligence_disabled(runtime).await? {
        return Err(failure("Anarlog's AI features are turned off."));
    }
    let rows = runtime
        .submit(|services| async move {
            services
                .executor
                .execute(
                    "SELECT id, value_json FROM app_settings WHERE id IN (?,?,?,?,?)".into(),
                    ON_DEVICE
                        .iter()
                        .map(|(key, _)| serde_json::json!(key))
                        .collect(),
                )
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    Ok(ON_DEVICE
        .iter()
        .map(|(key, _)| {
            rows.iter()
                .find(|row| row["id"] == *key)
                .and_then(|row| row["value_json"].as_str())
                .map(str::to_owned)
        })
        .collect())
}

/// Saves Apple Speech and Apple Intelligence as the transcription and language models, unless
/// `signed_in` reports an account once the rows are read: signing in applies the account's
/// models instead, and returns `false`. Each row is written only while it still holds what was
/// read and managed settings lock neither model, otherwise nothing is written and it fails, so
/// models a sign-in applied after the read, or managed ones, stand.
pub async fn use_on_device(
    runtime: &desktop_runtime::RuntimeHandle,
    signed_in: impl FnOnce() -> bool,
) -> desktop_runtime::Result<bool> {
    let read = on_device_rows(runtime).await?;
    if signed_in() {
        return Ok(false);
    }
    runtime
        .submit(move |services| async move {
            let statements = ON_DEVICE
                .into_iter()
                .zip(read)
                .map(|((key, value), read)| anlg_db_execute::TransactionStatement {
                    sql: "INSERT INTO app_settings (id,value_json,updated_at) SELECT ?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE (SELECT value_json FROM app_settings WHERE id=?1) IS ?3 AND NOT EXISTS (SELECT 1 FROM managed_app_settings WHERE id IN (SELECT value FROM json_each(?4))) ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at".into(),
                    params: vec![
                        serde_json::json!(key),
                        serde_json::json!(serde_json::json!(value).to_string()),
                        serde_json::json!(read),
                        serde_json::json!(serde_json::json!(AI_KEYS).to_string()),
                    ],
                    expected_rows_affected: Some(1),
                })
                .collect();
            services
                .executor
                .execute_transaction(statements)
                .await
                .map_err(failure)?;
            Ok(true)
        })?
        .receive()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_started_apple_speech_download_that_comes_back_idle_failed() {
        assert_eq!(speech_model("idle", None, None, false), SpeechModel::Start);
        assert_eq!(
            speech_model("downloading", Some(40), None, true),
            SpeechModel::Downloading(Some(40))
        );
        assert_eq!(
            speech_model(
                "idle",
                None,
                Some("The network connection was lost.".into()),
                true
            ),
            SpeechModel::Failed("The network connection was lost.".into())
        );
        assert_eq!(speech_model("ready", None, None, true), SpeechModel::Ready);
    }

    #[test]
    fn fresh_profiles_need_onboarding_until_it_is_finished() {
        assert!(needed(None));
        assert!(needed(Some(&serde_json::json!(true))));
        assert!(!needed(Some(&serde_json::json!(false))));
    }

    #[test]
    fn only_macos_asks_for_permissions_and_later_steps_stay_hidden() {
        assert_eq!(steps(true)[0], Step::Permissions);
        assert_eq!(steps(false)[0], Step::Login);
        assert_eq!(section(steps(false), Step::Permissions, Step::Login), None);
        assert_eq!(next(steps(true), Step::Final), None);
        let steps = steps(true);
        assert_eq!(
            section(steps, Step::Permissions, Step::Calendar),
            Some(Section::Completed)
        );
        assert_eq!(
            section(steps, Step::Final, Step::Calendar),
            Some(Section::Upcoming)
        );
    }

    #[test]
    fn denied_macos_audio_opens_settings_but_first_requests_prompt() {
        assert_eq!(
            permission_action(Permission::Microphone, Access::NeverRequested, true),
            PermissionAction::Request
        );
        assert_eq!(
            permission_action(Permission::SystemAudio, Access::Denied, true),
            PermissionAction::OpenSettings
        );
        assert_eq!(
            permission_action(Permission::Accessibility, Access::Denied, true),
            PermissionAction::Request
        );
        assert_eq!(
            permission_action(Permission::Microphone, Access::Denied, false),
            PermissionAction::Request
        );
    }

    #[test]
    fn permissions_continue_only_when_every_grant_is_authorized() {
        use Access::*;
        assert!(permissions_complete(Authorized, Authorized, Authorized));
        assert!(!permissions_complete(Authorized, Denied, Authorized));
        assert!(!permissions_complete(
            Authorized,
            Authorized,
            NeverRequested
        ));
    }

    #[test]
    fn trial_decision_offers_work_email_switch_only_for_new_personal_email_accounts() {
        let free = Billing {
            paid: false,
            trialing: false,
        };
        let personal = TrialEligibility {
            can_start_trial: true,
            offer: Some(TrialOffer::PersonalEmail),
            trial_days: Some(PRO_TRIAL_DAYS),
        };
        let work = TrialEligibility {
            can_start_trial: true,
            offer: Some(TrialOffer::WorkEmail),
            trial_days: Some(WORK_EMAIL_TRIAL_DAYS),
        };
        let referral = TrialEligibility {
            can_start_trial: true,
            offer: Some(TrialOffer::Referral),
            trial_days: Some(REFERRAL_TRIAL_DAYS),
        };
        let ineligible = TrialEligibility::default();
        let email: Option<Arc<str>> = Some("alex@gmail.com".into());

        // New personal-email account sees the switch choice and waits for user input.
        let choose = trial_decision(free, personal, true, false, email.clone());
        assert_eq!(
            choose,
            TrialPhase::Choose {
                email: email.clone()
            }
        );
        assert_eq!(choose.continue_after_ms(), None);

        // Keeping the personal trial proceeds immediately to starting.
        assert_eq!(
            trial_decision(free, personal, true, true, email.clone()),
            TrialPhase::Starting
        );
        // Older personal-email accounts (>30 min) start directly without offering a switch.
        assert_eq!(
            trial_decision(free, personal, false, false, email.clone()),
            TrialPhase::Starting
        );
        // Work-email and referral accounts already get 30 days and start directly.
        assert_eq!(
            trial_decision(free, work, true, false, Some("alex@acme.com".into())),
            TrialPhase::Starting
        );
        assert_eq!(
            trial_decision(free, referral, true, false, email.clone()),
            TrialPhase::Starting
        );
        // Ineligible, already paid, and already trialing states skip starting.
        assert_eq!(
            trial_decision(free, ineligible, true, false, email.clone()),
            TrialPhase::NotEligible
        );
        assert_eq!(
            trial_decision(
                Billing {
                    paid: true,
                    trialing: false
                },
                personal,
                true,
                false,
                email.clone(),
            ),
            TrialPhase::AlreadyPaid
        );
        assert_eq!(
            trial_decision(
                Billing {
                    paid: true,
                    trialing: true
                },
                personal,
                true,
                false,
                email,
            ),
            TrialPhase::AlreadyTrialing
        );
        assert_eq!(TrialPhase::Starting.continue_after_ms(), None);
    }

    #[test]
    fn trial_offer_parsing_and_switchable_window_match_shipping_policy() {
        let personal = parse_trial_eligibility(&serde_json::json!({
            "canStartTrial": true,
            "reason": "eligible",
            "offer": "personal_email"
        }));
        assert_eq!(
            personal,
            TrialEligibility {
                can_start_trial: true,
                offer: Some(TrialOffer::PersonalEmail),
                trial_days: Some(7),
            }
        );
        let work_start = parse_trial_start(&serde_json::json!({
            "started": true,
            "reason": "started",
            "offer": "work_email"
        }));
        assert_eq!(
            work_start,
            Some(TrialStartOutcome::Started {
                offer: Some(TrialOffer::WorkEmail),
                trial_days: Some(30),
            })
        );
        assert_eq!(
            parse_trial_start(&serde_json::json!({
                "started": false,
                "reason": "not_eligible"
            })),
            Some(TrialStartOutcome::NotEligible)
        );

        let created = "2026-10-14T00:00:00Z";
        let at_20m = chrono::DateTime::parse_from_rfc3339("2026-10-14T00:20:00Z")
            .unwrap()
            .timestamp_millis();
        let at_31m = chrono::DateTime::parse_from_rfc3339("2026-10-14T00:31:00Z")
            .unwrap()
            .timestamp_millis();
        assert!(is_switchable_at(Some(created), at_20m));
        assert!(!is_switchable_at(Some(created), at_31m));
        assert!(!is_switchable_at(None, at_20m));
    }

    #[test]
    fn signed_out_calendar_connect_goes_to_sign_in_and_open_flows_are_not_repeated() {
        assert_eq!(connect_action(false, true), ConnectAction::SignIn);
        assert_eq!(connect_action(true, true), ConnectAction::Ignore);
        assert_eq!(connect_action(true, false), ConnectAction::Connect);
    }
}

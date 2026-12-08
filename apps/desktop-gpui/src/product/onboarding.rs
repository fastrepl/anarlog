//! First-run onboarding, ported from `apps/desktop/src/onboarding`: the step order, which
//! sections show, and the decisions each step makes. `view` renders it and `bgm` plays its
//! background music.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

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

#[cfg(test)]
mod tests {
    use super::*;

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

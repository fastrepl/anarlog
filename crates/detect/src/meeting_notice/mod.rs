use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use anlg_audio::meeting::{CaptureAuthority, CaptureIdentity, NoticeOutcome};
use tokio_util::sync::CancellationToken;

use crate::{
    MeetingChatSendResult, MeetingPlatform,
    meeting_chat::{NativeMeetingApp, Outcome},
};

pub const MEETING_DISCLOSURE_MESSAGE: &str =
    "I'm using Anarlog to record and transcribe this meeting. https://anarlog.so";

pub const MEETING_DISCLOSURE_MESSAGE_VERSION: &str = "anarlog-disclosure-v1";

pub const DISCOVERY_ATTEMPTS: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticeTarget {
    pub app: NativeMeetingApp,
    pub pid: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostResult {
    Posted(Outcome),
    Refused(&'static str),
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveredPost {
    pub result: PostResult,
    pub platform: &'static str,
}

impl DiscoveredPost {
    pub fn of(sent: &MeetingChatSendResult) -> Self {
        let outcome = if sent.sent {
            Outcome::Sent
        } else if sent.may_have_sent() {
            Outcome::Unconfirmed
        } else if sent.app.is_none() {
            Outcome::NoCall
        } else {
            Outcome::ChatUnavailable
        };
        let platform = match sent.platform {
            MeetingPlatform::Zoom => "zoom",
            MeetingPlatform::GoogleMeet => "google_meet",
            MeetingPlatform::MicrosoftTeams => "teams",
            MeetingPlatform::Slack => "slack_huddle",
            MeetingPlatform::Webex => "webex",
            MeetingPlatform::Discord | MeetingPlatform::Unknown => "unknown",
        };
        Self {
            result: PostResult::Posted(outcome),
            platform,
        }
    }

    fn cancelled(platform: &'static str) -> Self {
        Self {
            result: PostResult::Posted(Outcome::Cancelled),
            platform,
        }
    }

    fn retryable(&self) -> bool {
        matches!(
            self.result,
            PostResult::Posted(outcome) if !outcome.may_have_sent() && outcome != Outcome::Cancelled
        )
    }
}

pub type StillWanted = Box<dyn Fn() -> bool + Send + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    Sent,
    Unconfirmed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub platform: &'static str,
    pub message: String,
    pub delivery: &'static str,
    pub reason: &'static str,
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeReport {
    pub capture: CaptureIdentity,
    pub outcome: NoticeOutcome,
    pub reason: &'static str,
}

pub trait NoticeHost: Send + Sync + 'static {
    fn enabled(&self) -> bool;
    fn message(&self) -> String;
    fn now_ms(&self) -> i64;
    fn settle(&self) -> impl Future<Output = ()> + Send;
    fn post(
        &self,
        target: NoticeTarget,
        message: String,
        cancel: CancellationToken,
    ) -> impl Future<Output = PostResult> + Send;
    fn post_discovered(
        &self,
        message: String,
        wanted: StillWanted,
    ) -> impl Future<Output = DiscoveredPost> + Send;
    fn retry_wait(&self) -> impl Future<Output = ()> + Send;
}

pub trait NoticeStore: Send + Sync + 'static {
    fn claim(
        &self,
        capture: &CaptureIdentity,
        now_ms: i64,
    ) -> impl Future<Output = Result<bool, String>> + Send;
    fn settle(
        &self,
        capture: &CaptureIdentity,
        settlement: Settlement,
        now_ms: i64,
    ) -> impl Future<Output = Result<bool, String>> + Send;
    fn release(
        &self,
        capture: &CaptureIdentity,
    ) -> impl Future<Output = Result<bool, String>> + Send;
    fn record(
        &self,
        capture: &CaptureIdentity,
        delivery: Delivery,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

impl NoticeStore for sqlx::SqlitePool {
    async fn claim(&self, capture: &CaptureIdentity, now_ms: i64) -> Result<bool, String> {
        anlg_db_app::claim_meeting_notice(
            self,
            &capture.account_id,
            &capture.session_id,
            &capture.capture_id,
            now_ms,
        )
        .await
        .map_err(|error| error.to_string())
    }

    async fn settle(
        &self,
        capture: &CaptureIdentity,
        settlement: Settlement,
        now_ms: i64,
    ) -> Result<bool, String> {
        let settlement = match settlement {
            Settlement::Sent => anlg_db_app::MeetingNoticeSettlement::Sent,
            Settlement::Unconfirmed => anlg_db_app::MeetingNoticeSettlement::Unconfirmed,
        };
        anlg_db_app::settle_meeting_notice(
            self,
            &capture.account_id,
            &capture.session_id,
            &capture.capture_id,
            settlement,
            now_ms,
        )
        .await
        .map_err(|error| error.to_string())
    }

    async fn release(&self, capture: &CaptureIdentity) -> Result<bool, String> {
        anlg_db_app::release_meeting_notice(
            self,
            &capture.account_id,
            &capture.session_id,
            &capture.capture_id,
        )
        .await
        .map_err(|error| error.to_string())
    }

    async fn record(&self, capture: &CaptureIdentity, delivery: Delivery) -> Result<(), String> {
        anlg_db_app::insert_disclosure_delivery(
            self,
            &anlg_db_app::DisclosureDelivery {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: capture.session_id.clone(),
                capture_id: capture.capture_id.clone(),
                attempted_at_ms: delivery.at_ms,
                platform: delivery.platform.to_string(),
                message_version: MEETING_DISCLOSURE_MESSAGE_VERSION.to_string(),
                message: delivery.message,
                delivery: delivery.delivery.to_string(),
                reason: delivery.reason.to_string(),
            },
        )
        .await
        .map_err(|error| error.to_string())
    }
}

enum Target {
    Call(NoticeTarget),
    Discovered,
}

pub struct NoticeDispatcher<H, S> {
    host: H,
    store: S,
    runs: Mutex<HashMap<String, CancellationToken>>,
}

impl<H: NoticeHost, S: NoticeStore> NoticeDispatcher<H, S> {
    pub fn new(host: H, store: S) -> Self {
        Self {
            host,
            store,
            runs: Mutex::default(),
        }
    }

    pub fn start(
        self: &Arc<Self>,
        capture: CaptureIdentity,
        authority: Arc<dyn CaptureAuthority>,
    ) -> Option<impl Future<Output = Option<NoticeReport>> + Send + 'static> {
        let cancel = CancellationToken::new();
        {
            let mut runs = lock(&self.runs);
            if runs.contains_key(&capture.capture_id) {
                return None;
            }
            runs.insert(capture.capture_id.clone(), cancel.clone());
        }
        let this = Arc::clone(self);
        Some(async move {
            let report = this.run(&capture, &authority, &cancel).await;
            lock(&this.runs).remove(&capture.capture_id);
            report
        })
    }

    pub fn cancel(&self, capture: &CaptureIdentity) {
        if let Some(cancel) = lock(&self.runs).get(&capture.capture_id) {
            cancel.cancel();
        }
    }

    async fn run(
        &self,
        capture: &CaptureIdentity,
        authority: &Arc<dyn CaptureAuthority>,
        cancel: &CancellationToken,
    ) -> Option<NoticeReport> {
        if !self.host.enabled() || capture.account_id.trim().is_empty() {
            return None;
        }
        tokio::select! {
            _ = cancel.cancelled() => return None,
            _ = self.host.settle() => {}
        }
        let live = || !cancel.is_cancelled() && authority.is_current(capture);
        if !live() || authority.extension_handles_actions(capture) || !self.host.enabled() {
            return None;
        }
        let message = self.host.message();
        let target = match authority.confirmed_call(capture) {
            Some(call) => match NativeMeetingApp::from_bundle_id(&call.bundle_id) {
                Some(app) => Target::Call(NoticeTarget { app, pid: call.pid }),
                None => {
                    let reason = "extension_required";
                    self.record(capture, "unknown", &message, "not_sent", reason)
                        .await;
                    return Some(report(capture, NoticeOutcome::NotSent, reason));
                }
            },
            None => Target::Discovered,
        };
        let claimed = match self.store.claim(capture, self.host.now_ms()).await {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::warn!(%error, "meeting_notice_claim_failed");
                return Some(report(capture, NoticeOutcome::NotSent, "claim_unavailable"));
            }
        };
        if !claimed {
            return None;
        }
        if !live() || authority.extension_handles_actions(capture) {
            self.release(capture).await;
            let platform = match &target {
                Target::Call(target) => platform_of(target.app),
                Target::Discovered => "unknown",
            };
            self.record(capture, platform, &message, "cancelled", "")
                .await;
            return Some(report(capture, NoticeOutcome::CancelledBeforeDispatch, ""));
        }
        let (result, platform) = match target {
            Target::Call(target) => (
                self.host
                    .post(target, message.clone(), cancel.clone())
                    .await,
                platform_of(target.app),
            ),
            Target::Discovered => {
                let post = self
                    .post_discovered(capture, authority, &message, cancel)
                    .await;
                (post.result, post.platform)
            }
        };
        let (outcome, delivery, reason) = classify(result);
        if outcome.may_have_sent() {
            let settlement = if outcome == NoticeOutcome::Sent {
                Settlement::Sent
            } else {
                Settlement::Unconfirmed
            };
            if let Err(error) = self
                .store
                .settle(capture, settlement, self.host.now_ms())
                .await
            {
                tracing::warn!(%error, "meeting_notice_settle_failed");
            }
        } else {
            self.release(capture).await;
        }
        self.record(capture, platform, &message, delivery, reason)
            .await;
        Some(report(capture, outcome, reason))
    }

    async fn post_discovered(
        &self,
        capture: &CaptureIdentity,
        authority: &Arc<dyn CaptureAuthority>,
        message: &str,
        cancel: &CancellationToken,
    ) -> DiscoveredPost {
        let mut attempts = 0;
        loop {
            let wanted: StillWanted = {
                let (capture, authority, cancel) =
                    (capture.clone(), authority.clone(), cancel.clone());
                Box::new(move || {
                    !cancel.is_cancelled()
                        && authority.is_current(&capture)
                        && !authority.extension_handles_actions(&capture)
                })
            };
            let post = self.host.post_discovered(message.to_string(), wanted).await;
            attempts += 1;
            if !post.retryable() || attempts >= DISCOVERY_ATTEMPTS {
                return post;
            }
            tokio::select! {
                _ = cancel.cancelled() => return DiscoveredPost::cancelled(post.platform),
                _ = self.host.retry_wait() => {}
            }
        }
    }

    pub async fn claim_for_extension(
        &self,
        capture: &CaptureIdentity,
        authority: &dyn CaptureAuthority,
    ) -> Option<String> {
        if !self.host.enabled()
            || capture.account_id.trim().is_empty()
            || !authority.is_current(capture)
        {
            return None;
        }
        match self.store.claim(capture, self.host.now_ms()).await {
            Ok(true) => {}
            Ok(false) => return None,
            Err(error) => {
                tracing::warn!(%error, "meeting_notice_claim_failed");
                return None;
            }
        }
        if !authority.is_current(capture) {
            self.release(capture).await;
            return None;
        }
        Some(self.host.message())
    }

    pub async fn settle_for_extension(
        &self,
        capture: &CaptureIdentity,
        outcome: NoticeOutcome,
        reason: &'static str,
    ) {
        let delivery = match outcome {
            NoticeOutcome::Sent | NoticeOutcome::Unconfirmed => {
                let (settlement, delivery) = if outcome == NoticeOutcome::Sent {
                    (Settlement::Sent, "sent")
                } else {
                    (Settlement::Unconfirmed, "unconfirmed")
                };
                if let Err(error) = self
                    .store
                    .settle(capture, settlement, self.host.now_ms())
                    .await
                {
                    tracing::warn!(%error, "meeting_notice_settle_failed");
                }
                delivery
            }
            NoticeOutcome::NotSent => {
                self.release(capture).await;
                "not_sent"
            }
            NoticeOutcome::CancelledBeforeDispatch => {
                self.release(capture).await;
                "cancelled"
            }
        };
        let message = self.host.message();
        self.record(capture, "google_meet", &message, delivery, reason)
            .await;
    }

    async fn release(&self, capture: &CaptureIdentity) {
        if let Err(error) = self.store.release(capture).await {
            tracing::warn!(%error, "meeting_notice_release_failed");
        }
    }

    async fn record(
        &self,
        capture: &CaptureIdentity,
        platform: &'static str,
        message: &str,
        delivery: &'static str,
        reason: &'static str,
    ) {
        let delivery = Delivery {
            platform,
            message: message.to_string(),
            delivery,
            reason,
            at_ms: self.host.now_ms(),
        };
        if let Err(error) = self.store.record(capture, delivery).await {
            tracing::warn!(%error, "meeting_notice_evidence_failed");
        }
    }
}

fn classify(result: PostResult) -> (NoticeOutcome, &'static str, &'static str) {
    match result {
        PostResult::Posted(Outcome::Sent) => (NoticeOutcome::Sent, "sent", ""),
        PostResult::Posted(Outcome::Unconfirmed) => {
            (NoticeOutcome::Unconfirmed, "unconfirmed", "unconfirmed")
        }
        PostResult::Posted(Outcome::Cancelled) => {
            (NoticeOutcome::CancelledBeforeDispatch, "cancelled", "")
        }
        PostResult::Posted(outcome) => (NoticeOutcome::NotSent, "not_sent", outcome.as_str()),
        PostResult::Refused(reason) => (NoticeOutcome::NotSent, "not_sent", reason),
        PostResult::Lost => (NoticeOutcome::Unconfirmed, "unconfirmed", "no_answer"),
    }
}

fn platform_of(app: NativeMeetingApp) -> &'static str {
    match app {
        NativeMeetingApp::Zoom => "zoom",
        NativeMeetingApp::Teams => "teams",
        NativeMeetingApp::Webex => "webex",
        NativeMeetingApp::Slack => "slack_huddle",
    }
}

fn report(capture: &CaptureIdentity, outcome: NoticeOutcome, reason: &'static str) -> NoticeReport {
    NoticeReport {
        capture: capture.clone(),
        outcome,
        reason,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;

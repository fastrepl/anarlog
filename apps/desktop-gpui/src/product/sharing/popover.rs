//! Shipping's note share popover: `SessionShareButton` (`session-sharing/index.tsx`) with its
//! draft panel, signed-out gate, Pro upsell and management panel, the invite form, general
//! access select and copy-link split button.

use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError, SessionId};
use gpui::{
    Animation, AnimationExt, AnyElement, App, Bounds, ClickEvent, Context, Div, Entity,
    EventEmitter, FocusHandle, FontWeight, Hsla, Pixels, Render, SharedString, Stateful,
    Subscription, Task, Transformation, Window, anchored, canvas, deferred, div, percentage,
    prelude::*, px, svg,
};
use serde_json::{Value, json};

use super::{
    SharingCloud,
    attachments::{SessionShareAttachment, match_shared_attachments_to_local},
    model::{
        AccessEntry, Capability, EntryKind, GeneralAccess, Invite, ManagedShare, Recipient,
        ShareAttachmentItem, ShareCommand as PopoverShareCommand, ShareWorkspace,
        default_general_access, is_invite_email, managed, recap_invitees, remember,
        share_audio_item,
    },
};
use crate::i18n;
use crate::ui::a11y::Accessible;
use crate::{
    contracts::ProductRoute,
    product::{
        account,
        cloud::{
            EMAIL_QUOTA_EXCEEDED, RECAP_INVITE_FAILED, RECAP_RECIPIENT_NOT_INVITED, ShareCommand,
            shared_attachments::{load_published_session_audio_id, load_session_share_attachments},
            shared_view::{SharedNoteAttachment, parse_attachments},
        },
        services::Scope,
        settings::{self, Setting},
    },
    ui::{
        input::{InputEvent, TextInput},
        theme::{Theme, radius, theme},
    },
    workspace::contacts::avatar::facehash,
};

const PARTICIPANTS_SQL: &str = "SELECT COALESCE(NULLIF(h.name, ''), p.display_name) AS name,
      COALESCE(NULLIF(h.email, ''), p.email) AS email
    FROM session_participants p LEFT JOIN humans h ON h.id = p.human_id AND h.deleted_at IS NULL
    WHERE p.session_id = ? AND p.source <> 'excluded' AND p.deleted_at IS NULL
    ORDER BY name, email, p.id LIMIT 256";
const HUMANS_SQL: &str = "SELECT name, email FROM humans
    WHERE deleted_at IS NULL AND email <> '' ORDER BY name COLLATE NOCASE, id LIMIT 2000";
const WORKSPACES_SQL: &str = "SELECT w.id, w.name FROM workspaces w
    JOIN workspace_memberships m ON m.workspace_id = w.id AND m.user_id = ? AND m.deleted_at IS NULL
    WHERE w.kind = 'shared' AND w.deleted_at IS NULL
    ORDER BY w.name COLLATE NOCASE, w.id";
const RECAP_FOOTER: &str = "share_recap_footer";
static DEFAULT_ACCESS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT COALESCE(
      (SELECT value_json FROM app_settings WHERE id = 'default_meeting_share_access'),
      (SELECT value_json FROM synced_preferences WHERE id = 'default_meeting_share_access' AND {})
    ) AS value_json",
        crate::product::settings::OWN_SYNCED_PREFERENCES
    )
});

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Invite,
    Email,
}

#[derive(Clone, PartialEq, Eq)]
enum Menu {
    Access,
    More,
    Entry(Arc<str>),
}

#[derive(Clone, PartialEq, Eq)]
enum Pending {
    Invite,
    Email,
    CopyLink,
    Access,
    Entry(Arc<str>),
    Attachment(Arc<str>),
    SignIn,
    OpenWeb,
    KeepDesktop,
}

pub enum SharePopoverEvent {
    Dismiss,
    Open(ProductRoute),
}

#[derive(Default)]
struct Areas {
    trigger: Option<Bounds<Pixels>>,
    panel: Option<Bounds<Pixels>>,
    menu: Option<Bounds<Pixels>>,
}

pub struct SharePopover {
    session: SessionId,
    runtime: RuntimeHandle,
    query: Entity<TextInput>,
    email_query: Entity<TextInput>,
    invite: Invite,
    email: Invite,
    humans: Arc<[Recipient]>,
    workspaces: Arc<[ShareWorkspace]>,
    local_attachments: Arc<[SessionShareAttachment]>,
    shared_attachments: Arc<[SharedNoteAttachment]>,
    published_audio_id: Option<Arc<str>>,
    default_access: Arc<str>,
    mode: Mode,
    menu: Option<Menu>,
    pending: Option<Pending>,
    /// The cloud read of this note's share is in flight.
    loading: bool,
    load_failed: bool,
    error: Option<SharedString>,
    /// The access the user just picked, shown until the refreshed share confirms it.
    optimistic: Option<GeneralAccess>,
    /// The recap selection last looked up; `None` asks again.
    recap_lookup: Option<Vec<String>>,
    /// The part of a looked-up selection a recap reaches without an invitation. `None` until an
    /// answer lands, or when the API doesn't say, so nobody is named as getting access.
    recap_recipients: Option<Arc<[String]>>,
    /// The answer for `recap_lookup` has landed; Send waits for it so the line under the picker
    /// names everyone Send invites.
    recap_answered: bool,
    /// The lookup failed; Send waits until Try again gets an answer.
    recap_failed: bool,
    /// Counts lookups and resets, so only the latest lookup's answer is kept.
    recap_generation: u64,
    /// The stored `share_recap_footer` preference behind the footer switch, once read. Send
    /// waits for it, so a recap never carries a footer the sender turned off.
    recap_footer: Option<Setting>,
    recap_footer_saving: bool,
    _recap_footer_watch: Task<()>,
    paywall_viewed: bool,
    areas: Areas,
    focus: FocusHandle,
    cancel: CancellationToken,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SharePopoverEvent> for SharePopover {}

impl SharePopover {
    pub fn new(
        session: SessionId,
        runtime: RuntimeHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| TextInput::new(i18n::t("Email or name", cx), cx).inline());
        let email_query = cx.new(|cx| TextInput::new(i18n::t("Email or name", cx), cx).inline());
        let subscriptions = vec![
            cx.subscribe(&query, |this, _, event, cx| match event {
                InputEvent::Submitted => {
                    let typed = this.query.read(cx).buffer.text.clone();
                    if this.invite.commit(&typed) {
                        this.query.update(cx, |q, cx| q.set_text(String::new(), cx));
                    }
                    cx.notify();
                }
                _ => cx.notify(),
            }),
            cx.subscribe(&email_query, |this, _, event, cx| match event {
                InputEvent::Submitted => {
                    let typed = this.email_query.read(cx).buffer.text.clone();
                    if this.email.commit(&typed) {
                        this.email_query
                            .update(cx, |q, cx| q.set_text(String::new(), cx));
                    }
                    cx.notify();
                }
                _ => cx.notify(),
            }),
            cx.observe_global::<i18n::LocaleState>(|this, cx| {
                let placeholder = i18n::t("Email or name", cx);
                this.query.update(cx, |q, _| q.set_placeholder(placeholder));
                this.email_query
                    .update(cx, |q, _| q.set_placeholder(placeholder));
                cx.notify();
            }),
            cx.observe_global::<account::Account>(|this, cx| {
                this.load(cx);
                cx.notify();
            }),
        ];
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let recap_footer_watch = Self::watch_recap_footer(runtime.clone(), cx);
        let mut this = Self {
            session,
            runtime,
            query,
            email_query,
            invite: Invite::default(),
            email: Invite::default(),
            humans: Arc::from([]),
            workspaces: Arc::from([]),
            local_attachments: Arc::from([]),
            shared_attachments: Arc::from([]),
            published_audio_id: None,
            default_access: "me".into(),
            mode: Mode::Invite,
            menu: None,
            pending: None,
            loading: false,
            load_failed: false,
            error: None,
            optimistic: None,
            recap_lookup: None,
            recap_recipients: None,
            recap_answered: false,
            recap_failed: false,
            recap_generation: 0,
            recap_footer: None,
            recap_footer_saving: false,
            _recap_footer_watch: recap_footer_watch,
            paywall_viewed: false,
            areas: Areas::default(),
            focus,
            cancel: CancellationToken::new(),
            _subscriptions: subscriptions,
        };
        this.load(cx);
        this
    }

    /// Reads the note's people and the account's shared workspaces from the library, then
    /// the share itself from the cloud.
    fn load(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        self.forget_recap_lookup();
        let account = account::current(cx);
        let user = account.user.as_ref().map(|user| user.id.clone());
        let owner = account
            .user
            .as_ref()
            .and_then(|user| user.email.clone())
            .map(|email| email.to_string())
            .unwrap_or_default();
        let session = self.session.clone();
        let local = self
            .runtime
            .read(self.cancel.clone(), move |services| async move {
                let run = |sql: &'static str, params: Vec<Value>| {
                    let executor = services.executor.clone();
                    async move {
                        executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    }
                };
                let people = |rows: Vec<Value>| -> Vec<Recipient> {
                    rows.iter()
                        .map(|row| Recipient {
                            email: row["email"].as_str().unwrap_or_default().into(),
                            name: row["name"].as_str().unwrap_or_default().into(),
                        })
                        .collect()
                };
                let participants = people(run(PARTICIPANTS_SQL, vec![json!(session.0)]).await?);
                let humans = people(run(HUMANS_SQL, Vec::new()).await?);
                let workspaces = match user.as_ref() {
                    Some(user) => run(WORKSPACES_SQL, vec![json!(user)])
                        .await?
                        .iter()
                        .map(|row| ShareWorkspace {
                            id: row["id"].as_str().unwrap_or_default().into(),
                            name: row["name"].as_str().unwrap_or_default().into(),
                        })
                        .collect(),
                    None => Vec::new(),
                };
                let local_attachments =
                    load_session_share_attachments(services.db.pool(), session.0.as_ref())
                        .await
                        .unwrap_or_default();
                let shared_attachments = match user.as_ref() {
                    Some(user) => {
                        let cached_json: Option<String> = sqlx::query_scalar(
                            "SELECT attachments_json FROM shared_session_cache
                             WHERE viewer_user_id = ? AND session_id = ? AND manage_access = 1
                             LIMIT 1",
                        )
                        .bind(user.as_ref())
                        .bind(session.0.as_ref())
                        .fetch_optional(services.db.pool())
                        .await
                        .ok()
                        .flatten();
                        cached_json
                            .and_then(|raw| parse_attachments(&Value::String(raw)).ok())
                            .unwrap_or_default()
                    }
                    None => Vec::new(),
                };
                let published_audio_id = load_published_session_audio_id(
                    services.db.pool(),
                    user.as_deref(),
                    session.0.as_ref(),
                    &local_attachments,
                    &shared_attachments,
                )
                .await
                .ok()
                .flatten();
                let access = run(&DEFAULT_ACCESS_SQL, Vec::new())
                    .await?
                    .first()
                    .and_then(|row| row["value_json"].as_str())
                    .and_then(|value| serde_json::from_str::<String>(value).ok())
                    .unwrap_or_else(|| "me".into());
                Ok((
                    participants,
                    humans,
                    workspaces,
                    local_attachments,
                    shared_attachments,
                    published_audio_id,
                    access,
                ))
            });
        let cloud = cx
            .try_global::<SharingCloud>()
            .map(|cloud| cloud.0.clone())
            .filter(|_| account.signed_in());
        let scope = Scope {
            account_id: account.user.as_ref().map(|user| user.id.clone()),
            session_id: Some(self.session.clone()),
            ..Scope::default()
        };
        self.loading = cloud.is_some();
        self.load_failed = false;
        let cancel = self.cancel.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(reply) = local
                && let Ok((
                    participants,
                    humans,
                    workspaces,
                    local_attachments,
                    shared_attachments,
                    published_audio_id,
                    access,
                )) = reply.receive().await
            {
                let _ = this.update(cx, |this, cx| {
                    let signed_in = !owner.is_empty() || account.signed_in();
                    let workspaces: Arc<[ShareWorkspace]> = if signed_in {
                        workspaces.into()
                    } else {
                        Arc::from([])
                    };
                    for invite in [&mut this.invite, &mut this.email] {
                        invite.participants = participants.clone();
                        invite.excluded = vec![owner.clone()];
                    }
                    this.humans = humans.into();
                    this.workspaces = workspaces;
                    this.local_attachments = local_attachments.into();
                    this.shared_attachments = shared_attachments.into();
                    this.published_audio_id = published_audio_id.map(Arc::from);
                    this.default_access = access.into();
                    this.exclude_invited(cx);
                    cx.notify();
                });
            }
            let Some(cloud) = cloud else {
                return;
            };
            let result = cloud.share_overview(scope).await;
            if cancel.is_cancelled() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(share) => remember(this.session.clone(), share, cx),
                    Err(_) => this.load_failed = true,
                }
                this.exclude_invited(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// People who already have access are not suggested again.
    fn exclude_invited(&mut self, cx: &App) {
        let owner = account::current(cx)
            .user
            .and_then(|user| user.email)
            .map(|email| email.to_string())
            .unwrap_or_default();
        let mut excluded = vec![owner];
        if let Some(share) = managed(&self.session, cx) {
            excluded.extend(
                share
                    .access
                    .iter()
                    .filter_map(|entry| entry.email.as_ref().map(|email| email.to_string())),
            );
        }
        self.invite.excluded = excluded;
    }

    /// Asks which of the recap's chips can already open the note. Only the latest lookup's
    /// answer is kept.
    fn look_up_recap_recipients(&mut self, selected: Vec<String>, cx: &mut Context<Self>) {
        self.recap_lookup = Some(selected.clone());
        self.recap_answered = false;
        self.recap_failed = false;
        self.recap_generation += 1;
        let generation = self.recap_generation;
        let account = account::current(cx);
        let Some(cloud) = cx
            .try_global::<SharingCloud>()
            .map(|cloud| cloud.0.clone())
            .filter(|_| account.signed_in())
        else {
            self.recap_recipients = None;
            self.recap_answered = true;
            return;
        };
        let scope = Scope {
            account_id: account.user.map(|user| user.id),
            session_id: Some(self.session.clone()),
            ..Scope::default()
        };
        let cancel = self.cancel.clone();
        cx.spawn(async move |this, cx| {
            let result = cloud.recap_recipients(scope, selected).await;
            if cancel.is_cancelled() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.recap_generation != generation {
                    return;
                }
                match result {
                    Ok(recipients) => {
                        this.recap_recipients = recipients.map(Arc::from);
                        this.recap_answered = true;
                    }
                    Err(_) => this.recap_failed = true,
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Follows the stored recap footer preference, which another device can change. Like the
    /// app lock's watch, any read error drops the subscription and a fresh one reads again.
    fn watch_recap_footer(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Task<()> {
        const RETRY: Duration = Duration::from_millis(500);
        const MAX_RETRY: Duration = Duration::from_secs(10);
        cx.spawn(async move |this, cx| {
            let mut pause = RETRY;
            while crate::runtime_bridge::ready(&runtime).await {
                match async { settings::watch(&runtime)?.receive().await }.await {
                    Ok(mut watch) => {
                        loop {
                            // Read the snapshot first, so the error behind its bump is already
                            // queued, and never apply a failed read's rows.
                            let snapshot = watch.snapshots.borrow_and_update().clone();
                            if let Some(error) = watch
                                .terminal_error()
                                .or_else(|| watch.errors.try_recv().ok())
                            {
                                tracing::warn!(%error, "the recap footer setting is unavailable");
                                break;
                            }
                            if snapshot.sequence > 0 {
                                pause = RETRY;
                                let setting = settings::decode(&snapshot.rows)
                                    .inspect_err(|error| {
                                        tracing::warn!(%error, "the recap footer setting is unavailable")
                                    })
                                    .ok()
                                    .and_then(|mut snapshot| snapshot.remove(RECAP_FOOTER));
                                let applied = this.update(cx, |this, cx| {
                                    if setting.is_some() {
                                        this.recap_footer = setting;
                                        cx.notify();
                                    }
                                });
                                if applied.is_err() {
                                    let _ = watch.unsubscribe().await;
                                    return;
                                }
                            }
                            if watch.snapshots.changed().await.is_err() {
                                break;
                            }
                        }
                        let _ = watch.unsubscribe().await;
                    }
                    Err(error) => tracing::warn!(%error, "the recap footer setting is unavailable"),
                }
                cx.background_executor().timer(pause).await;
                pause = (pause * 2).min(MAX_RETRY);
            }
        })
    }

    fn toggle_recap_footer(&mut self, cx: &mut Context<Self>) {
        let Some(base) = self.recap_footer.clone() else {
            return;
        };
        let footer = !base.value.as_bool().unwrap_or(true);
        let reply = settings::save(
            &self.runtime,
            RECAP_FOOTER.into(),
            base.clone(),
            json!(footer),
        );
        self.recap_footer_saving = true;
        cx.spawn(async move |this, cx| {
            let saved = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.recap_footer_saving = false;
                match saved {
                    // A read the watch applied meanwhile holds this save or a newer change.
                    Ok(setting) if this.recap_footer.as_ref() == Some(&base) => {
                        this.recap_footer = Some(setting)
                    }
                    Ok(_) => {}
                    Err(_) => {
                        this.error = Some(i18n::t_shared("Could not update this setting.", cx))
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Drops the recap lookup and any answer still on its way, so the picker asks again.
    fn forget_recap_lookup(&mut self) {
        self.recap_lookup = None;
        self.recap_recipients = None;
        self.recap_generation += 1;
    }

    /// The trigger the popover hangs from; clicks on it toggle instead of dismissing.
    pub fn set_trigger(&mut self, bounds: Bounds<Pixels>) {
        self.areas.trigger = Some(bounds);
    }

    fn dismiss_if_outside(&mut self, position: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let areas = &self.areas;
        let inside = [areas.trigger, areas.panel, areas.menu]
            .into_iter()
            .flatten()
            .any(|bounds| bounds.contains(&position));
        if inside {
            return;
        }
        if self.menu.take().is_some() && areas.panel.is_some_and(|b| b.contains(&position)) {
            cx.notify();
            return;
        }
        cx.emit(SharePopoverEvent::Dismiss);
    }

    fn run(
        &mut self,
        pending: Pending,
        command: impl Into<PopoverShareCommand>,
        cx: &mut Context<Self>,
    ) {
        let command = command.into();
        let account = account::current(cx);
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            self.error = Some(i18n::t_shared(failure_message(&command), cx));
            cx.notify();
            return;
        };
        let scope = Scope {
            account_id: account.user.map(|user| user.id),
            session_id: Some(self.session.clone()),
            ..Scope::default()
        };
        self.pending = Some(pending);
        self.error = None;
        self.menu = None;
        let cancel = self.cancel.clone();
        cx.spawn(async move |this, cx| {
            match command.clone() {
                PopoverShareCommand::ToggleAttachment {
                    attachment_id,
                    included,
                } => {
                    let result = cloud
                        .toggle_shared_attachment(
                            scope.clone(),
                            attachment_id.to_string(),
                            included,
                            cancel.clone(),
                        )
                        .await;
                    if cancel.is_cancelled() {
                        return;
                    }
                    let refreshed = if result.is_ok()
                        || matches!(result, Err(desktop_runtime::ServiceError::Conflict))
                    {
                        Some(cloud.share_overview(scope).await)
                    } else {
                        None
                    };
                    if cancel.is_cancelled() {
                        return;
                    }
                    let _ = this.update(cx, |this, cx| {
                        this.pending = None;
                        match result {
                            Ok(published) => {
                                let local_to_shared = match_shared_attachments_to_local(
                                    &this.local_attachments,
                                    &published,
                                );
                                if let Some(audio) = this
                                    .local_attachments
                                    .iter()
                                    .find(|att| att.source_type == "session_audio")
                                {
                                    this.published_audio_id = local_to_shared
                                        .get(&audio.id)
                                        .map(|id| Arc::from(id.as_str()));
                                } else if this
                                    .published_audio_id
                                    .as_deref()
                                    .is_some_and(|id| !published.iter().any(|att| att.id == id))
                                {
                                    this.published_audio_id = None;
                                }
                                this.shared_attachments = published.into();
                                if let Some(Ok(share)) = refreshed {
                                    remember(this.session.clone(), share, cx);
                                }
                                this.exclude_invited(cx);
                            }
                            Err(error) => {
                                if matches!(error, desktop_runtime::ServiceError::Conflict)
                                    && let Some(Ok(share)) = refreshed
                                {
                                    remember(this.session.clone(), share, cx);
                                }
                                this.error = Some(i18n::t_shared(failure_message(&command), cx));
                            }
                        }
                        cx.notify();
                    });
                }
                PopoverShareCommand::Cloud(cloud_command) => {
                    let result = cloud.share_command(scope, cloud_command.clone()).await;
                    if cancel.is_cancelled() {
                        return;
                    }
                    let _ = this.update(cx, |this, cx| {
                        this.pending = None;
                        this.optimistic = None;
                        this.forget_recap_lookup();
                        match result {
                            Ok(refreshed) => {
                                if let ShareCommand::Invite(emails) = &cloud_command {
                                    for email in emails {
                                        this.invite.remove(email);
                                    }
                                    this.query.update(cx, |q, cx| q.set_text(String::new(), cx));
                                }
                                if let ShareCommand::EmailRecap {
                                    recipients: emails, ..
                                } = &cloud_command
                                {
                                    for email in emails {
                                        this.email.remove(email);
                                    }
                                    this.email_query
                                        .update(cx, |q, cx| q.set_text(String::new(), cx));
                                    let message = i18n::t_resolved(
                                        if emails.len() > 1 {
                                            "Meeting notes sent."
                                        } else {
                                            "Meeting note sent."
                                        },
                                        cx,
                                    );
                                    crate::application::toasts::show(
                                        crate::application::toasts::Toast::success(message.text)
                                            .locale(message.locale),
                                        cx,
                                    );
                                }
                                if let ShareCommand::Remove(entry) = &cloud_command
                                    && let Some(email) = &entry.email
                                {
                                    this.invite.restore(email);
                                }
                                // The command took effect; a failed read-back keeps the last known share.
                                if let Ok(share) = refreshed {
                                    remember(this.session.clone(), share, cx);
                                }
                                this.exclude_invited(cx);
                            }
                            Err(error) => {
                                let message = recap_failure(&error)
                                    .unwrap_or_else(|| failure_message(&command));
                                this.error = Some(i18n::t_shared(message, cx))
                            }
                        }
                        cx.notify();
                    });
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let Some(cloud) = cx.try_global::<SharingCloud>().map(|cloud| cloud.0.clone()) else {
            cx.emit(SharePopoverEvent::Open(ProductRoute::Account));
            return;
        };
        self.pending = Some(Pending::SignIn);
        cx.spawn(async move |this, cx| {
            let result = cloud.sign_in().await;
            let _ = this.update(cx, |this, cx| {
                this.pending = None;
                if result.is_err() {
                    this.error = Some(i18n::t_shared("Could not start sign-in.", cx));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn submit_invite(&mut self, cx: &mut Context<Self>) {
        let typed = self.query.read(cx).buffer.text.clone();
        let emails = self.invite.emails(&typed);
        if !self.invite.can_submit(&typed) {
            return;
        }
        self.invite.commit(&typed);
        self.run(Pending::Invite, ShareCommand::Invite(emails), cx);
    }

    /// Send with an address still in the field makes it a chip first, so the line under the
    /// picker names it before anything is sent; typed text never leaves the device.
    fn submit_email(&mut self, cx: &mut Context<Self>) {
        let typed = self.email_query.read(cx).buffer.text.clone();
        if !self.email.can_submit(&typed) {
            return;
        }
        if !typed.trim().is_empty() {
            self.email.commit(&typed);
            self.email_query
                .update(cx, |q, cx| q.set_text(String::new(), cx));
            cx.notify();
            return;
        }
        let Some(footer) = self.recap_footer.as_ref() else {
            return;
        };
        if self.recap_footer_saving {
            return;
        }
        let footer = footer.value.as_bool().unwrap_or(true);
        let recipients = self.email.emails("");
        self.run(
            Pending::Email,
            ShareCommand::EmailRecap { recipients, footer },
            cx,
        );
    }
}

/// A recap failure that says what to do next, shown instead of the generic one.
fn recap_failure(error: &ServiceError) -> Option<&'static str> {
    let ServiceError::Failed(message) = error else {
        return None;
    };
    [
        RECAP_INVITE_FAILED,
        RECAP_RECIPIENT_NOT_INVITED,
        EMAIL_QUOTA_EXCEEDED,
    ]
    .into_iter()
    .find(|known| *known == message.as_ref())
}

fn failure_message(command: &PopoverShareCommand) -> &'static str {
    match command {
        PopoverShareCommand::ToggleAttachment { .. } => "Could not update shared audio.",
        PopoverShareCommand::Cloud(ShareCommand::Invite(emails)) if emails.len() > 1 => {
            "Could not create these invitations."
        }
        PopoverShareCommand::Cloud(ShareCommand::Invite(_)) => "Could not create this invitation.",
        PopoverShareCommand::Cloud(ShareCommand::EmailRecap { .. }) => {
            "Could not email the meeting notes."
        }
        PopoverShareCommand::Cloud(ShareCommand::CopyLink) => "Could not copy the share link.",
        PopoverShareCommand::Cloud(ShareCommand::Access(_)) => "Could not update general access.",
        PopoverShareCommand::Cloud(ShareCommand::OpenWebCopy) => "Could not open the web copy.",
        PopoverShareCommand::Cloud(ShareCommand::KeepDesktop) => {
            "Could not publish the desktop edits. Check the latest web copy and try again."
        }
        PopoverShareCommand::Cloud(_) => "Could not update this person's access.",
    }
}

impl Render for SharePopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let account = account::current(cx);
        let share = managed(&self.session, cx).filter(|_| account.signed_in());
        let paid = account.is_paid(account::now());
        let entity = cx.entity();
        let show_upgrade = account.signed_in() && !paid && share.is_none() && !self.loading;
        if show_upgrade {
            if !self.paywall_viewed {
                self.paywall_viewed = true;
                crate::telemetry::track(
                    "paywall_viewed",
                    &[
                        ("entry_point", serde_json::json!("session_sharing")),
                        ("feature", serde_json::json!("sharing")),
                    ],
                );
            }
        } else {
            self.paywall_viewed = false;
        }
        let content = if show_upgrade {
            self.upgrade(colors, cx).into_any_element()
        } else {
            self.panel(share, !account.signed_in(), paid, &account, window, cx)
                .into_any_element()
        };
        let share_note = i18n::t_resolved("Share note", cx);
        div()
            .id("share-popover")
            .a11y_dialog_language(share_note.text, share_note.locale)
            .track_focus(&self.focus)
            .occlude()
            .text_color(colors.popover_foreground)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    if this.menu.take().is_none() {
                        cx.emit(SharePopoverEvent::Dismiss);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(track(entity.clone(), |areas, bounds| {
                areas.panel = Some(bounds)
            }))
            .child(
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        let entity = entity.clone();
                        window.on_mouse_event(move |event: &gpui::MouseDownEvent, phase, _, cx| {
                            if phase == gpui::DispatchPhase::Capture {
                                entity.update(cx, |this, cx| {
                                    this.dismiss_if_outside(event.position, cx)
                                });
                            }
                        });
                    },
                )
                .absolute()
                .size_0(),
            )
            .child(content)
    }
}

/// Records an element's bounds while it is laid out (place it as an absolute child).
fn track(entity: Entity<SharePopover>, slot: fn(&mut Areas, Bounds<Pixels>)) -> impl IntoElement {
    canvas(
        move |bounds, _, cx| entity.update(cx, |this, _| slot(&mut this.areas, bounds)),
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Hangs `popover` under its trigger, right-aligned 8px below it (`align="end" sideOffset={8}`).
/// Render it as the last child of the trigger, which must be `relative`.
pub fn anchor(popover: Entity<SharePopover>) -> impl IntoElement {
    let trigger = popover.clone();
    div()
        .absolute()
        .inset_0()
        .child(
            canvas(
                move |bounds, _, cx| trigger.update(cx, |this, _| this.set_trigger(bounds)),
                |_, _, _, _| {},
            )
            .size_full(),
        )
        .child(
            div().absolute().top_full().right_0().child(
                deferred(
                    anchored()
                        .anchor(gpui::Anchor::TopRight)
                        .snap_to_window_with_margin(px(8.))
                        .child(div().pt(px(8.)).child(popover)),
                )
                .with_priority(2),
            ),
        )
}

pub(super) fn spinner(id: impl Into<gpui::ElementId>, size: f32, color: Hsla) -> AnyElement {
    icon("sharing/LoaderCircleIcon.svg", size, color)
        .with_animation(
            id,
            Animation::new(Duration::from_secs(1)).repeat(),
            |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
        )
        .into_any_element()
}

pub(super) fn icon(path: &'static str, size: f32, color: Hsla) -> gpui::Svg {
    svg()
        .path(path)
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}

/// `PopoverContent variant="app"` wrapping an `AppFloatingPanel`.
pub(super) fn floating(width: f32, colors: Theme, window: &Window) -> (Div, Div) {
    let max = (f32::from(window.viewport_size().height) - 74.).min(530.);
    (
        div()
            .w(px(width))
            .p(px(2.))
            .rounded(radius::XL)
            .border_1()
            .border_color(colors.app_floating_border)
            .bg(colors.app_floating_chrome)
            .shadow_lg()
            .overflow_hidden(),
        div()
            .relative()
            .max_h(px(max))
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.app_floating_border)
            .bg(colors.app_floating_panel),
    )
}

/// The `Button` variants at `size="sm"`: 28px tall, 12px medium text, 8px gaps.
pub(super) fn button(
    id: impl Into<gpui::ElementId>,
    primary: bool,
    enabled: bool,
    colors: Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(28.))
        .px_3()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(radius::FULL)
        .text_xs()
        .line_height(px(16.))
        .font_weight(crate::ui::theme::MEDIUM)
        .map(|button| {
            if primary {
                button
                    .bg(colors.primary)
                    .text_color(colors.primary_foreground)
                    .shadow_xs()
                    .when(enabled, |b| b.hover(|s| s.bg(colors.primary.opacity(0.9))))
            } else {
                button
                    .border_1()
                    .border_color(colors.input)
                    .bg(colors.background)
                    .shadow_xs()
                    .when(enabled, |b| b.hover(|s| s.bg(colors.accent)))
            }
        })
        .when_else(enabled, |b| b.cursor_pointer(), |b| b.opacity(0.5))
}

fn small_label(text: impl Into<SharedString>, colors: Theme) -> Div {
    div()
        .px(px(6.))
        .text_size(px(10.))
        .line_height(px(15.))
        .font_weight(crate::ui::theme::MEDIUM)
        .text_color(colors.muted_foreground)
        .child(text.into())
}

/// A person row: avatar, name over a muted detail, then trailing content.
fn person_row(
    id: impl Into<gpui::ElementId>,
    label: &str,
    name: AnyElement,
    detail: Option<SharedString>,
    hover: bool,
    colors: Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .min_h(px(36.))
        .px(px(6.))
        .py_1()
        .flex()
        .items_center()
        .gap_2()
        .rounded(radius::MD)
        .when(hover, |row| row.hover(|s| s.bg(colors.accent.opacity(0.5))))
        .child(facehash(label, 24.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(name)
                .when_some(detail, |view, detail| {
                    view.child(
                        div()
                            .truncate()
                            .text_size(px(10.))
                            .line_height(px(15.))
                            .text_color(colors.muted_foreground)
                            .child(detail),
                    )
                }),
        )
}

fn name_line(text: impl Into<SharedString>) -> Div {
    div()
        .truncate()
        .text_xs()
        .line_height(px(16.))
        .font_weight(crate::ui::theme::MEDIUM)
        .child(text.into())
}

fn status(text: impl Into<SharedString>, colors: Theme) -> Div {
    div()
        .flex_shrink_0()
        .text_size(px(11.))
        .line_height(px(16.5))
        .text_color(colors.muted_foreground)
        .child(text.into())
}

/// A select's floating list (`SelectContent`): 18px corners, 4px padding.
pub(super) fn select_list(width: f32, colors: Theme) -> Div {
    div()
        .min_w(px(width.max(128.)))
        .p_1()
        .flex()
        .flex_col()
        .rounded(radius::LG)
        .border_1()
        .border_color(colors.border)
        .bg(colors.popover)
        .text_color(colors.popover_foreground)
        .shadow_md()
}

/// A `SelectItem`: 14px corners, the check at the right for the selected value.
pub(super) fn select_item(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    enabled: bool,
    color: Option<Hsla>,
    colors: Theme,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .a11y_menu_check(label.clone(), selected)
        .a11y_disabled(!enabled)
        .relative()
        .w_full()
        .py(px(6.))
        .pl_3()
        .pr_8()
        .flex()
        .items_center()
        .rounded(radius::FULL)
        .text_sm()
        .line_height(px(20.))
        .when_some(color, |item, color| item.text_color(color))
        .when_else(
            enabled,
            |item| item.cursor_pointer().hover(|s| s.bg(colors.accent)),
            |item| item.opacity(0.5),
        )
        .child(label)
        .when(selected, |item| {
            item.child(
                div()
                    .absolute()
                    .right_3()
                    .top_0()
                    .bottom_0()
                    .flex()
                    .items_center()
                    .child(icon(
                        "sharing/CheckIcon.svg",
                        16.,
                        colors.popover_foreground,
                    )),
            )
        })
}

fn separator(colors: Theme) -> Div {
    div().mx(px(-4.)).my_1().h(px(1.)).bg(colors.muted)
}

impl SharePopover {
    fn menu_layer(&self, menu: Div, align_end: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        div()
            .absolute()
            .top_full()
            .when(align_end, |view| view.right_0())
            .when(!align_end, |view| view.left_0())
            .child(
                deferred(
                    anchored()
                        .anchor(if align_end {
                            gpui::Anchor::TopRight
                        } else {
                            gpui::Anchor::TopLeft
                        })
                        .snap_to_window_with_margin(px(8.))
                        .child(
                            div()
                                .id("share-menu")
                                .relative()
                                .mt_1()
                                .occlude()
                                .child(menu)
                                .child(track(entity, |areas, bounds| areas.menu = Some(bounds))),
                        ),
                )
                .with_priority(3),
            )
    }

    fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = if self.menu.as_ref() == Some(&menu) {
            None
        } else {
            Some(menu)
        };
        if self.menu.is_none() {
            self.areas.menu = None;
        }
        cx.notify();
    }

    fn upgrade(&mut self, colors: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let (chrome, panel) = (
            div()
                .w(px(440.))
                .p(px(2.))
                .rounded(radius::XL)
                .border_1()
                .border_color(colors.app_floating_border)
                .bg(colors.app_floating_chrome)
                .shadow_lg()
                .overflow_hidden(),
            div()
                .rounded(radius::LG)
                .border_1()
                .border_color(colors.app_floating_border)
                .bg(colors.app_floating_panel),
        );
        let upgrade = i18n::t_resolved("Upgrade to Pro", cx);
        chrome.child(
            panel
                .px_6()
                .py(px(28.))
                .flex()
                .flex_col()
                .items_center()
                .text_center()
                .child(
                    div()
                        .size_10()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius::FULL)
                        .bg(colors.accent)
                        .child(icon(
                            "sharing/UsersIcon.svg",
                            16.,
                            colors.popover_foreground,
                        )),
                )
                .child(
                    div()
                        .mt_3()
                        .text_sm()
                        .line_height(px(20.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(i18n::t("Share notes with others", cx)),
                )
                .child(
                    div()
                        .mt_1()
                        .text_xs()
                        .line_height(px(20.))
                        .text_color(colors.muted_foreground)
                        .child(i18n::t(
                            "Upgrade to Pro to invite people and share this note with them.",
                            cx,
                        )),
                )
                .child(
                    button("share-upgrade", true, true, colors)
                        .a11y_button(upgrade.text)
                        .a11y_language(upgrade.locale)
                        .mt_4()
                        .on_click(cx.listener(|_, _, _, cx| {
                            crate::telemetry::track(
                                "upgrade_clicked",
                                &[
                                    ("target_plan", serde_json::json!("pro")),
                                    ("period", serde_json::json!("monthly")),
                                    ("source", serde_json::json!("session_sharing")),
                                ],
                            );
                            cx.emit(SharePopoverEvent::Open(ProductRoute::Billing))
                        }))
                        .child(upgrade.text),
                ),
        )
    }

    fn panel(
        &mut self,
        share: Option<ManagedShare>,
        gated: bool,
        paid: bool,
        account: &account::Account,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = theme(window);
        let (chrome, panel) = floating(380., colors, window);
        // Draft: everything waits for the share read and needs Pro. Managed: invites and wider
        // access also wait while the web and desktop copies conflict.
        let can_publish = match &share {
            Some(share) => paid && !share.conflict,
            None => !gated && !self.loading && paid,
        };
        let busy = self.pending.is_some();
        let owner_email = account
            .user
            .as_ref()
            .and_then(|user| user.email.clone())
            .map(SharedString::from);
        let owner_name = owner_email
            .clone()
            .unwrap_or_else(|| i18n::t_shared("You", cx));
        let audio_item = share_audio_item(
            &self.local_attachments,
            &self.shared_attachments,
            self.published_audio_id.as_deref(),
        );
        let body = div()
            .id("share-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .when(self.load_failed && share.is_none() && !gated, |view| {
                view.child(self.retry_banner(
                    "share-retry",
                    i18n::t("Access settings could not be loaded.", cx),
                    Self::load,
                    colors,
                    cx,
                ))
            })
            .when(share.as_ref().is_some_and(|share| share.conflict), |view| {
                view.child(self.conflict_banner(paid, colors, window, cx))
            })
            .map(|view| match self.mode {
                Mode::Invite => view
                    .child(self.invite_section(
                        share.as_ref(),
                        !can_publish || busy,
                        owner_name.clone(),
                        owner_email.clone(),
                        paid,
                        colors,
                        cx,
                    ))
                    .when_some(audio_item, |view, audio| {
                        view.child(self.audio_section(audio, can_publish && !busy, colors, cx))
                    }),
                Mode::Email => view.child(self.email_section(
                    owner_email.as_deref().unwrap_or_default(),
                    !can_publish || busy,
                    colors,
                    cx,
                )),
            })
            .when_some(self.error.clone(), |view, error| {
                view.child(
                    div()
                        .px(px(6.))
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(colors.destructive)
                        .child(error),
                )
            });
        let footer = self.footer(share.as_ref(), gated, can_publish, paid, colors, cx);
        let content = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(body)
            .child(footer);
        chrome.child(
            panel
                .child(if gated {
                    // Shipping blurs the inert draft under the gate; native views cannot blur,
                    // so it is faded instead.
                    content.opacity(0.4).into_any_element()
                } else {
                    content.into_any_element()
                })
                .when(gated, |panel| panel.child(self.gate(colors, cx))),
        )
    }

    fn gate(&self, colors: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let pending = self.pending == Some(Pending::SignIn);
        let action = i18n::t_resolved(if pending { "Opening…" } else { "Sign in" }, cx);
        div()
            .id("share-gate")
            .absolute()
            .inset_0()
            .px_6()
            .flex()
            .items_center()
            .justify_center()
            .bg(colors.background.opacity(0.7))
            .occlude()
            .child(
                div()
                    .max_w(px(220.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .text_center()
                    .child(
                        div()
                            .text_sm()
                            .line_height(px(20.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(i18n::t("Sign in to share", cx)),
                    )
                    .child(
                        div()
                            .mt_1()
                            .text_xs()
                            .line_height(px(20.))
                            .text_color(colors.muted_foreground)
                            .child(i18n::t("Sign in to share this note with others.", cx)),
                    )
                    .child(
                        button("share-sign-in", true, !pending, colors)
                            .a11y_button(action.text)
                            .a11y_language(action.locale)
                            .mt_4()
                            .when(!pending, |b| {
                                b.on_click(cx.listener(|this, _, _, cx| this.sign_in(cx)))
                            })
                            .child(action.text),
                    ),
            )
    }

    /// A failed read and its Try again button.
    fn retry_banner(
        &self,
        id: &'static str,
        message: &'static str,
        retry: fn(&mut Self, &mut Context<Self>),
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let try_again = i18n::t_resolved("Try again", cx);
        div()
            .px(px(10.))
            .py_2()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.destructive.opacity(0.3))
            .bg(colors.destructive.opacity(0.05))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(colors.muted_foreground)
                    .child(message),
            )
            .child(
                button(id, false, true, colors)
                    .a11y_button(try_again.text)
                    .a11y_language(try_again.locale)
                    .on_click(cx.listener(move |this, _, _, cx| retry(this, cx)))
                    .child(icon("sharing/RefreshIcon.svg", 16., colors.foreground))
                    .child(try_again.text),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn invite_section(
        &mut self,
        share: Option<&ManagedShare>,
        disabled: bool,
        owner_name: SharedString,
        owner_email: Option<SharedString>,
        paid: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let recipients = self.invite.recipients();
        let typed = self.query.read(cx).buffer.text.clone();
        let suggestions = self.suggestions(&self.invite, &typed);
        let pending = self.pending == Some(Pending::Invite);
        div()
            .flex()
            .flex_col()
            .child(self.invite_form(
                self.query.clone(),
                &typed,
                &self.invite,
                disabled,
                true,
                pending,
                "Invite",
                colors,
                cx.listener(|this, _, _, cx| this.submit_invite(cx)),
                cx,
            ))
            .when(!suggestions.is_empty(), |view| {
                view.child(self.suggestion_list(suggestions, false, colors, cx))
            })
            .when(!recipients.is_empty(), |view| {
                view.child(
                    div()
                        .mt_2()
                        .flex()
                        .flex_col()
                        .child(small_label(i18n::t("Suggested attendees", cx), colors))
                        .child(self.recipient_rows(
                            &recipients,
                            false,
                            disabled,
                            Some(i18n::t_shared("Not invited", cx)),
                            colors,
                            cx,
                        )),
                )
            })
            .child(
                div()
                    .mt_2()
                    .pt_2()
                    .flex()
                    .flex_col()
                    .child(small_label(i18n::t("People with access", cx), colors).mb_1())
                    .child(
                        person_row(
                            "share-owner",
                            &owner_name,
                            div()
                                .truncate()
                                .text_xs()
                                .line_height(px(16.))
                                .font_weight(crate::ui::theme::MEDIUM)
                                .child(format!("{owner_name} "))
                                .child(
                                    div()
                                        .text_color(colors.muted_foreground)
                                        .child(format!("({})", i18n::t("You", cx))),
                                )
                                .flex()
                                .into_any_element(),
                            owner_email,
                            false,
                            colors,
                        )
                        .child(status(i18n::t("Full access", cx), colors)),
                    )
                    .children(share.into_iter().flat_map(|share| {
                        share
                            .access
                            .iter()
                            .map(|entry| self.access_row(entry, paid, colors, cx))
                            .collect::<Vec<_>>()
                    })),
            )
    }

    fn audio_section(
        &self,
        audio: ShareAttachmentItem,
        can_share: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pending = self.pending == Some(Pending::Attachment(audio.id.clone()));
        let enabled = can_share && (audio.included || audio.available);
        let detail = i18n::t(
            if audio.available || audio.included {
                "Let people with access play the recording."
            } else {
                "Audio is not available on this device."
            },
            cx,
        );
        let attachment_id = audio.id.clone();
        let next_included = !audio.included;
        div()
            .mt_2()
            .pt_3()
            .border_t_1()
            .border_color(colors.border.opacity(0.6))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .size_7()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius::MD)
                            .bg(colors.muted)
                            .child(icon("sharing/PaperclipIcon.svg", 16., colors.foreground)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .child(
                                div()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .child(i18n::t("Share audio", cx)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .line_height(px(16.))
                                    .text_color(colors.muted_foreground)
                                    .child(detail),
                            ),
                    ),
            )
            .child(if pending {
                spinner("share-audio-spin", 16., colors.muted_foreground)
            } else {
                crate::product::controls::switch(
                    SharedString::from(format!("share-audio-{}", audio.id)),
                    audio.included,
                    enabled,
                    &colors,
                    cx.listener(move |this, _, _, cx| {
                        this.run(
                            Pending::Attachment(attachment_id.clone()),
                            PopoverShareCommand::ToggleAttachment {
                                attachment_id: attachment_id.clone(),
                                included: next_included,
                            },
                            cx,
                        );
                    }),
                )
                .into_any_element()
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn invite_form(
        &self,
        input: Entity<TextInput>,
        typed: &str,
        invite: &Invite,
        disabled: bool,
        ready: bool,
        pending: bool,
        label: &'static str,
        colors: Theme,
        on_submit: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        cx: &App,
    ) -> impl IntoElement {
        let emails = invite.emails(typed);
        let enabled = !disabled && ready && invite.can_submit(typed);
        let resolved = i18n::t_resolved(label, cx);
        div()
            .flex()
            .items_start()
            .gap_2()
            .child(
                div()
                    .h(px(32.))
                    .flex_1()
                    .min_w_0()
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded(radius::FULL)
                    .border_1()
                    .border_color(colors.input)
                    // GPUI paints shadows under the box, so it needs the panel's own fill.
                    .bg(colors.app_floating_panel)
                    .shadow_xs()
                    .text_xs()
                    .line_height(px(16.))
                    .when(disabled, |field| field.opacity(0.5))
                    .child(div().w_full().overflow_hidden().child(input)),
            )
            .child(
                button(
                    SharedString::from(format!("share-submit-{label}")),
                    true,
                    enabled,
                    colors,
                )
                .a11y_button(resolved.text)
                .a11y_disabled_language(!enabled, resolved.locale)
                .h(px(32.))
                .px_3()
                .when(enabled, |b| b.on_click(on_submit))
                .when(pending, |b| {
                    b.child(spinner(
                        "share-submit-spinner",
                        16.,
                        colors.primary_foreground,
                    ))
                })
                .child(resolved.text)
                .when(!emails.is_empty(), |b| {
                    b.child(format!("({})", emails.len()))
                }),
            )
    }

    /// Contacts whose name or email contains the typed text, while it is not an address.
    fn suggestions(&self, invite: &Invite, typed: &str) -> Vec<Recipient> {
        let normalized = typed.trim().to_lowercase();
        if normalized.is_empty() || is_invite_email(&normalized) {
            return Vec::new();
        }
        self.humans
            .iter()
            .filter(|human| {
                invite.is_selectable(&human.email)
                    && format!("{}\n{}", human.name, human.email)
                        .to_lowercase()
                        .contains(&normalized)
            })
            .take(4)
            .cloned()
            .collect()
    }

    fn suggestion_list(
        &self,
        suggestions: Vec<Recipient>,
        email: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .mt_1()
            .p_1()
            .flex()
            .flex_col()
            .gap(px(2.))
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.border)
            .children(suggestions.into_iter().map(|contact| {
                let label = if contact.name.is_empty() {
                    contact.email.clone()
                } else {
                    contact.name.clone()
                };
                let has_name = !contact.name.is_empty();
                let email_text = contact.email.clone();
                div()
                    .id(SharedString::from(format!(
                        "share-suggest-{}",
                        contact.email
                    )))
                    .w_full()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(radius::MD)
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let (invite, input) = if email {
                            (&mut this.email, this.email_query.clone())
                        } else {
                            (&mut this.invite, this.query.clone())
                        };
                        invite.add(contact.clone());
                        input.update(cx, |q, cx| q.set_text(String::new(), cx));
                        cx.notify();
                    }))
                    .child(facehash(&label, 22.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(name_line(label.to_string()))
                            .when(has_name, |view| {
                                view.child(
                                    div()
                                        .truncate()
                                        .text_size(px(10.))
                                        .line_height(px(15.))
                                        .text_color(colors.muted_foreground)
                                        .child(email_text.to_string()),
                                )
                            }),
                    )
            }))
    }

    fn recipient_rows(
        &self,
        recipients: &[Recipient],
        email: bool,
        disabled: bool,
        status_text: Option<SharedString>,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .mt_1()
            .flex()
            .flex_col()
            .children(recipients.iter().map(|recipient| {
                let label = if recipient.name.is_empty() {
                    recipient.email.to_string()
                } else {
                    recipient.name.to_string()
                };
                let key = recipient.email.to_lowercase();
                let remove = recipient.email.clone();
                person_row(
                    SharedString::from(format!("share-recipient-{key}")),
                    &label,
                    name_line(label.clone()).into_any_element(),
                    (!recipient.name.is_empty()).then(|| recipient.email.to_string().into()),
                    true,
                    colors,
                )
                .when_some(status_text.clone(), |row, text| {
                    row.child(status(text, colors))
                })
                .child(
                    div()
                        .id(SharedString::from(format!("share-remove-{key}")))
                        .group(SharedString::from(format!("share-remove-{key}")))
                        .size(px(28.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius::FULL)
                        .when(!disabled, |b| {
                            b.cursor_pointer()
                                .hover(|s| s.bg(colors.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if email {
                                        this.email.remove(&remove);
                                    } else {
                                        this.invite.remove(&remove);
                                    }
                                    cx.notify();
                                }))
                        })
                        .child(
                            icon("sharing/XIcon.svg", 16., colors.muted_foreground).group_hover(
                                SharedString::from(format!("share-remove-{key}")),
                                |s| s.text_color(colors.foreground),
                            ),
                        ),
                )
            }))
    }

    fn access_row(
        &self,
        entry: &AccessEntry,
        paid: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let contact = entry.email.as_ref().and_then(|email| {
            self.humans
                .iter()
                .find(|human| human.email.eq_ignore_ascii_case(email))
                .map(|human| human.name.to_string())
        });
        let label = entry.label(contact.as_deref());
        let detail = entry.detail(contact.as_deref());
        let pending = self.pending == Some(Pending::Entry(entry.id.clone()));
        let id = entry.id.clone();
        let row = person_row(
            SharedString::from(format!("share-entry-{id}")),
            &label,
            name_line(label.clone()).into_any_element(),
            Some(detail.into()),
            true,
            colors,
        );
        if pending {
            return row
                .child(spinner(
                    SharedString::from(format!("share-entry-spin-{id}")),
                    16.,
                    colors.muted_foreground,
                ))
                .into_any_element();
        }
        if entry.kind == EntryKind::Request {
            let deny = entry.clone();
            let approve = entry.clone();
            return row
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .id(SharedString::from(format!("share-deny-{id}")))
                                .h(px(28.))
                                .px_3()
                                .flex()
                                .items_center()
                                .rounded(radius::FULL)
                                .text_xs()
                                .font_weight(crate::ui::theme::MEDIUM)
                                .cursor_pointer()
                                .hover(|s| s.bg(colors.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.run(
                                        Pending::Entry(deny.id.clone()),
                                        ShareCommand::Review(deny.clone(), false),
                                        cx,
                                    )
                                }))
                                .child(i18n::t("Deny", cx)),
                        )
                        .child(
                            button(
                                SharedString::from(format!("share-approve-{id}")),
                                true,
                                paid,
                                colors,
                            )
                            .when(paid, |b| {
                                b.on_click(cx.listener(move |this, _, _, cx| {
                                    this.run(
                                        Pending::Entry(approve.id.clone()),
                                        ShareCommand::Review(approve.clone(), true),
                                        cx,
                                    )
                                }))
                            })
                            .child(i18n::t("Approve", cx)),
                        ),
                )
                .into_any_element();
        }
        let enabled = paid || entry.kind == EntryKind::Grant;
        let open = self.menu == Some(Menu::Entry(id.clone()));
        let trigger_id = SharedString::from(format!("share-capability-{id}"));
        let (permission_label, permission_locale) =
            i18n::tf_resolved("Permission for {label}", &[("label", &label)], cx);
        row.child(
            div()
                .relative()
                .flex_shrink_0()
                .child(
                    div()
                        .id(trigger_id)
                        .role(gpui::Role::ComboBox)
                        .aria_label(permission_label)
                        .a11y_language(permission_locale)
                        .aria_value(entry.capability.label())
                        .h(px(28.))
                        .min_w(px(84.))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .rounded(radius::FULL)
                        .text_size(px(11.))
                        .line_height(px(16.5))
                        .text_color(colors.muted_foreground)
                        .when_else(
                            enabled,
                            |b| {
                                let menu = Menu::Entry(id.clone());
                                b.cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_menu(menu.clone(), cx)
                                    }))
                            },
                            |b| b.opacity(0.5),
                        )
                        .child(entry.capability.label())
                        .child(icon(
                            "sharing/ArrowDown01Icon.svg",
                            16.,
                            colors.muted_foreground.opacity(0.5),
                        )),
                )
                .when(open, |view| {
                    view.child(self.menu_layer(
                        self.capability_menu(entry, paid, colors, cx),
                        true,
                        cx,
                    ))
                }),
        )
        .into_any_element()
    }

    fn capability_menu(
        &self,
        entry: &AccessEntry,
        paid: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let maximum = if paid {
            Capability::Editor.rank()
        } else {
            entry.capability.rank()
        };
        let invitation = entry.kind == EntryKind::Invitation;
        let resend = entry.clone();
        let remove = entry.clone();
        select_list(84., colors)
            .children(Capability::ALL.into_iter().map(|capability| {
                let enabled = capability.rank() <= maximum;
                let target = entry.clone();
                select_item(
                    SharedString::from(format!("share-cap-{}-{}", entry.id, capability.as_str())),
                    capability.label(),
                    capability == entry.capability,
                    enabled,
                    None,
                    colors,
                )
                .when(enabled, |item| {
                    item.on_click(cx.listener(move |this, _, _, cx| {
                        if capability == target.capability {
                            this.menu = None;
                            cx.notify();
                            return;
                        }
                        this.run(
                            Pending::Entry(target.id.clone()),
                            ShareCommand::SetCapability(target.clone(), capability),
                            cx,
                        )
                    }))
                })
            }))
            .child(separator(colors))
            .when(invitation, |list| {
                list.child(
                    select_item(
                        "share-resend",
                        i18n::t("Resend invite", cx),
                        false,
                        paid,
                        None,
                        colors,
                    )
                    .when(paid, |item| {
                        item.on_click(cx.listener(move |this, _, _, cx| {
                            this.run(
                                Pending::Entry(resend.id.clone()),
                                ShareCommand::Resend(resend.clone()),
                                cx,
                            )
                        }))
                    }),
                )
            })
            .child(
                select_item(
                    "share-remove",
                    i18n::t("Remove", cx),
                    false,
                    true,
                    Some(colors.destructive),
                    colors,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run(
                        Pending::Entry(remove.id.clone()),
                        ShareCommand::Remove(remove.clone()),
                        cx,
                    )
                })),
            )
    }

    fn recap_heading(
        &self,
        title: SharedString,
        detail: SharedString,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("share-recap-back")
                            .group("share-recap-back")
                            .size_6()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius::FULL)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.mode = Mode::Invite;
                                cx.notify();
                            }))
                            .child(
                                icon("sharing/ArrowLeft01Icon.svg", 16., colors.muted_foreground)
                                    .group_hover("share-recap-back", |s| {
                                        s.text_color(colors.foreground)
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .mt(px(2.))
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(colors.muted_foreground)
                    .child(detail),
            )
    }

    fn email_section(
        &mut self,
        owner_email: &str,
        disabled: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let recipients = self.email.recipients();
        let typed = self.email_query.read(cx).buffer.text.clone();
        let suggestions = self.suggestions(&self.email, &typed);
        // Picks, removals, committed addresses and late-loading participants all change the chips,
        // so the lookup follows them from here. Typed text stays on the device until it's a chip.
        let selected = self.email.emails("");
        if self.recap_lookup.as_ref() != Some(&selected) {
            self.look_up_recap_recipients(selected.clone(), cx);
        }
        let invitees = self
            .recap_recipients
            .as_deref()
            .map(|eligible| recap_invitees(&selected, owner_email, eligible))
            .unwrap_or_default()
            .into_iter()
            .map(|email| {
                recipients
                    .iter()
                    .find(|recipient| recipient.email.eq_ignore_ascii_case(&email))
                    .filter(|recipient| !recipient.name.is_empty())
                    .map_or(email.clone(), |recipient| recipient.name.to_string())
            })
            .collect::<Vec<_>>();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.recap_heading(
                i18n::t_shared("Email meeting notes", cx),
                i18n::t_shared(
                    "Send the summary in the email. Replies go directly to you.",
                    cx,
                ),
                colors,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(self.invite_form(
                        self.email_query.clone(),
                        &typed,
                        &self.email,
                        disabled,
                        self.recap_answered
                            && self.recap_footer.is_some()
                            && !self.recap_footer_saving,
                        self.pending == Some(Pending::Email),
                        "Send",
                        colors,
                        cx.listener(|this, _, _, cx| this.submit_email(cx)),
                        cx,
                    ))
                    .when(!suggestions.is_empty(), |view| {
                        view.child(self.suggestion_list(suggestions, true, colors, cx))
                    }),
            )
            .when(!recipients.is_empty(), |view| {
                view.child(self.recipient_rows(&recipients, true, disabled, None, colors, cx))
            })
            .when(!invitees.is_empty(), |view| {
                view.child(
                    div()
                        .px(px(6.))
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(colors.muted_foreground)
                        .child(i18n::tf(
                            "These people will get access to this note: {names}",
                            &[("names", &invitees.join(", "))],
                            cx,
                        )),
                )
            })
            .child(self.recap_footer_row(disabled, colors, cx))
            .when(self.recap_failed, |view| {
                view.child(self.retry_banner(
                    "share-recap-retry",
                    i18n::t("Could not check who will get access to this note.", cx),
                    |this, cx| {
                        this.forget_recap_lookup();
                        cx.notify();
                    },
                    colors,
                    cx,
                ))
            })
    }

    fn recap_footer_row(
        &self,
        disabled: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let label = i18n::t_resolved("Anarlog footer", cx);
        let footer = self
            .recap_footer
            .as_ref()
            .and_then(|setting| setting.value.as_bool())
            .unwrap_or(true);
        let enabled = !disabled
            && !self.recap_footer_saving
            && self
                .recap_footer
                .as_ref()
                .is_some_and(|setting| setting.source != "Managed");
        div()
            .px(px(6.))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .min_w_0()
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .child(label.text),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(i18n::t(
                                "Ends the email with \"Made with Anarlog\" and a download link.",
                                cx,
                            )),
                    ),
            )
            .child(
                crate::product::controls::switch(
                    "share-recap-footer",
                    footer,
                    enabled,
                    &colors,
                    cx.listener(|this, _, _, cx| this.toggle_recap_footer(cx)),
                )
                .aria_label(label.text)
                .a11y_disabled_language(!enabled, label.locale),
            )
    }

    fn footer(
        &mut self,
        share: Option<&ManagedShare>,
        gated: bool,
        can_publish: bool,
        paid: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let workspaces = self.workspaces.clone();
        let value = match (&self.optimistic, share) {
            (Some(value), _) => value.clone(),
            (None, Some(share)) => share.general.clone(),
            (None, None) => default_general_access(&self.default_access, &workspaces),
        };
        // The draft's select waits for the share read and Pro; a managed share's needs only
        // its management data.
        let disabled = match share {
            Some(_) => false,
            None => gated || self.loading || !paid,
        };
        let access_pending = self.pending == Some(Pending::Access);
        let copy_pending =
            self.pending == Some(Pending::CopyLink) || (share.is_some() && access_pending);
        let copy_enabled =
            !disabled && !copy_pending && !(share.is_none() && self.pending.is_some());
        let select_enabled = !disabled && !access_pending;
        let open_access = self.menu == Some(Menu::Access);
        let open_more = self.menu == Some(Menu::More);
        let general_access = i18n::t_resolved("General access", cx);
        let copy_link = i18n::t_resolved("Copy link", cx);
        let more_options = i18n::t_resolved("More options", cx);
        div()
            .p_3()
            .flex()
            .items_center()
            .gap_1()
            .border_t_1()
            .border_color(colors.border.opacity(0.6))
            .child(
                div().flex_1().min_w_0().flex().items_center().child(
                    div()
                        .relative()
                        .min_w_0()
                        .child(
                            div()
                                .id("share-general-access")
                                .role(gpui::Role::ComboBox)
                                .aria_label(general_access.text)
                                .aria_value(value.label(&workspaces))
                                .aria_expanded(open_access)
                                .a11y_disabled_language(!select_enabled, general_access.locale)
                                .h(px(28.))
                                .max_w_full()
                                .px(px(10.))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .rounded(radius::FULL)
                                .text_xs()
                                .line_height(px(16.))
                                .when_else(
                                    select_enabled,
                                    |b| {
                                        b.cursor_pointer().on_click(cx.listener(
                                            |this, _, _, cx| this.toggle_menu(Menu::Access, cx),
                                        ))
                                    },
                                    |b| b.opacity(0.5),
                                )
                                .child(if access_pending {
                                    spinner("share-access-spin", 16., colors.foreground)
                                } else {
                                    icon(value.icon(), 16., colors.foreground).into_any_element()
                                })
                                .child(div().min_w_0().truncate().child(value.label(&workspaces)))
                                .child(
                                    icon(
                                        "sharing/ArrowDown01Icon.svg",
                                        16.,
                                        colors.foreground.opacity(0.5),
                                    )
                                    .mr(px(-4.)),
                                ),
                        )
                        .when(open_access, |view| {
                            view.child(self.menu_layer(
                                self.access_menu(&value, share.is_some(), can_publish, colors, cx),
                                false,
                                cx,
                            ))
                        }),
                ),
            )
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .child(
                        // Shipping draws this border as a squircle overlay, so it takes no space.
                        div()
                            .relative()
                            .h(px(28.))
                            .flex()
                            .items_center()
                            .overflow_hidden()
                            .rounded(radius::FULL)
                            .bg(colors.background)
                            .shadow_xs()
                            .child(
                                div()
                                    .id("share-copy-link")
                                    .a11y_button(copy_link.text)
                                    .a11y_disabled_language(!copy_enabled, copy_link.locale)
                                    .h_full()
                                    .pl_3()
                                    .pr(px(10.))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .rounded_l(radius::FULL)
                                    .text_xs()
                                    .line_height(px(16.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .when_else(
                                        copy_enabled,
                                        |b| {
                                            b.cursor_pointer()
                                                .hover(|s| s.bg(colors.accent))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.run(
                                                        Pending::CopyLink,
                                                        ShareCommand::CopyLink,
                                                        cx,
                                                    )
                                                }))
                                        },
                                        |b| b.opacity(0.5),
                                    )
                                    .child(if copy_pending {
                                        spinner("share-copy-spin", 16., colors.foreground)
                                    } else {
                                        icon("sharing/CopyIcon.svg", 16., colors.foreground)
                                            .into_any_element()
                                    })
                                    .child(copy_link.text),
                            )
                            .child(
                                div()
                                    .id("share-more-options")
                                    .a11y_button(more_options.text)
                                    .a11y_language(more_options.locale)
                                    .group("share-more-options")
                                    .h_full()
                                    .w(px(28.))
                                    .pr(px(2.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_r(radius::FULL)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(colors.accent))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_menu(Menu::More, cx)
                                    }))
                                    .child(
                                        icon(
                                            "sharing/ArrowDown01Icon.svg",
                                            12.,
                                            colors.muted_foreground,
                                        )
                                        .group_hover("share-more-options", |s| {
                                            s.text_color(colors.foreground)
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .rounded(radius::FULL)
                                    .border_1()
                                    .border_color(colors.input),
                            ),
                    )
                    .when(open_more, |view| {
                        view.child(self.menu_layer(self.more_menu(colors, cx), true, cx))
                    }),
            )
    }

    fn access_menu(
        &self,
        value: &GeneralAccess,
        managed: bool,
        can_expand: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let pick = |target: GeneralAccess| {
            cx.listener(move |this: &mut Self, _: &ClickEvent, _, cx| {
                // The draft keeps "Only people invited" as its starting point until an action.
                if !managed && target == GeneralAccess::Restricted {
                    this.menu = None;
                    cx.notify();
                    return;
                }
                this.optimistic = Some(target.clone());
                this.run(Pending::Access, ShareCommand::Access(target.clone()), cx);
            })
        };
        let mut options: Vec<(GeneralAccess, SharedString, bool)> = vec![(
            GeneralAccess::Restricted,
            i18n::t_shared("Only people invited", cx),
            true,
        )];
        options.extend(self.workspaces.iter().map(|workspace| {
            (
                GeneralAccess::Workspace(workspace.id.clone()),
                i18n::tf(
                    "Everyone in {workspaceLabel}",
                    &[("workspaceLabel", workspace.name.as_ref())],
                    cx,
                )
                .into(),
                can_expand,
            )
        }));
        options.push((
            GeneralAccess::Link,
            i18n::t_shared("Anyone with the link", cx),
            can_expand,
        ));
        select_list(160., colors)
            .children(
                options
                    .into_iter()
                    .enumerate()
                    .map(|(index, (target, label, enabled))| {
                        select_item(
                            ("share-access-option", index),
                            label,
                            &target == value,
                            enabled,
                            None,
                            colors,
                        )
                        .when(enabled, |item| item.on_click(pick(target)))
                    }),
            )
            .when(*value == GeneralAccess::Public, |list| {
                list.child(separator(colors)).child(select_item(
                    "share-access-public",
                    i18n::t("Public on the web", cx),
                    true,
                    true,
                    None,
                    colors,
                ))
            })
    }

    fn more_menu(&self, colors: Theme, cx: &mut Context<Self>) -> Div {
        let item = |id: &'static str, label: SharedString, glyph: AnyElement| {
            div()
                .id(id)
                .px_3()
                .py(px(6.))
                .flex()
                .items_center()
                .gap_2()
                .rounded(radius::FULL)
                .text_sm()
                .line_height(px(20.))
                .cursor_pointer()
                .hover(|s| s.bg(colors.accent))
                .child(glyph)
                .child(label)
        };
        div()
            .min_w(px(128.))
            .p(px(2.))
            .rounded(radius::XL)
            .border_1()
            .border_color(colors.app_floating_border)
            .bg(colors.app_floating_chrome)
            .shadow_lg()
            .child(
                div()
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(colors.app_floating_border)
                    .bg(colors.app_floating_panel)
                    .text_color(colors.popover_foreground)
                    // Slack recaps stay hidden until its connection, channels and send are
                    // ported from shipping's delivery panel.
                    .child(
                        item(
                            "share-recap-email",
                            i18n::t_shared("Email", cx),
                            icon("sharing/Mail02Icon.svg", 16., colors.popover_foreground)
                                .into_any_element(),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mode = Mode::Email;
                            this.menu = None;
                            this.forget_recap_lookup();
                            cx.notify();
                        })),
                    ),
            )
    }
}

impl SharePopover {
    /// Shown while web and desktop edits conflict; inviting waits until one copy wins.
    fn conflict_banner(
        &self,
        paid: bool,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let amber: Hsla = if crate::ui::theme::is_dark(window) {
            gpui::rgb(0xfbbf24).into()
        } else {
            gpui::rgb(0xd97706).into()
        };
        let base: Hsla = gpui::rgb(0xf59e0b).into();
        let opening = self.pending == Some(Pending::OpenWeb);
        let keeping = self.pending == Some(Pending::KeepDesktop);
        div()
            .px(px(10.))
            .py_2()
            .rounded(radius::LG)
            .border_1()
            .border_color(base.opacity(0.35))
            .bg(base.opacity(0.1))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .child(icon("sharing/TriangleAlertIcon.svg", 16., amber).mt(px(2.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .child(i18n::t("Sharing paused to protect your edits", cx)),
                            )
                            .child(
                                div()
                                    .mt(px(2.))
                                    .text_size(px(11.))
                                    .line_height(px(16.))
                                    .text_color(colors.muted_foreground)
                                    .child(i18n::t(
                                        "Resolve the web and desktop edits before inviting anyone.",
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .mt(px(10.))
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        button("share-open-web", false, !opening, colors)
                                            .when(!opening, |b| {
                                                b.on_click(cx.listener(|this, _, _, cx| {
                                                    this.run(
                                                        Pending::OpenWeb,
                                                        ShareCommand::OpenWebCopy,
                                                        cx,
                                                    )
                                                }))
                                            })
                                            .child(if opening {
                                                spinner(
                                                    "share-open-web-spin",
                                                    16.,
                                                    colors.foreground,
                                                )
                                            } else {
                                                icon(
                                                    "sharing/ExternalLinkIcon.svg",
                                                    16.,
                                                    colors.foreground,
                                                )
                                                .into_any_element()
                                            })
                                            .child(i18n::t("Open web copy", cx)),
                                    )
                                    .child(
                                        button(
                                            "share-keep-desktop",
                                            true,
                                            paid && !keeping,
                                            colors,
                                        )
                                        .when(paid && !keeping, |b| {
                                            b.on_click(cx.listener(|this, _, _, cx| {
                                                this.run(
                                                    Pending::KeepDesktop,
                                                    ShareCommand::KeepDesktop,
                                                    cx,
                                                )
                                            }))
                                        })
                                        .when(keeping, |b| {
                                            b.child(spinner(
                                                "share-keep-spin",
                                                16.,
                                                colors.primary_foreground,
                                            ))
                                        })
                                        .child(i18n::t("Keep desktop edits", cx)),
                                    ),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::Mutex,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use desktop_runtime::Profile;
    use futures::{executor::block_on, future::BoxFuture};
    use serde_json::{Value, json};
    use wiremock::{
        Mock, MockGuard, MockServer, Request, Respond, ResponseTemplate,
        matchers::{method, path},
    };
    use zeroize::Zeroizing;

    use super::*;
    use crate::product::{
        account::{Account, Claims, User},
        cloud::{CloudConfig, CloudHost, CloudServices, SecretNames, auth::SecureStore},
    };

    const ACCOUNT: &str = "180dc97e-633a-4766-9184-799f89db530b";
    const SHARE: &str = "73d1e15a-9117-4260-8c78-5081a0c5012e";
    const WORKSPACE: &str = "5d8f2c1a-7b3e-4f6a-9c2d-1e0b7a6f5c4d";
    const PRIYA: &str = "priya@northwind.example";
    const LEE: &str = "lee@contoso.example";
    const SAM: &str = "sam@contoso.example";

    #[derive(Clone, Default)]
    struct MemoryStore(Arc<Mutex<HashMap<String, Zeroizing<String>>>>);

    impl SecureStore for MemoryStore {
        fn read(
            &self,
            key: String,
        ) -> BoxFuture<'static, desktop_runtime::Result<Option<Zeroizing<String>>>> {
            let value = self.0.lock().unwrap().get(&key).cloned();
            Box::pin(async move { Ok(value) })
        }
        fn write(
            &self,
            key: String,
            value: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            self.0.lock().unwrap().insert(key, value);
            Box::pin(async { Ok(()) })
        }
        fn remove(&self, key: String) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            self.0.lock().unwrap().remove(&key);
            Box::pin(async { Ok(()) })
        }
    }

    struct NoopHost;

    impl CloudHost for NoopHost {
        fn open_url(&self, _: reqwest::Url) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn copy_text(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn export_recovery(
            &self,
            _: Zeroizing<String>,
        ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn flush_editor(&self, _: SessionId) -> BoxFuture<'static, desktop_runtime::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    /// Answers a recap lookup, after a delay, with the asked addresses the share reaches now,
    /// or fails while that is `None`.
    struct Reaches(Arc<Mutex<Option<Vec<&'static str>>>>);

    impl Respond for Reaches {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let asked: Value = serde_json::from_slice(&request.body).unwrap();
            let Some(reaches) = self.0.lock().unwrap().clone() else {
                return ResponseTemplate::new(500).set_body_json(json!({"message": "unavailable"}));
            };
            let rows = asked["p_emails"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|email| {
                    reaches
                        .iter()
                        .any(|reached| email.as_str() == Some(reached))
                })
                .map(|email| json!({"email": email}))
                .collect::<Vec<_>>();
            ResponseTemplate::new(200)
                .set_body_json(rows)
                .set_delay(Duration::from_millis(500))
        }
    }

    fn settle(
        cx: &mut gpui::VisualTestContext,
        done: impl Fn(&mut gpui::VisualTestContext) -> bool,
    ) {
        for _ in 0..800 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("share popover did not settle");
    }

    /// Lets any request the last change started land.
    fn idle(cx: &mut gpui::VisualTestContext) {
        for _ in 0..40 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn management(scope: &str, workspace: Option<&str>) -> Mock {
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/get_session_share_management"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"share_id": SHARE,
                "general_scope": scope, "general_workspace_id": workspace, "has_active_link": false}])))
    }

    struct Fixture {
        rt: tokio::runtime::Runtime,
        server: MockServer,
        reaches: Arc<Mutex<Option<Vec<&'static str>>>>,
        management: MockGuard,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        /// The body of every recap lookup so far.
        fn lookups(&self) -> Vec<Value> {
            self.rt
                .block_on(self.server.received_requests())
                .unwrap()
                .into_iter()
                .filter(|request| {
                    request
                        .url
                        .path()
                        .ends_with("list_session_share_recap_recipients")
                })
                .map(|request| serde_json::from_slice(&request.body).unwrap())
                .collect()
        }
    }

    /// A signed-in Pro account's share popover, in Email mode, on a note shared with
    /// `general` access, against a server whose recap lookup answers from `reaches`.
    fn open_email<'a>(
        cx: &'a mut gpui::TestAppContext,
        general: (&str, Option<&str>),
        reaches: &[&'static str],
    ) -> (
        Fixture,
        Entity<SharePopover>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("share_popover.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();

        let store = Arc::new(MemoryStore::default());
        let expiry = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let session = json!({
            "access_token": "fixture-token",
            "refresh_token": "fixture-refresh",
            "token_type": "bearer",
            "expires_at": expiry,
            "expires_in": 3600,
            "user": {
                "id": ACCOUNT,
                "email": "fixture@example.invalid",
                "is_anonymous": false,
                "aud": "authenticated",
                "role": "authenticated",
                "app_metadata": {},
                "user_metadata": {},
                "created_at": "2026-01-01T00:00:00Z"
            }
        });
        block_on(store.write(
            "fixture:session".into(),
            Zeroizing::new(session.to_string()),
        ))
        .unwrap();
        let cloud = block_on(CloudServices::new(
            runtime.clone(),
            CloudConfig {
                supabase: server.uri().parse().unwrap(),
                api: server.uri().parse().unwrap(),
                web: server.uri().parse().unwrap(),
                anon_key: "fixture-anon".into(),
                callback: "anarlog-dev://auth/callback".parse().unwrap(),
                secrets: SecretNames::Sandbox("fixture".into()),
                device_fingerprint: "fixture-device".into(),
                device_name: "Fixture device".into(),
            },
            store,
            Arc::new(NoopHost),
        ))
        .unwrap();
        let journal = json!({"share_id": SHARE, "workspace_id": WORKSPACE, "revision": 1,
            "pending": null, "conflict": null})
        .to_string();
        block_on(
            runtime
                .service(move |services| async move {
                    sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
                        .bind(format!("gpui.share.{ACCOUNT}.s-recap"))
                        .bind(journal)
                        .execute(services.db.pool())
                        .await
                        .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let reaches = Arc::new(Mutex::new(Some(reaches.to_vec())));
        let management = rt.block_on(management(general.0, general.1).mount_as_scoped(&server));
        rt.block_on(async {
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/list_session_share_access"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/list_session_share_recap_recipients"))
                .respond_with(Reaches(reaches.clone()))
                .mount(&server)
                .await;
        });
        cx.update(|cx| {
            account::set(
                Account {
                    user: Some(User {
                        id: ACCOUNT.into(),
                        email: Some("fixture@example.invalid".into()),
                        created_at: None,
                    }),
                    claims: Some(Claims {
                        entitlements: vec!["hyprnote_pro".into()],
                        subscription_status: Some("active".into()),
                        current_period_end: Some(account::now() + 86_400),
                        ..Claims::default()
                    }),
                    ..Account::default()
                },
                cx,
            );
            cx.set_global(SharingCloud(cloud));
        });
        let (popover, cx) = cx.add_window_view(|window, cx| {
            SharePopover::new(SessionId("s-recap".into()), runtime.clone(), window, cx)
        });
        settle(cx, |cx| popover.read_with(cx, |p, _| !p.loading));
        popover.update(cx, |p, cx| {
            p.mode = Mode::Email;
            cx.notify();
        });
        (
            Fixture {
                rt,
                server,
                reaches,
                management,
                _directory: directory,
            },
            popover,
            cx,
        )
    }

    /// The picker has the answer for exactly these chips, so Send may go.
    fn answered(
        popover: &Entity<SharePopover>,
        cx: &mut gpui::VisualTestContext,
        chips: &[&str],
    ) -> bool {
        popover.read_with(cx, |p, _| {
            p.recap_answered
                && p.recap_lookup
                    == Some(
                        chips
                            .iter()
                            .map(|chip| chip.to_string())
                            .collect::<Vec<_>>(),
                    )
        })
    }

    #[gpui::test]
    fn recap_picker_asks_again_after_general_access_changes(cx: &mut gpui::TestAppContext) {
        // Priya is a member of the workspace the note is shared with.
        let (mut fixture, popover, cx) = open_email(cx, ("workspace", Some(WORKSPACE)), &[PRIYA]);
        popover.update(cx, |p, cx| {
            p.email.commit(PRIYA);
            cx.notify();
        });
        settle(cx, |cx| answered(&popover, cx, &[PRIYA]));
        assert_eq!(
            popover.read_with(cx, |p, _| p.recap_recipients.clone()),
            Some(Arc::from([PRIYA.to_string()])),
            "a workspace member gets the recap without an invitation"
        );

        // Restricting the note takes Priya's access away while she stays selected.
        *fixture.reaches.lock().unwrap() = Some(Vec::new());
        fixture.management = fixture
            .rt
            .block_on(management("restricted", None).mount_as_scoped(&fixture.server));
        let set_scope = fixture.rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/set_session_share_scope"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
                .expect(1)
                .mount_as_scoped(&fixture.server),
        );
        popover.update(cx, |p, cx| {
            p.run(
                Pending::Access,
                ShareCommand::Access(GeneralAccess::Restricted),
                cx,
            )
        });
        settle(cx, |cx| popover.read_with(cx, |p, _| p.pending.is_none()));
        drop(set_scope);
        assert!(
            !answered(&popover, cx, &[PRIYA]),
            "Send waits for the picker to ask again after the access change"
        );
        settle(cx, |cx| answered(&popover, cx, &[PRIYA]));
        assert_eq!(
            popover.read_with(cx, |p, _| p.recap_recipients.clone()),
            Some(Arc::from([])),
            "the picker names Priya as getting access"
        );
        assert_eq!(
            fixture.lookups(),
            vec![json!({"p_share_id": SHARE, "p_emails": [PRIYA]}); 2]
        );
    }

    #[gpui::test]
    fn recap_picker_looks_up_committed_recipients_only(cx: &mut gpui::TestAppContext) {
        let (fixture, popover, cx) = open_email(cx, ("restricted", None), &[]);
        let type_in = |cx: &mut gpui::VisualTestContext, text: &str| {
            popover.update(cx, |p, cx| {
                p.email_query
                    .update(cx, |q, cx| q.set_text(text.into(), cx));
                cx.notify();
            });
            idle(cx);
        };

        // A typed address, even a complete one, stays on the device.
        type_in(cx, "lee@contoso.e");
        type_in(cx, "lee@contoso.example");
        assert_eq!(fixture.lookups(), Vec::<Value>::new());

        // Enter makes it a chip, which is looked up once.
        popover.update(cx, |p, cx| {
            p.email_query
                .update(cx, |_, cx| cx.emit(InputEvent::Submitted))
        });
        settle(cx, |cx| answered(&popover, cx, &[LEE]));
        assert_eq!(
            fixture.lookups(),
            vec![json!({"p_share_id": SHARE, "p_emails": [LEE]})]
        );

        // Send with an address still typed makes it a chip and waits for its lookup instead
        // of sending.
        type_in(cx, SAM);
        popover.update(cx, |p, cx| p.submit_email(cx));
        assert!(
            popover.read_with(cx, |p, _| p.pending.is_none()),
            "nothing is sent"
        );
        assert!(
            !answered(&popover, cx, &[LEE, SAM]),
            "Send waits for the lookup"
        );
        settle(cx, |cx| answered(&popover, cx, &[LEE, SAM]));
        assert_eq!(
            fixture.lookups(),
            vec![
                json!({"p_share_id": SHARE, "p_emails": [LEE]}),
                json!({"p_share_id": SHARE, "p_emails": [LEE, SAM]}),
            ]
        );
    }

    #[gpui::test]
    fn recap_picker_ignores_an_answer_from_before_a_share_change(cx: &mut gpui::TestAppContext) {
        // Priya is a member of the workspace the note is shared with.
        let (mut fixture, popover, cx) = open_email(cx, ("workspace", Some(WORKSPACE)), &[PRIYA]);
        popover.update(cx, |p, cx| {
            p.email.commit(PRIYA);
            cx.notify();
        });
        settle(cx, |_| fixture.lookups().len() == 1);

        // The note is restricted while that lookup's answer is still on its way.
        *fixture.reaches.lock().unwrap() = Some(Vec::new());
        fixture.management = fixture
            .rt
            .block_on(management("restricted", None).mount_as_scoped(&fixture.server));
        let set_scope = fixture.rt.block_on(
            Mock::given(method("POST"))
                .and(path("/rest/v1/rpc/set_session_share_scope"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
                .expect(1)
                .mount_as_scoped(&fixture.server),
        );
        popover.update(cx, |p, cx| {
            p.run(
                Pending::Access,
                ShareCommand::Access(GeneralAccess::Restricted),
                cx,
            )
        });
        settle(cx, |cx| answered(&popover, cx, &[PRIYA]));
        drop(set_scope);
        assert_eq!(fixture.lookups().len(), 2);
        assert_eq!(
            popover.read_with(cx, |p, _| p.recap_recipients.clone()),
            Some(Arc::from([])),
            "the answer from before the change is dropped, so Priya is named"
        );
    }

    #[gpui::test]
    fn recap_picker_waits_for_a_failed_lookup_to_be_retried(cx: &mut gpui::TestAppContext) {
        let (fixture, popover, cx) = open_email(cx, ("restricted", None), &[]);
        *fixture.reaches.lock().unwrap() = None;
        popover.update(cx, |p, cx| {
            p.email.commit(LEE);
            cx.notify();
        });
        settle(cx, |_| fixture.lookups().len() == 1);
        idle(cx);
        assert!(
            !answered(&popover, cx, &[LEE]),
            "Send waits after a failed lookup"
        );
        assert_eq!(
            popover.read_with(cx, |p, _| p.recap_recipients.clone()),
            None
        );
        assert!(
            popover.read_with(cx, |p, _| p.recap_failed),
            "the picker offers Try again"
        );

        // Try again asks once more, and its answer names Lee.
        *fixture.reaches.lock().unwrap() = Some(Vec::new());
        popover.update(cx, |p, cx| {
            p.forget_recap_lookup();
            cx.notify();
        });
        settle(cx, |cx| answered(&popover, cx, &[LEE]));
        assert!(!popover.read_with(cx, |p, _| p.recap_failed));
        assert_eq!(
            popover.read_with(cx, |p, _| p.recap_recipients.clone()),
            Some(Arc::from([]))
        );
        assert_eq!(
            fixture.lookups(),
            vec![json!({"p_share_id": SHARE, "p_emails": [LEE]}); 2]
        );
    }

    #[gpui::test]
    fn recap_picker_asks_again_when_a_reload_cancels_its_lookup(cx: &mut gpui::TestAppContext) {
        let (fixture, popover, cx) = open_email(cx, ("restricted", None), &[]);
        popover.update(cx, |p, cx| {
            p.email.commit(LEE);
            cx.notify();
        });
        settle(cx, |_| fixture.lookups().len() == 1);

        // An account refresh reloads the popover while that lookup's answer is on its way.
        popover.update(cx, |p, cx| p.load(cx));
        settle(cx, |cx| answered(&popover, cx, &[LEE]));
        assert_eq!(
            popover.read_with(cx, |p, _| p.recap_recipients.clone()),
            Some(Arc::from([]))
        );
        assert_eq!(fixture.lookups().len(), 2);
    }

    #[gpui::test]
    fn recap_footer_switch_saves_a_synced_choice(cx: &mut gpui::TestAppContext) {
        let (_fixture, popover, cx) = open_email(cx, ("restricted", None), &[]);
        let footer = |cx: &mut gpui::VisualTestContext| {
            popover.read_with(cx, |p, _| {
                p.recap_footer.as_ref().map(|setting| setting.value.clone())
            })
        };
        settle(cx, |cx| footer(cx).is_some());
        assert_eq!(
            footer(cx),
            Some(json!(true)),
            "recaps carry the footer by default"
        );

        // Send waits while a footer choice is still saving, so the email matches the switch.
        popover.update(cx, |p, cx| {
            p.email.commit(LEE);
            p.recap_footer_saving = true;
            p.submit_email(cx);
        });
        assert!(
            popover.read_with(cx, |p, _| p.pending.is_none()),
            "nothing is sent mid-save"
        );
        popover.update(cx, |p, _| p.recap_footer_saving = false);

        popover.update(cx, |p, cx| p.toggle_recap_footer(cx));
        settle(cx, |cx| {
            popover.read_with(cx, |p, _| !p.recap_footer_saving) && footer(cx) == Some(json!(false))
        });
        idle(cx);
        assert_eq!(
            footer(cx),
            Some(json!(false)),
            "the switch keeps the saved choice"
        );
        let runtime = popover.read_with(cx, |p, _| p.runtime.clone());
        let stored = block_on(
            runtime
                .read(CancellationToken::new(), |services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT value_json FROM synced_preferences WHERE id = 'share_recap_footer'"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(
            stored,
            vec![json!({"value_json": "false"})],
            "the choice syncs to the account's other devices"
        );
    }

    /// A footer watch whose first read failed let Send use the default and never read again, so
    /// recaps carried the footer the account had turned off until that preference changed.
    #[gpui::test]
    fn recap_footer_choice_is_read_again_after_a_failed_read(cx: &mut gpui::TestAppContext) {
        let (_fixture, popover, cx) = open_email(cx, ("restricted", None), &[]);
        let footer = |popover: &Entity<SharePopover>, cx: &mut gpui::VisualTestContext| {
            popover.read_with(cx, |p, _| {
                p.recap_footer.as_ref().map(|setting| setting.value.clone())
            })
        };
        settle(cx, |cx| footer(&popover, cx).is_some());
        popover.update(cx, |p, cx| p.toggle_recap_footer(cx));
        settle(cx, |cx| footer(&popover, cx) == Some(json!(false)));
        let runtime = popover.read_with(cx, |p, _| p.runtime.clone());
        let alter = |sql: &'static str| {
            block_on(
                runtime
                    .service(move |services| async move {
                        sqlx::query(sql).execute(services.db.pool()).await.unwrap();
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };

        // The popover opens again while settings reads fail, and Send waits for the choice.
        alter("ALTER TABLE managed_app_settings RENAME TO managed_app_settings_hidden");
        let (reopened, cx) = cx.add_window_view(|window, cx| {
            SharePopover::new(SessionId("s-recap".into()), runtime.clone(), window, cx)
        });
        settle(cx, |cx| reopened.read_with(cx, |p, _| !p.loading));
        reopened.update(cx, |p, cx| {
            p.mode = Mode::Email;
            p.email.commit(LEE);
            cx.notify();
        });
        settle(cx, |cx| answered(&reopened, cx, &[LEE]));
        reopened.update(cx, |p, cx| p.submit_email(cx));
        assert!(
            reopened.read_with(cx, |p, _| p.pending.is_none()),
            "nothing is sent with an unread footer choice"
        );
        assert_eq!(footer(&reopened, cx), None);

        // Reads recover with the preference unchanged, and later recaps leave the footer off.
        alter("ALTER TABLE managed_app_settings_hidden RENAME TO managed_app_settings");
        settle(cx, |cx| {
            cx.executor().advance_clock(Duration::from_secs(1));
            footer(&reopened, cx) == Some(json!(false))
        });
    }
}

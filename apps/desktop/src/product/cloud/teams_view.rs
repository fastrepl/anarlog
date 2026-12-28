use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

use desktop_runtime::Result;
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, KeyDownEvent, MouseButton, Render, ScrollHandle, SharedString, Stateful,
    Subscription, Task, Window, div,
    prelude::{FluentBuilder, *},
    px,
};
use serde_json::json;

use super::{
    calls::CloudCalls,
    teams::client::{
        self, Access, AutoJoin, Delivery, Invitation, Member, MyInvitation, MyWorkspace,
        OwnershipRequest, Policy, Role, SlugAvailability, Usage,
    },
};
use crate::{
    application::{team_invitations, toasts},
    i18n,
    product::{
        PlanRequired,
        account::{self, WorkspaceTier},
        account_view::plan_gate,
        controls,
    },
    ui::{
        a11y::Accessible,
        components::Button,
        input::{InputEvent, TextInput},
        theme::{MEDIUM, Theme, radius, theme},
    },
    workspace::{contacts::facehash, resource_list as list},
};

pub(super) use crate::ui::components::ButtonVariant as Variant;

type Load<T> = Option<std::result::Result<T, String>>;

const POLL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    pub manager: bool,
    pub manage_workspace: bool,
    pub manage_members: bool,
    pub manage_policies: bool,
    pub view_usage: bool,
    pub custom_subdomain: bool,
    pub sso: bool,
    pub scim: bool,
    pub retention: bool,
    pub paid: bool,
}

impl Caps {
    pub fn new(role: Role, access: Option<&Access>) -> Self {
        let manager = matches!(role, Role::Owner | Role::Admin);
        let has = |capability| manager && access.is_some_and(|access| access.has(capability));
        let enterprise = access.is_some_and(|access| access.tier == WorkspaceTier::Enterprise);
        Self {
            manager,
            manage_workspace: has("team.manage_workspace"),
            manage_members: has("team.manage_members"),
            manage_policies: enterprise && has("team.manage_policies"),
            view_usage: enterprise && has("team.view_usage"),
            custom_subdomain: enterprise && has("team.custom_subdomain"),
            sso: has("enterprise.sso"),
            scim: has("enterprise.scim"),
            retention: has("enterprise.retention"),
            paid: access.is_some_and(|access| access.tier != WorkspaceTier::Free),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberControls {
    pub edit_role: bool,
    pub remove: bool,
    pub transfer: bool,
}

pub fn member_controls(
    member: Role,
    member_is_primary: bool,
    member_is_viewer: bool,
    viewer: Option<Role>,
    viewer_is_primary: bool,
    manage_members: bool,
) -> MemberControls {
    let owner = member == Role::Owner;
    let by_role = |allow_self: bool| match viewer {
        Some(Role::Owner) => !owner || viewer_is_primary || (allow_self && member_is_viewer),
        Some(Role::Admin) => member == Role::Member,
        _ => false,
    };
    MemberControls {
        edit_role: manage_members && by_role(true),
        remove: manage_members && !member_is_primary && !member_is_viewer && by_role(false),
        transfer: manage_members && viewer_is_primary && !member_is_primary,
    }
}

pub fn policy_to_save(
    current: &Policy,
    allow_link: bool,
    allow_public: bool,
    retention: &str,
    require_sso: bool,
    caps: Caps,
) -> Policy {
    let mut scopes = vec!["restricted".to_owned(), "workspace".to_owned()];
    if allow_link {
        scopes.push("link".into());
    }
    if allow_public {
        scopes.push("public".into());
    }
    Policy {
        allowed_share_scopes: scopes,
        retention_days: if caps.retention {
            retention.trim().parse().ok()
        } else {
            current.retention_days
        },
        require_sso: if caps.sso {
            require_sso
        } else {
            current.require_sso
        },
        ..current.clone()
    }
}

fn valid_slug(slug: &str) -> bool {
    (3..=63).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Busy {
    Invite,
    Role,
    Remove,
    CancelInvite,
    Resend,
    Transfer,
    Respond,
    Rename,
    Logo,
    Leave,
    Delete,
    Policy,
    Domain,
    Scim,
    Slug,
    AutoJoin,
    Billing,
}

#[derive(Clone)]
enum Dialog {
    Invite,
    Remove(Member),
    CancelInvite(Invitation),
    Transfer(Member),
    AcceptTransfer,
    Delete,
    Leave,
}

#[derive(Clone, PartialEq)]
enum Menu {
    Role(Arc<str>),
    Member(Arc<str>),
    Invitation(Arc<str>),
}

struct PolicyForm {
    allow_link: bool,
    allow_public: bool,
    require_sso: bool,
    retention: Entity<TextInput>,
    domain: Entity<TextInput>,
    scim: Entity<TextInput>,
}

struct SlugForm {
    input: Entity<TextInput>,
    current: String,
    checked: Option<(
        String,
        Option<std::result::Result<SlugAvailability, String>>,
    )>,
    error: Option<String>,
}

struct Panel {
    workspace: MyWorkspace,
    generation: u64,
    access: Load<Access>,
    members: Load<Arc<[Member]>>,
    ownership: Load<Arc<[OwnershipRequest]>>,
    invitations: Arc<[Invitation]>,
    usage: Option<Usage>,
    policy: Option<Policy>,
    policy_form: Option<PolicyForm>,
    policy_error: Option<String>,
    domain_claim: Option<client::DomainClaim>,
    auto_join: Load<AutoJoin>,
    auto_join_error: Option<String>,
    domains: Load<Arc<[client::Domain]>>,
    domain_loads: u64,
    records: Vec<client::DomainClaim>,
    new_domain: Entity<TextInput>,
    name: Entity<TextInput>,
    name_base: Arc<str>,
    name_held: Option<String>,
    invite_email: Entity<TextInput>,
    slug: Option<SlugForm>,
    menu: Option<Menu>,
    dialog: Option<Dialog>,
    busy: Option<Busy>,
    rename_waiting: bool,
    dialog_error: Option<String>,
    subscriptions: Vec<Subscription>,
    blur: Option<Subscription>,
}

impl Panel {
    fn typed_name(&self, cx: &App) -> String {
        self.name.read(cx).buffer.text.trim().to_owned()
    }

    fn renaming(&self) -> bool {
        self.busy == Some(Busy::Rename)
    }

    fn discard_name_edit(&mut self, cx: &mut App) {
        if !self.renaming() {
            self.name_base = self.workspace.name.clone();
        }
        self.name_held = None;
        self.rename_waiting = false;
        let name = self.name_base.to_string();
        self.name.update(cx, |input, cx| input.set_text(name, cx));
    }

    fn follow_saved_name(&mut self, cx: &mut App) {
        let name = self.name.read(cx);
        if self.renaming() || has_marked_text(name) || self.name_base == self.workspace.name {
            return;
        }
        if *name.buffer.text == *self.name_base {
            self.discard_name_edit(cx);
        } else if *name.buffer.text == *self.workspace.name {
            self.name_base = self.workspace.name.clone();
        }
    }

    fn unsaved_name(&self, cx: &App) -> Option<(String, Arc<str>)> {
        let draft = self.typed_name(cx);
        let base = if self.renaming() {
            &self.workspace.name
        } else {
            &self.name_base
        };
        let edited = !draft.is_empty() && *draft != **base && *draft != *self.workspace.name;
        edited.then(|| (draft, base.clone()))
    }

    fn can_rename(&self) -> bool {
        let access = self.access.as_ref().and_then(|access| access.as_ref().ok());
        Caps::new(self.workspace.role, access).manage_workspace
    }

    fn keep_record(&mut self, claim: client::DomainClaim) {
        if let Some(Ok(domains)) = &self.domains {
            let claimed = client::Domain {
                domain: claim.domain.clone(),
                verified: claim.verified,
            };
            let listed = domains.iter().any(|domain| domain.domain == claim.domain);
            let updated = domains.iter().map(|domain| {
                if domain.domain == claim.domain {
                    claimed.clone()
                } else {
                    domain.clone()
                }
            });
            let added = (!listed).then(|| claimed.clone());
            self.domains = Some(Ok(updated.chain(added).collect()));
        }
        self.records.retain(|record| record.domain != claim.domain);
        self.records.push(claim);
    }
}

pub struct TeamsView {
    calls: Arc<dyn CloudCalls>,
    user: Option<(Arc<str>, Option<Arc<str>>)>,
    workspaces: Load<Arc<[MyWorkspace]>>,
    invitations: Arc<[MyInvitation]>,
    responding: Option<Arc<str>>,
    selected: Option<Arc<str>>,
    creating: bool,
    create_name: Entity<TextInput>,
    create_busy: bool,
    create_error: Option<String>,
    panel: Option<Panel>,
    name_drafts: HashMap<Arc<str>, (String, Arc<str>)>,
    generation: u64,
    advanced: bool,
    dialog_focus: FocusHandle,
    return_focus: Option<Option<FocusHandle>>,
    menu_focus: FocusHandle,
    reveal: Option<FocusHandle>,
    scroll: ScrollHandle,
    refreshing: Task<()>,
    _subscriptions: Vec<Subscription>,
    _poll: Task<()>,
}

impl EventEmitter<PlanRequired> for TeamsView {}

impl TeamsView {
    pub fn new(calls: Arc<dyn CloudCalls>, cx: &mut Context<Self>) -> Self {
        let create_name = cx.new(|cx| TextInput::new(i18n::t("Acme", cx), cx).inline());
        let subscriptions = vec![
            cx.subscribe(&create_name, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Submitted) {
                    this.create(cx);
                }
                cx.notify();
            }),
            cx.observe_global::<i18n::LocaleState>(|this, cx| {
                let acme = i18n::t("Acme", cx);
                this.create_name
                    .update(cx, |input, _| input.set_placeholder(acme));
                if let Some(retention) = this
                    .panel
                    .as_ref()
                    .and_then(|panel| panel.policy_form.as_ref())
                    .map(|form| form.retention.clone())
                {
                    let keep_forever = i18n::t("Keep forever", cx);
                    retention.update(cx, |input, _| input.set_placeholder(keep_forever));
                }
                cx.notify();
            }),
            cx.observe_global::<account::Account>(|this, cx| {
                if this.user != viewer(cx) {
                    this.user = viewer(cx);
                    this.panel = None;
                    this.name_drafts.clear();
                    this.invitations = Arc::from([]);
                    this.refreshing = Task::ready(());
                    this.selected = None;
                    this.workspaces = None;
                    this.refresh(cx);
                }
            }),
        ];
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let polled = this.update(cx, |this, cx| {
                    if this.refreshing.is_ready() {
                        this.refresh(cx);
                    }
                });
                if polled.is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            calls,
            user: viewer(cx),
            workspaces: None,
            invitations: Arc::from([]),
            responding: None,
            selected: None,
            creating: false,
            create_name,
            create_busy: false,
            create_error: None,
            panel: None,
            name_drafts: HashMap::new(),
            generation: 0,
            advanced: false,
            dialog_focus: cx.focus_handle(),
            return_focus: None,
            menu_focus: cx.focus_handle(),
            reveal: None,
            scroll: ScrollHandle::new(),
            refreshing: Task::ready(()),
            _subscriptions: subscriptions,
            _poll: poll,
        };
        this.refresh(cx);
        this
    }

    pub fn open_advanced(&mut self, cx: &mut Context<Self>) {
        if !self.advanced {
            self.advanced = true;
            cx.notify();
        }
    }

    pub fn set_scroll(&mut self, scroll: ScrollHandle) {
        self.scroll = scroll;
    }

    pub fn has_unsaved(&self) -> bool {
        self.create_busy
            || self
                .panel
                .as_ref()
                .is_some_and(|panel| panel.busy.is_some())
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.user.is_none() {
            return;
        }
        let calls = self.calls.clone();
        self.refreshing = cx.spawn(async move |this, cx| {
            let (workspaces, invitations) = futures::join!(
                client::list_my_workspaces(&*calls),
                client::list_my_invitations(&*calls)
            );
            let _ = this.update(cx, |this, cx| {
                if let Ok(invitations) = invitations {
                    this.invitations = invitations.into();
                }
                match workspaces {
                    Ok(workspaces) => this.workspaces = Some(Ok(workspaces.into())),
                    Err(error) if this.workspaces.is_none() => {
                        this.workspaces = Some(Err(error.to_string()))
                    }
                    Err(_) => {}
                }
                this.sync_panel(cx);
                cx.notify();
            });
        });
        if self.panel.is_some() {
            self.load_panel(cx);
        }
    }

    pub fn select_workspace(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        if self.has_unsaved() {
            return;
        }
        self.creating = false;
        self.selected = Some(id);
        self.sync_panel(cx);
        cx.notify();
    }

    fn selected_workspace(&self) -> Option<MyWorkspace> {
        if self.creating {
            return None;
        }
        let workspaces = self.workspaces.as_ref()?.as_ref().ok()?;
        workspaces
            .iter()
            .find(|workspace| Some(&workspace.id) == self.selected.as_ref())
            .or_else(|| workspaces.first())
            .cloned()
    }

    fn sync_panel(&mut self, cx: &mut Context<Self>) {
        let workspace = self.selected_workspace();
        if let Some(panel) = &mut self.panel
            && let Some(workspace) = &workspace
            && panel.workspace.id == workspace.id
        {
            panel.workspace = workspace.clone();
            panel.follow_saved_name(cx);
            return;
        }
        if let Some(panel) = self.panel.take()
            && let Some(draft) = panel.unsaved_name(cx)
        {
            self.name_drafts.insert(panel.workspace.id, draft);
        }
        let Some(workspace) = workspace else {
            return;
        };
        self.generation += 1;
        let (name_held, name_base) = self
            .name_drafts
            .remove(&workspace.id)
            .filter(|(draft, _)| **draft != *workspace.name)
            .map_or_else(
                || (None, workspace.name.clone()),
                |(draft, base)| (Some(draft), base),
            );
        let name = cx.new(|cx| {
            let mut input = TextInput::new("", cx).inline();
            let shown = name_held
                .clone()
                .unwrap_or_else(|| workspace.name.to_string());
            input.set_text(shown, cx);
            input
        });
        let invite_email = cx.new(|cx| TextInput::new("teammate@company.com", cx).inline());
        invite_email.focus_handle(cx).tab_stop(true);
        let new_domain = cx.new(|cx| TextInput::new("company.com", cx).inline());
        let subscriptions = vec![
            cx.subscribe(&new_domain, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Submitted) {
                    this.add_domain(cx);
                }
                cx.notify();
            }),
            cx.subscribe(&name, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submitted => this.submit_rename(cx),
                InputEvent::Changed => {
                    if let Some(panel) = &mut this.panel {
                        panel.rename_waiting = false;
                    }
                }
                InputEvent::Rejected => {}
            }),
            cx.subscribe(&invite_email, |this, _, event: &InputEvent, cx| {
                match event {
                    InputEvent::Submitted => this.invite(cx),
                    InputEvent::Changed => {
                        if let Some(panel) = &mut this.panel {
                            panel.dialog_error = None;
                        }
                    }
                    InputEvent::Rejected => {}
                }
                cx.notify();
            }),
        ];
        let slug = workspace
            .share_slug
            .as_deref()
            .unwrap_or_default()
            .to_owned();
        self.panel = Some(Panel {
            workspace,
            generation: self.generation,
            access: None,
            members: None,
            ownership: None,
            invitations: Arc::from([]),
            usage: None,
            policy: None,
            policy_form: None,
            policy_error: None,
            domain_claim: None,
            auto_join: None,
            auto_join_error: None,
            domains: None,
            domain_loads: 0,
            records: Vec::new(),
            new_domain,
            name,
            name_base,
            name_held,
            invite_email,
            slug: Some(SlugForm {
                input: cx.new(|cx| {
                    let mut input = TextInput::new("company", cx).inline();
                    input.set_text(slug.clone(), cx);
                    input
                }),
                current: slug,
                checked: None,
                error: None,
            }),
            menu: None,
            dialog: None,
            busy: None,
            dialog_error: None,
            subscriptions,
            blur: None,
            rename_waiting: false,
        });
        if let Some(slug) = self.panel.as_ref().and_then(|panel| panel.slug.as_ref()) {
            let input = slug.input.clone();
            let subscription = cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                match event {
                    InputEvent::Changed => this.slug_changed(cx),
                    InputEvent::Submitted => this.save_slug(cx),
                    InputEvent::Rejected => {}
                }
                cx.notify();
            });
            if let Some(panel) = &mut self.panel {
                panel.subscriptions.push(subscription);
            }
        }
        self.load_panel(cx);
    }

    fn load_panel(&mut self, cx: &mut Context<Self>) {
        let viewer = self.viewer_id();
        let Some(panel) = &mut self.panel else {
            return;
        };
        let calls = self.calls.clone();
        let id = panel.workspace.id.clone();
        let role = panel.workspace.role;
        let primary = viewer.as_ref() == Some(&panel.workspace.owner_user_id);
        let generation = panel.generation;
        panel.domain_loads += 1;
        let domain_load = panel.domain_loads;
        cx.spawn(async move |this, cx| {
            let (access, members, ownership) = futures::join!(
                client::access(&*calls, &id),
                client::members(&*calls, &id),
                client::ownership_requests(&*calls, &id)
            );
            let caps = Caps::new(role, access.as_ref().ok());
            let invitations = if caps.manager {
                client::invitations(&*calls, &id).await.ok()
            } else {
                None
            };
            let usage = if caps.view_usage {
                client::usage(&*calls, &id).await.ok()
            } else {
                None
            };
            let policy = if caps.manage_policies {
                client::policy(&*calls, &id).await.ok()
            } else {
                None
            };
            let (auto_join, domains) = if primary && caps.manage_members {
                let (auto_join, domains) = futures::join!(
                    client::auto_join(&*calls, &id),
                    client::domains(&*calls, &id)
                );
                (Some(auto_join), Some(domains))
            } else {
                (None, None)
            };
            let _ = this.update(cx, |this, cx| {
                let Some(panel) = this.panel.as_mut().filter(|p| p.generation == generation) else {
                    return;
                };
                let text = |error: desktop_runtime::ServiceError| error.to_string();
                if access.is_ok() || panel.access.is_none() {
                    panel.access = Some(access.map_err(text));
                }
                if members.is_ok() || panel.members.is_none() {
                    panel.members = Some(members.map(Into::into).map_err(text));
                }
                if ownership.is_ok() || panel.ownership.is_none() {
                    panel.ownership = Some(ownership.map(Into::into).map_err(text));
                }
                if let Some(invitations) = invitations {
                    panel.invitations = invitations.into();
                }
                let listed = match &panel.menu {
                    Some(Menu::Role(id) | Menu::Member(id)) => {
                        panel.members.as_ref().is_some_and(|members| {
                            members.as_ref().is_ok_and(|members| {
                                members.iter().any(|member| member.user_id == *id)
                            })
                        })
                    }
                    Some(Menu::Invitation(id)) => panel
                        .invitations
                        .iter()
                        .any(|invitation| invitation.invitation_id == *id),
                    None => false,
                };
                if !listed {
                    panel.menu = None;
                }
                if usage.is_some() {
                    panel.usage = usage;
                }
                if let Some(policy) = policy {
                    if panel.policy_form.is_none() {
                        panel.policy_form = Some(policy_form(&policy, cx));
                    }
                    panel.policy = Some(policy);
                }
                if let Some(auto_join) = auto_join {
                    panel.auto_join = Some(auto_join.map_err(text));
                }
                if let Some(domains) = domains
                    && domain_load == panel.domain_loads
                    && (domains.is_ok() || panel.domains.is_none())
                {
                    panel.domains = Some(domains.map(Into::into).map_err(text));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn viewer_id(&self) -> Option<Arc<str>> {
        self.user.as_ref().map(|(id, _)| id.clone())
    }

    fn mutate<T: 'static>(
        &mut self,
        busy: Busy,
        work: impl Future<Output = Result<T>> + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &mut self.panel else {
            return;
        };
        if panel.busy.is_some() {
            return;
        }
        panel.busy = Some(busy);
        panel.dialog_error = None;
        panel.menu = None;
        let generation = panel.generation;
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(panel) = this.panel.as_mut().filter(|p| p.generation == generation) else {
                    return;
                };
                let renaming = panel.busy.take() == Some(Busy::Rename);
                match result {
                    Ok(value) => {
                        done(this, value, cx);
                        this.refresh(cx);
                    }
                    Err(error) => {
                        if panel.dialog.is_some() && !renaming {
                            panel.dialog_error = Some(error.to_string());
                        } else {
                            toasts::localized_error(crate::i18n::service_error(&error, cx), cx);
                        }
                    }
                }
                this.send_waiting_rename(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn workspace_call(
        &mut self,
        busy: Busy,
        rpc: &'static str,
        body: serde_json::Value,
        done: impl FnOnce(&mut Self, (), &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let calls = self.calls.clone();
        self.mutate(
            busy,
            async move { client::call(&*calls, rpc, body).await },
            done,
            cx,
        );
    }

    fn close_dialog(this: &mut Self, _: (), _: &mut Context<Self>) {
        if let Some(panel) = &mut this.panel {
            panel.dialog = None;
        }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        let name = self.create_name.read(cx).buffer.text.trim().to_owned();
        if name.is_empty() || self.create_busy || !account::is_pro(cx) {
            return;
        }
        self.create_busy = true;
        self.create_error = None;
        let calls = self.calls.clone();
        cx.spawn(async move |this, cx| {
            let result = client::create_workspace(&*calls, &name).await;
            let _ = this.update(cx, |this, cx| {
                this.create_busy = false;
                match result {
                    Ok(id) => {
                        this.creating = false;
                        this.selected = Some(id);
                        this.create_name
                            .update(cx, |input, cx| input.set_text(String::new(), cx));
                        this.calls.refresh_account(cx);
                        this.refresh(cx);
                    }
                    Err(error) => this.create_error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn respond(&mut self, invitation: MyInvitation, accept: bool, cx: &mut Context<Self>) {
        if self.responding.is_some() {
            return;
        }
        self.responding = Some(invitation.invitation_id.clone());
        let calls = self.calls.clone();
        cx.spawn(async move |this, cx| {
            let result = if accept {
                client::accept_invitation(&*calls, &invitation.invitation_id)
                    .await
                    .map(Some)
            } else {
                client::call(
                    &*calls,
                    "decline_my_workspace_invitation",
                    json!({"p_invitation_id": invitation.invitation_id.as_ref()}),
                )
                .await
                .map(|()| None)
            };
            let _ = this.update(cx, |this, cx| {
                this.responding = None;
                match result {
                    Ok(joined) => {
                        if let Some(workspace) = joined {
                            this.creating = false;
                            this.selected = Some(workspace);
                            this.calls.refresh_account(cx);
                            let (message, locale) = i18n::tf_resolved(
                                "Joined {0}",
                                &[("0", invitation.workspace_name.as_ref())],
                                cx,
                            );
                            toasts::show(toasts::Toast::success(message).locale(locale), cx);
                        }
                        toasts::dismiss(&team_invitations::toast_id(&invitation.invitation_id), cx);
                        this.refresh(cx);
                    }
                    Err(error) => {
                        toasts::localized_error(crate::i18n::service_error(&error, cx), cx)
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn send_waiting_rename(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.panel
            && std::mem::take(&mut panel.rename_waiting)
        {
            self.submit_rename(cx);
        }
    }

    fn submit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.panel else {
            return;
        };
        let draft = panel.typed_name(cx);
        let saved = *draft == *panel.workspace.name && !panel.renaming();
        if draft.is_empty() || saved || *draft == *panel.name_base {
            panel.discard_name_edit(cx);
            return;
        }
        if panel.busy.is_some() {
            panel.rename_waiting = true;
            return;
        }
        if !panel.can_rename() {
            panel.name_held = Some(draft);
            return;
        }
        panel.name_held = None;
        let name: Arc<str> = draft.into();
        panel.name_base = name.clone();
        let generation = panel.generation;
        let id = panel.workspace.id.clone();
        let user = self.user.clone();
        let calls = self.calls.clone();
        let rename = cx.spawn(async move |this, cx| {
            let body = json!({"p_workspace_id": id.as_ref(), "p_name": name.as_ref()});
            let result = client::call(&*calls, "rename_workspace", body).await;
            let _ = this.update(cx, |this, cx| {
                let here = this.panel.as_mut().filter(|p| p.generation == generation);
                if result.is_err() {
                    if let Some(panel) = here {
                        panel.name_base = panel.workspace.name.clone();
                    }
                } else if this.user == user {
                    let elsewhere = here.is_none();
                    this.renamed(&id, name, cx);
                    if elsewhere {
                        this.refresh(cx);
                    }
                }
            });
            result
        });
        self.mutate(Busy::Rename, rename, |_, (), _| {}, cx);
    }

    fn renamed(&mut self, id: &Arc<str>, name: Arc<str>, cx: &mut Context<Self>) {
        if let Some((draft, _)) = self.name_drafts.get(id)
            && **draft == *name
        {
            self.name_drafts.remove(id);
        }
        if let Some(Ok(workspaces)) = &mut self.workspaces
            && let Some(workspace) = Arc::make_mut(workspaces)
                .iter_mut()
                .find(|workspace| workspace.id == *id)
        {
            workspace.name = name.clone();
        }
        if let Some(panel) = &mut self.panel
            && panel.workspace.id == *id
        {
            panel.workspace.name = name;
            panel.follow_saved_name(cx);
        }
        self.calls.refresh_account(cx);
    }

    fn leave_name(&mut self, cx: &mut Context<Self>) {
        if self
            .panel
            .as_ref()
            .is_some_and(|panel| panel.name_held.as_ref() != Some(&panel.typed_name(cx)))
        {
            self.submit_rename(cx);
        }
    }

    fn set_logo(&mut self, logo: Option<String>, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let id = panel.workspace.id.clone();
        self.workspace_call(
            Busy::Logo,
            "set_workspace_logo",
            json!({"p_workspace_id": id.as_ref(), "p_logo_data": logo}),
            |_, (), _| {},
            cx,
        );
    }

    fn pick_logo(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let encoded = cx
                .background_spawn(async move { logo_data_url(&std::fs::read(path)?) })
                .await;
            let _ = this.update(cx, |this, cx| match encoded {
                Ok(url) => this.set_logo(Some(url), cx),
                Err(error) => tracing::error!(%error, "could not process the workspace logo"),
            });
        })
        .detach();
    }

    fn invite(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let email = panel.invite_email.read(cx).buffer.text.trim().to_owned();
        if email.is_empty() {
            return;
        }
        let input = panel.invite_email.clone();
        self.deliver(Busy::Invite, email, Some(input), cx);
    }

    fn deliver(
        &mut self,
        busy: Busy,
        email: String,
        input: Option<Entity<TextInput>>,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &self.panel else {
            return;
        };
        let calls = self.calls.clone();
        let id = panel.workspace.id.clone();
        let name = panel.workspace.name.clone();
        let sender = self
            .user
            .as_ref()
            .and_then(|(_, email)| email.clone())
            .map_or_else(|| "An Anarlog user".to_owned(), |email| email.to_string());
        self.mutate(
            busy,
            async move { client::deliver_invitation(&*calls, &id, &name, &email, &sender).await },
            move |this, delivery, cx| {
                if let Some(input) = input {
                    input.update(cx, |input, cx| input.set_text(String::new(), cx));
                    Self::close_dialog(this, (), cx);
                }
                let message = i18n::t_resolved(
                    match delivery {
                        Delivery::Email => "Invitation sent.",
                        Delivery::Clipboard => "Email unavailable. Invite link copied instead.",
                    },
                    cx,
                );
                toasts::show(
                    toasts::Toast::success(message.text).locale(message.locale),
                    cx,
                );
            },
            cx,
        );
    }

    fn set_role(&mut self, user: Arc<str>, role: Role, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let id = panel.workspace.id.clone();
        self.workspace_call(
            Busy::Role,
            "set_workspace_membership_role",
            json!({"p_workspace_id": id.as_ref(), "p_user_id": user.as_ref(), "p_role": role.as_str()}),
            |this, (), cx| this.calls.refresh_account(cx),
            cx,
        );
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let Some(dialog) = panel.dialog.clone() else {
            return;
        };
        let id = panel.workspace.id.clone();
        let workspace = json!(id.as_ref());
        let request = panel
            .ownership
            .as_ref()
            .and_then(|requests| requests.as_ref().ok())
            .and_then(|requests| requests.first().cloned());
        match dialog {
            Dialog::Invite => self.invite(cx),
            Dialog::Remove(member) => self.workspace_call(
                Busy::Remove,
                "revoke_workspace_membership",
                json!({"p_workspace_id": workspace, "p_user_id": member.user_id.as_ref()}),
                Self::close_dialog,
                cx,
            ),
            Dialog::CancelInvite(invitation) => self.workspace_call(
                Busy::CancelInvite,
                "revoke_workspace_invitation",
                json!({"p_invitation_id": invitation.invitation_id.as_ref()}),
                Self::close_dialog,
                cx,
            ),
            Dialog::Transfer(member) => self.workspace_call(
                Busy::Transfer,
                "transfer_workspace_ownership",
                json!({"p_workspace_id": workspace, "p_user_id": member.user_id.as_ref()}),
                Self::close_dialog,
                cx,
            ),
            Dialog::AcceptTransfer => {
                if let Some(request) = request {
                    self.respond_transfer(&request, "accept", cx)
                }
            }
            Dialog::Delete => self.workspace_call(
                Busy::Delete,
                "delete_workspace",
                json!({"p_workspace_id": workspace}),
                Self::left,
                cx,
            ),
            Dialog::Leave => self.workspace_call(
                Busy::Leave,
                "leave_workspace",
                json!({"p_workspace_id": workspace}),
                Self::left,
                cx,
            ),
        }
    }

    fn left(this: &mut Self, _: (), cx: &mut Context<Self>) {
        this.selected = None;
        this.panel = None;
        this.calls.refresh_account(cx);
    }

    fn respond_transfer(
        &mut self,
        request: &OwnershipRequest,
        action: &'static str,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &self.panel else {
            return;
        };
        let id = panel.workspace.id.clone();
        self.workspace_call(
            Busy::Respond,
            "respond_workspace_ownership_request",
            json!({"p_workspace_id": id.as_ref(), "p_request_id": request.id.as_ref(), "p_action": action}),
            |this, (), cx| {
                Self::close_dialog(this, (), cx);
                this.calls.refresh_account(cx);
            },
            cx,
        );
    }

    fn open_billing(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let seats = panel
            .access
            .as_ref()
            .and_then(|access| access.as_ref().ok())
            .map_or(1, |access| access.used_seats.max(1));
        let params = vec![
            ("workspace_id", panel.workspace.id.to_string()),
            ("period", "monthly".to_owned()),
            ("quantity", seats.to_string()),
        ];
        let open = self.calls.open_web("/app/team-checkout", params, None);
        self.mutate(Busy::Billing, open, |_, (), _| {}, cx);
    }

    fn auto_join_task<T: 'static>(
        &mut self,
        busy: Busy,
        work: impl Future<Output = Result<T>> + 'static,
        done: impl FnOnce(&mut Panel, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.panel.as_mut().filter(|panel| panel.busy.is_none()) else {
            return;
        };
        panel.auto_join_error = None;
        panel.busy = Some(busy);
        let generation = panel.generation;
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(panel) = this.panel.as_mut().filter(|p| p.generation == generation) else {
                    return;
                };
                panel.busy = None;
                match result {
                    Ok(value) => done(panel, value, cx),
                    Err(error) => panel.auto_join_error = Some(error.to_string()),
                }
                this.load_panel(cx);
                this.send_waiting_rename(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn set_auto_join(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let no_domains = panel
            .domains
            .as_ref()
            .and_then(|domains| domains.as_ref().ok())
            .is_some_and(|domains| domains.is_empty());
        let first = panel
            .auto_join
            .as_ref()
            .and_then(|setting| setting.as_ref().ok())
            .and_then(|setting| setting.domain.clone())
            .filter(|_| enabled && no_domains);
        let id = panel.workspace.id.clone();
        let calls = self.calls.clone();
        self.auto_join_task(
            Busy::AutoJoin,
            async move {
                client::call(
                    &*calls,
                    "set_workspace_email_auto_join",
                    json!({"p_workspace_id": id.as_ref(), "p_enabled": enabled}),
                )
                .await?;
                match first {
                    Some(domain) => client::verify_domain(&*calls, &id, &domain).await.map(Some),
                    None => Ok(None),
                }
            },
            |panel, claim, _| {
                if let Some(claim) = claim {
                    panel.keep_record(claim);
                }
            },
            cx,
        );
    }

    fn verify_auto_join_domain(&mut self, domain: Arc<str>, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let id = panel.workspace.id.clone();
        let calls = self.calls.clone();
        self.auto_join_task(
            Busy::Domain,
            async move { client::verify_domain(&*calls, &id, &domain).await },
            |panel, claim, _| panel.keep_record(claim),
            cx,
        );
    }

    fn add_domain(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let domain = panel.new_domain.read(cx).buffer.text.trim().to_lowercase();
        if domain.is_empty() {
            return;
        }
        let id = panel.workspace.id.clone();
        let calls = self.calls.clone();
        let submitted = domain.clone();
        self.auto_join_task(
            Busy::Domain,
            async move { client::verify_domain(&*calls, &id, &domain).await },
            move |panel, claim, cx| {
                panel.new_domain.update(cx, |input, cx| {
                    if input.buffer.text.trim().to_lowercase() == submitted {
                        input.set_text(String::new(), cx);
                    }
                });
                panel.keep_record(claim);
            },
            cx,
        );
    }

    fn remove_domain(&mut self, domain: Arc<str>, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let id = panel.workspace.id.clone();
        let calls = self.calls.clone();
        self.auto_join_task(
            Busy::Domain,
            async move {
                client::call(
                    &*calls,
                    "remove_workspace_domain",
                    json!({"p_workspace_id": id.as_ref(), "p_domain": domain.as_ref()}),
                )
                .await
                .map(|()| domain)
            },
            |panel, domain, _| {
                panel.records.retain(|record| record.domain != domain);
                if let Some(Ok(domains)) = &panel.domains {
                    let kept = domains.iter().filter(|kept| kept.domain != domain);
                    panel.domains = Some(Ok(kept.cloned().collect()));
                }
            },
            cx,
        );
    }

    fn save_policy(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.panel else {
            return;
        };
        let (Some(policy), Some(form)) = (&panel.policy, &panel.policy_form) else {
            return;
        };
        let caps = Caps::new(
            panel.workspace.role,
            panel
                .access
                .as_ref()
                .and_then(|access| access.as_ref().ok()),
        );
        let next = policy_to_save(
            policy,
            form.allow_link,
            form.allow_public,
            &form.retention.read(cx).buffer.text,
            form.require_sso,
            caps,
        );
        panel.policy_error = None;
        let id = panel.workspace.id.clone();
        let calls = self.calls.clone();
        self.mutate(
            Busy::Policy,
            async move {
                let result = client::set_policy(&*calls, &id, &next).await;
                Ok(result.err().map(|error| error.to_string()))
            },
            |this, error, _| {
                if let Some(panel) = &mut this.panel {
                    panel.policy_error = error;
                }
            },
            cx,
        );
    }

    fn claim_domain(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let Some(form) = &panel.policy_form else {
            return;
        };
        let domain = form.domain.read(cx).buffer.text.trim().to_owned();
        if domain.is_empty() {
            return;
        }
        let id = panel.workspace.id.clone();
        let calls = self.calls.clone();
        self.mutate(
            Busy::Domain,
            async move { client::verify_domain(&*calls, &id, &domain).await },
            |this, claim, _| {
                if let Some(panel) = &mut this.panel {
                    panel.domain_claim = Some(claim);
                }
            },
            cx,
        );
    }

    fn save_scim(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else {
            return;
        };
        let Some(form) = &panel.policy_form else {
            return;
        };
        let domain = form.domain.read(cx).buffer.text.trim().to_owned();
        let token = form.scim.read(cx).buffer.text.trim().to_owned();
        if domain.is_empty() || token.len() < 32 {
            return;
        }
        let id = panel.workspace.id.clone();
        let scim = form.scim.clone();
        self.workspace_call(
            Busy::Scim,
            "rotate_workspace_scim_token",
            json!({"p_workspace_id": id.as_ref(), "p_domain": domain, "p_token": token}),
            move |_, (), cx| scim.update(cx, |input, cx| input.set_text(String::new(), cx)),
            cx,
        );
    }

    fn slug_value(&self, cx: &App) -> Option<String> {
        let slug = self.panel.as_ref()?.slug.as_ref()?;
        Some(slug.input.read(cx).buffer.text.trim().to_lowercase())
    }

    fn slug_changed(&mut self, cx: &mut Context<Self>) {
        let Some(value) = self.slug_value(cx) else {
            return;
        };
        let Some(panel) = &mut self.panel else {
            return;
        };
        let Some(slug) = &mut panel.slug else {
            return;
        };
        slug.error = None;
        if !valid_slug(&value) || value == slug.current {
            slug.checked = None;
            return;
        }
        slug.checked = Some((value.clone(), None));
        let calls = self.calls.clone();
        let id = panel.workspace.id.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let still = this
                .update(cx, |this, cx| {
                    this.slug_value(cx).as_deref() == Some(&value)
                })
                .unwrap_or(false);
            if !still {
                return;
            }
            let result = client::slug_availability(&*calls, &id, &value).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(slug) = this.panel.as_mut().and_then(|p| p.slug.as_mut())
                    && slug
                        .checked
                        .as_ref()
                        .is_some_and(|(checked, _)| *checked == value)
                {
                    slug.checked = Some((value, Some(result.map_err(|error| error.to_string()))));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn slug_status(&self, cx: &App) -> Option<SlugStatus> {
        let value = self.slug_value(cx)?;
        let slug = self.panel.as_ref()?.slug.as_ref()?;
        Some(if value.is_empty() {
            return None;
        } else if !valid_slug(&value) {
            SlugStatus::Invalid
        } else if value == slug.current {
            SlugStatus::Current
        } else {
            match &slug.checked {
                Some((checked, Some(Ok(answer)))) if *checked == value => match answer {
                    SlugAvailability::Available => SlugStatus::Available,
                    SlugAvailability::Taken => SlugStatus::Taken,
                    SlugAvailability::Invalid => SlugStatus::Invalid,
                },
                Some((checked, Some(Err(_)))) if *checked == value => SlugStatus::Error,
                _ => SlugStatus::Checking,
            }
        })
    }

    fn save_slug(&mut self, cx: &mut Context<Self>) {
        let status = self.slug_status(cx);
        let Some(value) = self.slug_value(cx) else {
            return;
        };
        if !valid_slug(&value)
            || matches!(
                status,
                Some(
                    SlugStatus::Current
                        | SlugStatus::Checking
                        | SlugStatus::Taken
                        | SlugStatus::Invalid
                )
            )
        {
            return;
        }
        let Some(panel) = &self.panel else {
            return;
        };
        let id = panel.workspace.id.clone();
        let calls = self.calls.clone();
        self.mutate(
            Busy::Slug,
            async move {
                let value_json = json!({"p_workspace_id": id.as_ref(), "p_slug": value});
                let result = calls.rpc("set_workspace_share_slug", value_json).await;
                Ok(result.map_err(|error| error.to_string()).and_then(|value| {
                    value[0]["workspace_share_slug"]
                        .as_str()
                        .map(String::from)
                        .ok_or_else(|| "Workspace request failed".to_owned())
                }))
            },
            |this, saved, cx| {
                if let Some(slug) = this.panel.as_mut().and_then(|p| p.slug.as_mut()) {
                    match saved {
                        Ok(saved) => {
                            slug.current = saved.clone();
                            slug.checked = None;
                            slug.input.update(cx, |input, cx| input.set_text(saved, cx));
                        }
                        Err(error) => slug.error = Some(error),
                    }
                }
            },
            cx,
        );
    }

    fn open_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.panel {
            panel.menu = (panel.menu.as_ref() != Some(&menu)).then_some(menu);
            cx.notify();
        }
    }

    fn open_dialog(&mut self, dialog: Dialog, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.panel {
            panel.menu = None;
            panel.dialog_error = None;
            panel.dialog = Some(dialog);
            cx.notify();
        }
    }

    fn cancel_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.panel
            && panel.busy.is_none()
        {
            panel.dialog = None;
            cx.notify();
        }
    }

    fn focus_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.panel.as_ref().filter(|_| self.return_focus.is_none()) else {
            return;
        };
        let focus = match panel.dialog {
            None => return,
            Some(Dialog::Invite) => panel.invite_email.focus_handle(cx),
            Some(_) => self.dialog_focus.clone(),
        };
        self.return_focus = Some(window.focused(cx));
        focus.focus(window, cx);
    }

    fn restore_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(previous) = self.return_focus.take() else {
            return;
        };
        if self.dialog_focus.contains_focused(window, cx) {
            match previous.filter(|focus| focus.is_rendered(window)) {
                Some(focus) => focus.focus(window, cx),
                None => window.blur(cx),
            }
        }
    }

    fn dialog_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.panel.as_ref().filter(|panel| panel.dialog.is_some()) else {
            return;
        };
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        let email = &panel.invite_email;
        let composing =
            email.focus_handle(cx).is_focused(window) && has_marked_text(email.read(cx));
        match event.keystroke.key.as_str() {
            "escape" | "tab" if composing => {}
            "escape" => self.cancel_dialog(cx),
            "tab" => step_focus_within(&self.dialog_focus, modifiers.shift, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn end_compositions(&self, window: &Window, cx: &mut Context<Self>) {
        let left = self
            .fields()
            .filter(|input| {
                !input.focus_handle(cx).is_focused(window) && input.read(cx).buffer.marked.is_some()
            })
            .cloned()
            .collect::<Vec<_>>();
        for input in left {
            input.update(cx, |input, cx| {
                input.buffer.unmark();
                cx.notify();
            });
        }
    }

    fn page_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        let menu_open = self
            .panel
            .as_ref()
            .is_some_and(|panel| panel.menu.is_some());
        match event.keystroke.key.as_str() {
            "tab" => self.tab(modifiers.shift, window, cx),
            key @ ("up" | "down") if menu_open => {
                step_focus_within(&self.menu_focus, key == "up", window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    pub fn tab(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.composing(window, cx) {
            return;
        }
        cx.notify();
        if let Some(panel) = &mut self.panel {
            if panel.dialog.is_some() {
                step_focus_within(&self.dialog_focus, back, window, cx);
                return;
            }
            if panel.menu.take().is_some() {
                return;
            }
        }
        if back {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        self.reveal = window.focused(cx);
    }

    fn fields(&self) -> impl Iterator<Item = &Entity<TextInput>> {
        let panel = self.panel.as_ref();
        let policy = panel.and_then(|panel| panel.policy_form.as_ref());
        let slug = panel.and_then(|panel| panel.slug.as_ref());
        std::iter::once(&self.create_name)
            .chain(
                panel
                    .into_iter()
                    .flat_map(|panel| [&panel.name, &panel.new_domain, &panel.invite_email]),
            )
            .chain(slug.map(|slug| &slug.input))
            .chain(
                policy
                    .into_iter()
                    .flat_map(|form| [&form.retention, &form.domain, &form.scim]),
            )
    }

    fn composing(&self, window: &Window, cx: &App) -> bool {
        self.fields().any(|input| {
            input.focus_handle(cx).is_focused(window) && has_marked_text(input.read(cx))
        })
    }

    fn revealed(
        &self,
        focus: &FocusHandle,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        self.reveal.as_ref().filter(|reveal| *reveal == focus)?;
        let view = cx.weak_entity();
        Some(
            div()
                .absolute()
                .inset(px(-24.))
                .child(list::scroll_into_view(self.scroll.clone(), move |cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.reveal = None;
                        cx.notify();
                    });
                })),
        )
    }

    fn field_stop(
        &self,
        field: Div,
        input: &Entity<TextInput>,
        label: &'static str,
        enabled: bool,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let focus = input.focus_handle(cx).tab_stop(enabled);
        input.update(cx, |input, _| input.set_label(label));
        field
            .relative()
            .when(focus.is_focused(window), |field| {
                field.border_color(colors.ring)
            })
            .children(self.revealed(&focus, cx))
    }

    fn tab_stop<E: Accessible + ParentElement + Styled + FluentBuilder>(
        &self,
        element: E,
        id: impl Into<ElementId>,
        enabled: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> E {
        let focus = stop_focus(id, window, cx);
        let ring = colors.ring;
        element
            .relative()
            .track_focus(&focus.clone().tab_stop(enabled))
            .children(self.revealed(&focus, cx))
            .when(
                focus.is_focused(window) && window.last_input_was_keyboard(),
                |element| {
                    element.child(
                        div()
                            .absolute()
                            .inset(px(-3.))
                            .rounded(radius::FULL)
                            .border_2()
                            .border_color(ring),
                    )
                },
            )
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
    }

    fn opener<E: Accessible + ParentElement + Styled + FluentBuilder>(
        &self,
        element: E,
        id: impl Into<ElementId>,
        enabled: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
        open: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> E {
        let id = id.into();
        let focus = stop_focus(id.clone(), window, cx);
        self.tab_stop(element, id, enabled, colors, window, cx)
            .when(enabled, |element| {
                element.on_click(cx.listener(move |this, _, window, cx| {
                    focus.focus(window, cx);
                    open(this, cx);
                }))
            })
    }
}

pub(in crate::product) fn step_focus_within(
    container: &FocusHandle,
    back: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let mut outside = None;
    loop {
        if back {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        if container.contains_focused(window, cx) {
            return;
        }
        let focused = window.focused(cx);
        if focused.is_none() || focused == outside {
            container.focus(window, cx);
            return;
        }
        outside = outside.or(focused);
    }
}

fn has_marked_text(input: &TextInput) -> bool {
    let marked = input.buffer.marked.as_ref();
    marked.is_some_and(|range| !range.is_empty())
}

fn stop_focus(id: impl Into<ElementId>, window: &mut Window, cx: &mut App) -> FocusHandle {
    window
        .use_keyed_state(id, cx, |_, cx| cx.focus_handle())
        .read(cx)
        .clone()
}

fn name_for(msgid: &'static str, person: &str, cx: &App) -> (String, &'static str) {
    let label = i18n::t_resolved(msgid, cx);
    (format!("{}, {person}", label.text), label.locale)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlugStatus {
    Checking,
    Available,
    Taken,
    Invalid,
    Current,
    Error,
}

fn viewer(cx: &App) -> Option<(Arc<str>, Option<Arc<str>>)> {
    account::current(cx)
        .user
        .map(|user| (user.id.clone(), user.email.clone()))
}

fn policy_form(policy: &Policy, cx: &mut Context<TeamsView>) -> PolicyForm {
    let input = |placeholder: SharedString, value: String, cx: &mut Context<TeamsView>| {
        cx.new(|cx| {
            let mut input = TextInput::new(placeholder, cx).inline();
            input.set_text(value, cx);
            input
        })
    };
    let keep_forever = i18n::t("Keep forever", cx);
    PolicyForm {
        allow_link: policy.allowed_share_scopes.iter().any(|s| s == "link"),
        allow_public: policy.allowed_share_scopes.iter().any(|s| s == "public"),
        require_sso: policy.require_sso,
        retention: input(
            keep_forever.into(),
            policy
                .retention_days
                .map(|days| days.to_string())
                .unwrap_or_default(),
            cx,
        ),
        domain: input("company.com".into(), String::new(), cx),
        scim: cx.new(|cx| TextInput::new("", cx).inline().secret()),
    }
}

fn logo_data_url(bytes: &[u8]) -> anyhow::Result<String> {
    use base64::Engine;
    let image = image::load_from_memory(bytes)?;
    let side = image.width().min(image.height());
    anyhow::ensure!(side > 0, "image has no pixels");
    let square = image
        .crop_imm(
            (image.width() - side) / 2,
            (image.height() - side) / 2,
            side,
            side,
        )
        .resize_exact(128, 128, image::imageops::FilterType::Lanczos3);
    let mut png = std::io::Cursor::new(Vec::new());
    square.write_to(&mut png, image::ImageFormat::Png)?;
    let url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png.into_inner())
    );
    anyhow::ensure!(url.len() <= 120_000, "compressed logo is too large");
    Ok(url)
}

pub(super) fn button(
    id: impl Into<gpui::ElementId>,
    label: i18n::LocalizedText,
    variant: Variant,
    small: bool,
    icon: Option<&'static str>,
    enabled: bool,
    colors: &Theme,
) -> Button {
    Button::new(id, variant, colors)
        .when(!small, Button::large)
        .when_some(icon, |button, icon| {
            button.icon(icon, if small { 14. } else { 16. })
        })
        .label(label.text)
        .a11y_disabled_language(!enabled, label.locale)
        .disabled(!enabled)
        .when(enabled, Accessible::a11y_press_when_uncovered)
}

fn waiting_record<'a>(
    domain: &client::Domain,
    records: &'a [client::DomainClaim],
) -> Option<&'a client::DomainClaim> {
    records
        .iter()
        .find(|record| record.domain == domain.domain && !record.verified)
        .filter(|_| !domain.verified)
}

pub(super) fn field(input: &Entity<TextInput>, colors: &Theme) -> Div {
    div()
        .h(px(36.))
        .w_full()
        .px_3()
        .flex()
        .items_center()
        .rounded(radius::FULL)
        .border_1()
        .border_color(colors.input)
        .bg(colors.card)
        .text_sm()
        .child(div().w_full().child(input.clone()))
}

pub(super) fn spinner(size: f32, color: gpui::Hsla) -> gpui::Svg {
    controls::icon("product/LoaderCircleIcon.svg", size, color)
}

pub(super) fn confirm_dialog(
    title: (String, &'static str),
    description: impl Into<SharedString>,
    error: Option<String>,
    confirm: &'static str,
    destructive: bool,
    pending: bool,
    can_confirm: bool,
    on_cancel: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_confirm: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    body: Option<AnyElement>,
    window: &Window,
    focus: &FocusHandle,
    colors: &Theme,
    cx: &App,
) -> AnyElement {
    let description = description.into();
    let cancel = i18n::t_resolved("Cancel", cx);
    let confirm = i18n::t_resolved(confirm, cx);
    let can_confirm = can_confirm && !pending;
    list::modal(
        window,
        list::glass_dialog(*colors)
            .a11y_dialog_language(title.0.clone(), title.1)
            .track_focus(focus)
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .bg(colors.card)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .text_center()
                    .text_size(px(13.))
                    .child(
                        div()
                            .line_height(px(20.))
                            .font(crate::ui::theme::heading_font())
                            .child(title.0),
                    )
                    .when(!description.is_empty(), |view| {
                        view.child(div().w_full().line_height(px(17.7)).child(description))
                    })
                    .when_some(error.clone().filter(|_| body.is_none()), |view, error| {
                        view.child(
                            div()
                                .w_full()
                                .line_height(px(17.7))
                                .text_color(colors.alert_foreground)
                                .child(error),
                        )
                    }),
            )
            .when_some(body, |view, body| {
                view.child(div().child(body).when_some(error, |view, error| {
                    view.child(
                        div()
                            .pt_2()
                            .text_center()
                            .text_xs()
                            .text_color(colors.alert_foreground)
                            .child(error),
                    )
                }))
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        list::dialog_button("dialog-cancel", cancel.text, false, *colors)
                            .a11y_disabled_language(pending, cancel.locale)
                            .tab_index(0)
                            .tab_stop(!pending)
                            .flex_grow_1()
                            .flex_basis(gpui::relative(0.25))
                            .when(pending, |view| view.opacity(0.5))
                            .when(!pending, |view| view.on_click(on_cancel)),
                    )
                    .child(
                        list::dialog_button("dialog-confirm", confirm.text, destructive, *colors)
                            .a11y_disabled_language(!can_confirm, confirm.locale)
                            .tab_index(0)
                            .tab_stop(can_confirm)
                            .flex_grow_1()
                            .flex_basis(gpui::relative(0.25))
                            .when(!can_confirm, |view| view.opacity(0.5))
                            .when(can_confirm, |view| view.on_click(on_confirm)),
                    ),
            )
            .into_any_element(),
    )
}

fn logo_mark(logo: Option<&str>, size: f32, colors: &Theme) -> Div {
    if let Some(logo) = logo {
        return crate::workspace::contacts::avatar::contact_image(logo, "", size);
    }
    div()
        .size(px(size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius::FULL)
        .bg(colors.primary.opacity(0.1))
        .child(controls::icon(
            "product/Building03Icon.svg",
            size / 2.,
            colors.primary,
        ))
}

fn menu_item(
    id: impl Into<gpui::ElementId>,
    icon: Option<&'static str>,
    label: i18n::LocalizedText,
    destructive: bool,
    colors: &Theme,
) -> Stateful<Div> {
    let (color, hover) = if destructive {
        (colors.alert_foreground, colors.alert)
    } else {
        (colors.popover_foreground, colors.accent)
    };
    div()
        .id(id)
        .a11y_menu_item(label.text)
        .a11y_language(label.locale)
        .tab_index(0)
        .relative()
        .w_full()
        .px_3()
        .py(px(6.))
        .flex()
        .items_center()
        .gap_2()
        .rounded(radius::FULL)
        .text_sm()
        .text_color(color)
        .cursor_pointer()
        .hover(|style| style.bg(hover))
        .focus_visible(|style| style.bg(hover))
        .a11y_press_when_uncovered()
        .when_some(icon, |view, icon| {
            view.child(controls::icon(icon, 16., color))
        })
        .child(label.text)
}

fn skeleton(colors: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .children((0..3).map(|_| div().h(px(44.)).rounded(radius::LG).bg(colors.muted)))
}

impl TeamsView {
    fn domain_record(
        &self,
        id: SharedString,
        claim: &client::DomainClaim,
        instructions: &str,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let note = |text: String| {
            div()
                .text_xs()
                .line_height(px(20.))
                .text_color(colors.muted_foreground)
                .child(text)
        };
        if claim.verified {
            return note(i18n::tf("{0} is verified.", &[("0", &claim.domain)], cx)).id(id);
        }
        let rows = [
            ("domain-record-name", "Name", &claim.record_name),
            ("domain-record-value", "Value", &claim.record_value),
        ]
        .map(|(row, label, value)| {
            let copied = value.to_string();
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(48.))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(i18n::t(label, cx)),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(radius::SM)
                        .bg(colors.muted)
                        .font_family(crate::ui::theme::monospace_font(cx))
                        .text_xs()
                        .line_height(px(16.))
                        .whitespace_nowrap()
                        .child(SharedString::from(value.clone())),
                )
                .child(
                    self.tab_stop(
                        button(
                            row,
                            i18n::t_resolved("Copy", cx),
                            Variant::Ghost,
                            true,
                            None,
                            true,
                            colors,
                        )
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(copied.clone()))
                        }),
                        SharedString::from(format!("{id}-{row}")),
                        true,
                        colors,
                        window,
                        cx,
                    ),
                )
        });
        div()
            .id(id)
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.border)
            .child(note(i18n::tf(instructions, &[("0", &claim.domain)], cx)))
            .children(rows)
    }

    fn render_invitations(
        &self,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if self.invitations.is_empty() {
            return None;
        }
        let busy = self.responding.is_some();
        Some(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(controls::section_title(i18n::t_resolved("Invitations", cx)))
                .children(self.invitations.iter().map(|invitation| {
                    let responding = self.responding.as_ref() == Some(&invitation.invitation_id);
                    let accept = invitation.clone();
                    let decline = invitation.clone();
                    let subtitle = match &invitation.invited_by_email {
                        Some(email) => i18n::tf("Invited by {0}", &[("0", email.as_ref())], cx),
                        None => i18n::t("Invited to join", cx).to_string(),
                    };
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(logo_mark(invitation.logo.as_deref(), 32., colors))
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(px(20.))
                                        .font_weight(MEDIUM)
                                        .child(invitation.workspace_name.to_string()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .line_height(px(16.))
                                        .text_color(colors.muted_foreground)
                                        .child(subtitle),
                                ),
                        )
                        .child(
                            div()
                                .ml_auto()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    self.tab_stop(
                                        button(
                                            SharedString::from(format!(
                                                "accept-{}",
                                                invitation.invitation_id
                                            )),
                                            i18n::t_resolved("Accept", cx),
                                            Variant::Primary,
                                            true,
                                            responding.then_some("product/LoaderCircleIcon.svg"),
                                            !busy,
                                            colors,
                                        )
                                        .when(
                                            !busy,
                                            |view| {
                                                view.on_click(cx.listener(move |this, _, _, cx| {
                                                    this.respond(accept.clone(), true, cx)
                                                }))
                                            },
                                        ),
                                        SharedString::from(format!(
                                            "accept-{}",
                                            invitation.invitation_id
                                        )),
                                        !busy,
                                        colors,
                                        window,
                                        cx,
                                    ),
                                )
                                .child(
                                    self.tab_stop(
                                        button(
                                            SharedString::from(format!(
                                                "decline-{}",
                                                invitation.invitation_id
                                            )),
                                            i18n::t_resolved("Decline", cx),
                                            Variant::Ghost,
                                            true,
                                            None,
                                            !busy,
                                            colors,
                                        )
                                        .when(
                                            !busy,
                                            |view| {
                                                view.on_click(cx.listener(move |this, _, _, cx| {
                                                    this.respond(decline.clone(), false, cx)
                                                }))
                                            },
                                        ),
                                        SharedString::from(format!(
                                            "decline-{}",
                                            invitation.invitation_id
                                        )),
                                        !busy,
                                        colors,
                                        window,
                                        cx,
                                    ),
                                ),
                        )
                })),
        )
    }

    fn render_tabs(
        &self,
        workspaces: &[MyWorkspace],
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let shown = self.selected_workspace().map(|workspace| workspace.id);
        let create = i18n::t_resolved("Create a shared workspace", cx);
        let muted = colors.muted;
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .children(workspaces.iter().map(|workspace| {
                let selected = shown.as_ref() == Some(&workspace.id);
                let id = workspace.id.clone();
                let key = SharedString::from(format!("workspace-tab-{id}"));
                let tab = div()
                    .id(key.clone())
                    .a11y_row(workspace.name.to_string(), selected)
                    .a11y_press_when_uncovered()
                    .max_w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .py(px(6.))
                    .pr_3()
                    .pl(px(6.))
                    .rounded(radius::FULL)
                    .text_sm()
                    .line_height(px(20.))
                    .cursor_pointer()
                    .when(selected, |view| {
                        view.bg(colors.muted)
                            .text_color(colors.foreground)
                            .font_weight(MEDIUM)
                    })
                    .when(!selected, |view| {
                        view.text_color(colors.muted_foreground)
                            .hover(move |style| style.bg(muted.opacity(0.6)))
                    })
                    .child(logo_mark(workspace.logo.as_deref(), 20., colors))
                    .child(div().min_w_0().truncate().child(workspace.name.to_string()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.has_unsaved() {
                            return;
                        }
                        this.creating = false;
                        this.selected = Some(id.clone());
                        this.sync_panel(cx);
                        cx.notify();
                    }));
                self.tab_stop(tab, key, true, colors, window, cx)
            }))
            .child(
                self.tab_stop(
                    div()
                        .id("create-workspace-tab")
                        .a11y_row(create.text, self.creating)
                        .a11y_language(create.locale)
                        .a11y_press_when_uncovered()
                        .size(px(32.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius::FULL)
                        .cursor_pointer()
                        .when(self.creating, |view| view.bg(colors.muted))
                        .when(!self.creating, |view| {
                            view.hover(move |style| style.bg(muted.opacity(0.6)))
                        })
                        .child(controls::icon(
                            "product/PlusIcon.svg",
                            16.,
                            if self.creating {
                                colors.foreground
                            } else {
                                colors.muted_foreground
                            },
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.has_unsaved() {
                                return;
                            }
                            this.creating = true;
                            this.sync_panel(cx);
                            cx.notify();
                        })),
                    "create-workspace-tab",
                    true,
                    colors,
                    window,
                    cx,
                ),
            )
    }

    fn render_create(&self, colors: &Theme, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let pro = account::is_pro(cx);
        let name = self.create_name.read(cx).buffer.text.trim().to_owned();
        let enabled = !name.is_empty() && !self.create_busy;
        let form = div()
            .max_w(px(576.))
            .flex()
            .flex_col()
            .gap_4()
            .child(controls::section_title(i18n::t_resolved(
                "Create a shared workspace",
                cx,
            )))
            .child(
                div()
                    .text_xs()
                    .line_height(px(20.))
                    .text_color(colors.muted_foreground)
                    .child(i18n::t(
                        "Invite teammates, share notes across the workspace, and manage who has access. Your personal notes stay private.",
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(div().w(px(320.)).child(i18n::locale_scope(
                        "locale:create-workspace-name",
                        i18n::t_resolved("Acme", cx).locale,
                        self.field_stop(
                            field(&self.create_name, colors),
                            &self.create_name,
                            i18n::t("Workspace name", cx),
                            pro,
                            colors,
                            window,
                            cx,
                        ),
                    )))
                    .child(
                        self.tab_stop(
                            button(
                                "create-workspace",
                                i18n::t_resolved("Create", cx),
                                Variant::Primary,
                                true,
                                Some(if self.create_busy {
                                    "product/LoaderCircleIcon.svg"
                                } else {
                                    "product/PlusIcon.svg"
                                }),
                                enabled,
                                colors,
                            )
                            .when(enabled, |view| {
                                view.on_click(cx.listener(|this, _, _, cx| this.create(cx)))
                            }),
                            "create-workspace",
                            pro && enabled,
                            colors,
                            window,
                            cx,
                        ),
                    ),
            )
            .children(self.create_error.as_ref().map(|error| {
                div()
                    .text_xs()
                    .text_color(colors.alert_foreground)
                    .child(error.clone())
            }));
        plan_gate(pro, form, cx.listener(|_, _, _, cx| cx.emit(PlanRequired)))
    }

    fn render_panel(
        &self,
        window: &mut Window,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let panel = self.panel.as_ref()?;
        let workspace = &panel.workspace;
        let access = panel
            .access
            .as_ref()
            .and_then(|access| access.as_ref().ok());
        let caps = Caps::new(workspace.role, access);
        let viewer = self.viewer_id();
        let primary = viewer.as_ref() == Some(&workspace.owner_user_id);
        let busy = panel.busy;
        let ownership = panel
            .ownership
            .as_ref()
            .and_then(|requests| requests.as_ref().ok())
            .and_then(|requests| requests.first().cloned());

        let header = div()
            .flex()
            .items_center()
            .gap_4()
            .child(self.render_logo(
                caps.manage_workspace,
                busy == Some(Busy::Logo),
                colors,
                window,
                cx,
            ))
            .child(if caps.manage_workspace {
                div()
                    .w_full()
                    .max_w(px(384.))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape"
                            && !this.composing(window, cx)
                            && let Some(panel) = &mut this.panel
                        {
                            panel.discard_name_edit(cx);
                            if panel.renaming() {
                                panel.name_held = Some(panel.name_base.to_string());
                            }
                            window.blur(cx);
                        }
                    }))
                    .child(self.field_stop(
                        field(&panel.name, colors),
                        &panel.name,
                        i18n::t("Workspace name", cx),
                        true,
                        colors,
                        window,
                        cx,
                    ))
            } else {
                div()
                    .truncate()
                    .text_sm()
                    .font(crate::ui::theme::heading_font())
                    .child(workspace.name.to_string())
            })
            .when(busy == Some(Busy::Rename), |view| {
                view.child(spinner(16., colors.muted_foreground))
            });

        let billing = caps.manager.then(|| {
            let pending = panel.access.is_none();
            let loading = i18n::t_resolved("Loading...", cx);
            div()
                .max_w(px(576.))
                .flex()
                .flex_col()
                .gap_3()
                .rounded(radius::LG)
                .border_1()
                .border_color(colors.border)
                .p_4()
                .child(
                    div()
                        .child(if pending {
                            div().h(px(20.)).w(px(80.)).rounded(radius::SM).bg(colors.muted)
                        } else {
                            div()
                                .text_sm()
                                .line_height(px(20.))
                                .font(crate::ui::theme::heading_font())
                                .child(i18n::t(if caps.paid { "Pro plan" } else { "Start Pro" }, cx))
                        })
                        .child(
                            div()
                                .mt_1()
                                .text_xs()
                                .line_height(px(20.))
                                .text_color(colors.muted_foreground)
                                .child(i18n::t(
                                    "Pro for every member, shared workspaces, roles, and centralized billing. $14 per person monthly or $140 yearly.",
                                    cx,
                                )),
                        ),
                )
                .child(
                    div().flex().child(
                        self.tab_stop(
                            button(
                                "team-billing",
                                if pending {
                                    i18n::LocalizedText::english("")
                                } else if caps.paid {
                                    i18n::t_resolved("Manage workspace billing", cx)
                                } else {
                                    i18n::t_resolved("Continue to Pro checkout", cx)
                                },
                                Variant::Primary,
                                true,
                                (pending || busy == Some(Busy::Billing))
                                    .then_some("product/LoaderCircleIcon.svg"),
                                !pending && busy.is_none(),
                                colors,
                            )
                            .when(pending, |view| {
                                view.a11y_button(loading.text)
                                    .a11y_disabled_language(true, loading.locale)
                            })
                            .when(!pending && busy.is_none(), |view| {
                                view.on_click(cx.listener(|this, _, _, cx| this.open_billing(cx)))
                            }),
                            "team-billing",
                            !pending && busy.is_none(),
                            colors,
                            window,
                            cx,
                        ),
                    ),
                )
        });

        let members = self.render_members(panel, caps, primary, &ownership, colors, window, cx);
        let admin = self.render_admin(panel, caps, window, colors, cx);
        let advanced = (primary && caps.manage_members).then(|| {
            controls::disclosure_section(
                self.advanced_toggle(colors, window, cx),
                self.advanced
                    .then(|| self.render_auto_join(panel, caps, colors, window, cx)),
            )
        });
        let footer = div()
            .min_w_0()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .min_w_0()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(colors.muted_foreground)
                    .child(i18n::t(
                        if primary {
                            "Deleting removes the workspace for everyone. Transfer ownership first if you only want to leave."
                        } else {
                            "Leaving gives up your access to shared notes here."
                        },
                        cx,
                    )),
            )
            .child(self.opener(
                button(
                    "leave-or-delete-workspace",
                    i18n::t_resolved(
                        if primary {
                            "Delete workspace"
                        } else {
                            "Leave workspace"
                        },
                        cx,
                    ),
                    Variant::Destructive,
                    true,
                    None,
                    busy.is_none(),
                    colors,
                ),
                "leave-or-delete-workspace",
                busy.is_none(),
                colors,
                window,
                cx,
                move |this, cx| {
                    this.open_dialog(if primary { Dialog::Delete } else { Dialog::Leave }, cx)
                },
            ));

        Some(
            div()
                .flex()
                .flex_col()
                .gap_8()
                .child(header)
                .children(billing)
                .child(
                    div()
                        .child(members)
                        .children(admin.map(|view| view.mt_8()))
                        .children(advanced),
                )
                .child(footer),
        )
    }

    fn render_logo(
        &self,
        manage: bool,
        pending: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let logo = self
            .panel
            .as_ref()
            .and_then(|panel| panel.workspace.logo.clone());
        let mark = logo_mark(logo.as_deref(), 40., colors);
        if !manage {
            return div().flex_shrink_0().child(mark);
        }
        let change = i18n::t_resolved("Change photo", cx);
        let remove = i18n::t_resolved("Remove photo", cx);
        div()
            .relative()
            .flex_shrink_0()
            .child(
                self.tab_stop(
                    div()
                        .id("workspace-logo")
                        .a11y_button(change.text)
                        .a11y_disabled_language(pending, change.locale)
                        .group("workspace-logo")
                        .relative()
                        .cursor_pointer()
                        .child(mark)
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(radius::FULL)
                                .bg(gpui::black().opacity(0.4))
                                .when(!pending, |view| {
                                    view.opacity(0.)
                                        .group_hover("workspace-logo", |style| style.opacity(1.))
                                })
                                .child(controls::icon(
                                    if pending {
                                        "product/LoaderCircleIcon.svg"
                                    } else {
                                        "product/Camera01Icon.svg"
                                    },
                                    16.,
                                    gpui::white(),
                                )),
                        )
                        .when(!pending, |view| {
                            view.a11y_press_when_uncovered()
                                .on_click(cx.listener(|this, _, _, cx| this.pick_logo(cx)))
                        }),
                    "workspace-logo",
                    !pending,
                    colors,
                    window,
                    cx,
                ),
            )
            .when(logo.is_some() && !pending, |view| {
                view.child(
                    div().absolute().top(px(-4.)).right(px(-4.)).child(
                        self.tab_stop(
                            div()
                                .id("remove-workspace-logo")
                                .a11y_button(remove.text)
                                .a11y_language(remove.locale)
                                .a11y_press_when_uncovered()
                                .size(px(16.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(radius::FULL)
                                .border_1()
                                .border_color(colors.border)
                                .bg(colors.background)
                                .shadow_xs()
                                .cursor_pointer()
                                .child(controls::icon(
                                    "product/XIcon.svg",
                                    10.,
                                    colors.muted_foreground,
                                ))
                                .on_click(cx.listener(|this, _, _, cx| this.set_logo(None, cx))),
                            "remove-workspace-logo",
                            true,
                            colors,
                            window,
                            cx,
                        ),
                    ),
                )
            })
    }

    fn render_members(
        &self,
        panel: &Panel,
        caps: Caps,
        primary: bool,
        ownership: &Option<OwnershipRequest>,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let viewer = self.viewer_id();
        let busy = panel.busy;
        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_3()
            .child(controls::section_title(i18n::t_resolved("Members", cx)))
            .when(caps.manage_members, |view| {
                view.child(self.opener(
                    button(
                        "add-members",
                        i18n::t_resolved("Add members", cx),
                        Variant::Primary,
                        true,
                        Some("product/PlusIcon.svg"),
                        true,
                        colors,
                    ),
                    "add-members",
                    true,
                    colors,
                    window,
                    cx,
                    |this, cx| {
                        if let Some(panel) = &this.panel {
                            panel
                                .invite_email
                                .clone()
                                .update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                        this.open_dialog(Dialog::Invite, cx)
                    },
                ))
            });

        let transfer_status = ownership.as_ref().map(|request| {
            let request = request.clone();
            let target = viewer.as_ref() == Some(&request.target_user_id);
            let owner = viewer.as_ref() == Some(&request.owner_user_id);
            let enabled = busy.is_none();
            let decline = request.clone();
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_3()
                .rounded(radius::LG)
                .border_1()
                .border_color(colors.border)
                .p_3()
                .text_sm()
                .child(i18n::t(
                    "Ownership transfer Pending. Current ownership and permissions remain unchanged until the proposed owner accepts.",
                    cx,
                ))
                .when(target, |view| {
                    view.child(self.opener(
                        button("review-transfer", i18n::t_resolved("Review transfer", cx), Variant::Primary, true, None, enabled, colors),
                        "review-transfer",
                        enabled,
                        colors,
                        window,
                        cx,
                        |this, cx| this.open_dialog(Dialog::AcceptTransfer, cx),
                    ))
                    .child(
                        self.tab_stop(
                            button("decline-transfer", i18n::t_resolved("Decline", cx), Variant::Outline, true, None, enabled, colors)
                                .when(enabled, |view| view.on_click(cx.listener(move |this, _, _, cx| this.respond_transfer(&decline, "decline", cx)))),
                            "decline-transfer",
                            enabled,
                            colors,
                            window,
                            cx,
                        ),
                    )
                })
                .when(!target && owner, |view| {
                    view.child(
                        self.tab_stop(
                            button("cancel-transfer", i18n::t_resolved("Cancel transfer", cx), Variant::Outline, true, None, enabled, colors)
                                .when(enabled, |view| view.on_click(cx.listener(move |this, _, _, cx| this.respond_transfer(&request, "cancel", cx)))),
                            "cancel-transfer",
                            enabled,
                            colors,
                            window,
                            cx,
                        ),
                    )
                })
        });

        let table = match &panel.members {
            None => skeleton(colors),
            Some(Err(_)) => div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(colors.muted_foreground)
                        .child(i18n::t("Could not load workspace members.", cx)),
                )
                .child(
                    self.tab_stop(
                        button(
                            "members-retry",
                            i18n::t_resolved("Try again", cx),
                            Variant::Outline,
                            true,
                            None,
                            true,
                            colors,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.load_panel(cx))),
                        "members-retry",
                        true,
                        colors,
                        window,
                        cx,
                    ),
                ),
            Some(Ok(members)) => {
                self.render_table(panel, members, caps, primary, ownership, colors, window, cx)
            }
        };

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(header)
            .children(transfer_status)
            .child(table)
    }

    fn advanced_toggle(
        &self,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = i18n::t_resolved("Advanced", cx);
        self.tab_stop(
            controls::disclosure(
                "advanced-team",
                label.text,
                self.advanced,
                colors,
                cx.listener(|this, _, _, cx| {
                    this.advanced = !this.advanced;
                    cx.notify();
                }),
            )
            .mx(px(-8.))
            .px_2()
            .a11y_language(label.locale),
            "advanced-team",
            true,
            colors,
            window,
            cx,
        )
        .into_any_element()
    }

    fn render_auto_join(
        &self,
        panel: &Panel,
        caps: Caps,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let idle = panel.busy.is_none();
        let setting = panel
            .auto_join
            .as_ref()
            .and_then(|value| value.as_ref().ok());
        let enabled = setting.is_some_and(|setting| setting.enabled);
        let records = &panel.records;
        let any_verified = panel
            .domains
            .as_ref()
            .and_then(|domains| domains.as_ref().ok())
            .is_some_and(|domains| domains.iter().any(|domain| domain.verified));
        let detail = setting.map(|_| {
            i18n::t_shared(
                match (enabled, any_verified) {
                    (false, _) => {
                        "People with a confirmed email on your company's domains join this team when they sign in."
                    }
                    (true, true) => {
                        "People with a confirmed email on a verified domain join this team when they sign in. Billing starts when they join and is prorated for the remaining billing period."
                    }
                    (true, false) => {
                        "Paused: no one joins automatically until you verify a domain."
                    }
                },
                cx,
            )
        });
        let label = i18n::t_resolved("Join automatically with a work email", cx);
        let allowed = setting.is_some() && idle;
        let switch = self.tab_stop(
            controls::switch(
                "auto-join-switch",
                enabled,
                allowed,
                colors,
                cx.listener(move |this, _, _, cx| this.set_auto_join(!enabled, cx)),
            )
            .aria_label(label.text)
            .a11y_disabled_language(!allowed, label.locale),
            "auto-join-switch",
            allowed,
            colors,
            window,
            cx,
        );
        let switch_row = controls::setting_row(label.text, detail, false, switch, colors)
            .a11y_language(label.locale);

        let dark = colors.background.l < 0.5;
        let emerald: gpui::Hsla = gpui::rgb(if dark { 0x34d399 } else { 0x059669 }).into();
        let amber: gpui::Hsla = gpui::rgb(if dark { 0xfbbf24 } else { 0xb45309 }).into();
        let status = |label: &'static str, color: gpui::Hsla, cx: &App| {
            div()
                .flex_shrink_0()
                .h(px(20.))
                .px_2()
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(radius::FULL)
                .bg(color.opacity(0.1))
                .text_xs()
                .font_weight(MEDIUM)
                .text_color(color)
                .child(div().size(px(6.)).rounded(radius::FULL).bg(color))
                .child(i18n::t(label, cx))
        };
        let domains = enabled.then(|| {
            let list = match &panel.domains {
                None => div()
                    .h(px(52.))
                    .border_b_1()
                    .border_color(colors.border),
                Some(Err(_)) => div()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(colors.border)
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(colors.muted_foreground)
                            .child(i18n::t("Could not load domains.", cx)),
                    )
                    .child(
                        self.tab_stop(
                            button(
                                "domains-retry",
                                i18n::t_resolved("Try again", cx),
                                Variant::Outline,
                                true,
                                None,
                                true,
                                colors,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.load_panel(cx))),
                            "domains-retry",
                            true,
                            colors,
                            window,
                            cx,
                        ),
                    ),
                Some(Ok(domains)) => div().children(domains.iter().map(|domain| {
                    let name = domain.domain.clone();
                    let is_verified = domain.verified;
                    let record = waiting_record(domain, records);
                    let (state, color) = if is_verified {
                        ("Verified", emerald)
                    } else if record.is_some() {
                        ("Waiting for DNS", amber)
                    } else {
                        ("Not verified", colors.muted_foreground)
                    };
                    let verify = name.clone();
                    let remove = name.clone();
                    let (verify_name, verify_locale) = i18n::tf_resolved(
                        if record.is_some() {
                            "Check {domain} again"
                        } else {
                            "Verify {domain}"
                        },
                        &[("domain", &name)],
                        cx,
                    );
                    let (remove_name, remove_locale) =
                        i18n::tf_resolved("Remove {domain}", &[("domain", &name)], cx);
                    div()
                        .px_4()
                        .py_3()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_sm()
                                                .line_height(px(20.))
                                                .font_weight(MEDIUM)
                                                .child(SharedString::from(name.clone())),
                                        )
                                        .child(status(state, color, cx)),
                                )
                                .when(!is_verified, |view| {
                                    view.child(
                                        self.tab_stop(
                                            button(
                                                SharedString::from(format!("verify-domain-{name}")),
                                                i18n::t_resolved(
                                                    if record.is_some() { "Check again" } else { "Verify" },
                                                    cx,
                                                ),
                                                Variant::Ghost,
                                                true,
                                                None,
                                                idle,
                                                colors,
                                            )
                                            .a11y_button(verify_name)
                                            .a11y_disabled_language(!idle, verify_locale)
                                            .when(idle, |view| {
                                                view.on_click(cx.listener(move |this, _, _, cx| {
                                                    this.verify_auto_join_domain(verify.clone(), cx)
                                                }))
                                            }),
                                            SharedString::from(format!("verify-domain-{name}")),
                                            idle,
                                            colors,
                                            window,
                                            cx,
                                        ),
                                    )
                                })
                                .child(
                                    self.tab_stop(
                                        button(
                                            SharedString::from(format!("remove-domain-{name}")),
                                            i18n::t_resolved("Remove", cx),
                                            Variant::Ghost,
                                            true,
                                            None,
                                            idle,
                                            colors,
                                        )
                                        .a11y_button(remove_name)
                                        .a11y_disabled_language(!idle, remove_locale)
                                        .when(idle, |view| {
                                            view.on_click(cx.listener(move |this, _, _, cx| {
                                                this.remove_domain(remove.clone(), cx)
                                            }))
                                        }),
                                        SharedString::from(format!("remove-domain-{name}")),
                                        idle,
                                        colors,
                                        window,
                                        cx,
                                    ),
                                ),
                        )
                        .when_some(record, |view, record| {
                            view.child(self.domain_record(
                                SharedString::from(format!("domain-record-{name}")),
                                record,
                                "Add this TXT record to the DNS for {0}, then select Check again. DNS changes can take a few minutes to show up.",
                                colors,
                                window,
                                cx,
                            ))
                        })
                })),
            };
            let typed = !panel.new_domain.read(cx).buffer.text.trim().is_empty();
            let add = typed && idle;
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .line_height(px(20.))
                                .font(crate::ui::theme::heading_font())
                                .child(i18n::t("Domains", cx)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.muted_foreground)
                                .child(i18n::t(
                                    if caps.sso {
                                        "Add each email domain your team uses, then verify it with a DNS TXT record. On Enterprise, new sign-ups on a verified domain also join this team, and Require SSO applies to them."
                                    } else {
                                        "Add each email domain your team uses, then verify it with a DNS TXT record."
                                    },
                                    cx,
                                )),
                        ),
                )
                .child(
                    div()
                        .overflow_hidden()
                        .rounded(radius::LG)
                        .border_1()
                        .border_color(colors.border)
                        .child(list)
                        .child(
                            div()
                                .px_4()
                                .py_3()
                                .flex()
                                .items_center()
                                .gap_2()
                                .bg(colors.muted.opacity(0.4))
                                .child(div().flex_1().min_w_0().child(i18n::locale_scope(
                                    "locale:new-domain",
                                    i18n::t_resolved("Email domain", cx).locale,
                                    self.field_stop(
                                        field(&panel.new_domain, colors),
                                        &panel.new_domain,
                                        i18n::t("Email domain", cx),
                                        true,
                                        colors,
                                        window,
                                        cx,
                                    ),
                                )))
                                .child(
                                    self.tab_stop(
                                        button(
                                            "add-domain",
                                            i18n::t_resolved("Add domain", cx),
                                            Variant::Outline,
                                            false,
                                            Some("product/PlusIcon.svg"),
                                            add,
                                            colors,
                                        )
                                        .when(add, |view| {
                                            view.on_click(cx.listener(|this, _, _, cx| this.add_domain(cx)))
                                        }),
                                        "add-domain",
                                        add,
                                        colors,
                                        window,
                                        cx,
                                    ),
                                ),
                        ),
                )
        });
        let error = panel.auto_join_error.clone().or_else(|| {
            panel
                .auto_join
                .as_ref()
                .and_then(|value| value.as_ref().err().cloned())
        });
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(switch_row)
            .children(domains)
            .children(error.map(|error| {
                div()
                    .text_sm()
                    .text_color(colors.alert_foreground)
                    .child(error)
            }))
    }

    fn render_table(
        &self,
        panel: &Panel,
        members: &[Member],
        caps: Caps,
        primary: bool,
        ownership: &Option<OwnershipRequest>,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let viewer = self.viewer_id();
        let border = colors.border;
        let cell = || {
            div()
                .px_4()
                .py_3()
                .whitespace_nowrap()
                .flex()
                .flex_col()
                .justify_center()
        };
        let narrow = window.viewport_size().width < px(880.);
        let row = |cells: [Div; 4]| {
            let [name, email, permissions, actions] = cells;
            let actions = actions.w(px(64.)).flex_shrink_0();
            let row = div().flex().items_stretch();
            if narrow {
                return row
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .border_r_1()
                            .border_color(border)
                            .child(name.pb_0())
                            .child(email.pt_2())
                            .child(permissions.pt_0().whitespace_normal()),
                    )
                    .child(actions);
            }
            row.child(name.flex_auto().min_w_0().border_r_1().border_color(border))
                .child(
                    email
                        .flex_auto()
                        .min_w_0()
                        .border_r_1()
                        .border_color(border),
                )
                .child(
                    permissions
                        .w(px(192.))
                        .flex_shrink_0()
                        .whitespace_normal()
                        .border_r_1()
                        .border_color(border),
                )
                .child(actions)
        };
        let head = |label: &'static str| {
            cell()
                .text_xs()
                .line_height(px(16.))
                .font(crate::ui::theme::heading_font())
                .child(i18n::t(label, cx))
        };
        let transfer_disabled = panel.ownership.as_ref().is_none_or(|value| value.is_err())
            || ownership.is_some()
            || panel.busy == Some(Busy::Transfer);
        let headings = if narrow {
            div().child(head("Name"))
        } else {
            row([head("Name"), head("Email"), head("Permissions"), cell()])
        };
        let mut rows = vec![
            headings
                .bg(colors.muted.opacity(0.4))
                .text_color(colors.muted_foreground)
                .border_b_1()
                .border_color(border),
        ];
        for member in members {
            let member_primary = member.user_id == panel.workspace.owner_user_id;
            let is_viewer = viewer.as_ref() == Some(&member.user_id);
            let controls = member_controls(
                member.role,
                member_primary,
                is_viewer,
                caps.manager.then_some(panel.workspace.role),
                primary,
                caps.manage_members,
            );
            let label = member.name.clone().unwrap_or_else(|| member.email.clone());
            let name = cell().child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(facehash(&label, 32.))
                    .child(
                        div()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font_weight(MEDIUM)
                                    .truncate()
                                    .child(member.name.as_deref().unwrap_or("—").to_owned()),
                            )
                            .when(is_viewer, |view| {
                                view.child(
                                    div()
                                        .text_xs()
                                        .line_height(px(16.))
                                        .text_color(colors.muted_foreground)
                                        .child(i18n::t("You", cx)),
                                )
                            }),
                    ),
            );
            let email = cell()
                .text_sm()
                .line_height(px(20.))
                .text_color(colors.muted_foreground)
                .child(div().truncate().child(member.email.to_string()));
            let permissions = cell()
                .child(self.render_role(
                    panel,
                    member,
                    &label,
                    member_primary,
                    controls,
                    transfer_disabled,
                    colors,
                    window,
                    cx,
                ))
                .when(
                    ownership
                        .as_ref()
                        .is_some_and(|request| request.target_user_id == member.user_id),
                    |view| {
                        view.child(
                            div()
                                .mt_1()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.muted_foreground)
                                .child(i18n::t("Pending", cx)),
                        )
                    },
                );
            let actions = cell().when(controls.remove, |view| {
                let menu = Menu::Member(member.user_id.clone());
                let open = panel.menu.as_ref() == Some(&menu);
                let target = member.clone();
                view.child(
                    div()
                        .relative()
                        .child(self.dots(
                            SharedString::from(format!("member-actions-{}", member.user_id)),
                            &label,
                            menu,
                            open,
                            true,
                            colors,
                            window,
                            cx,
                        ))
                        .child(self.menu(
                            SharedString::from(format!("member-menu-{}", member.user_id)),
                            &label,
                            open.then(|| {
                                vec![
                                    menu_item(
                                        "remove-member",
                                        Some("product/TrashIcon.svg"),
                                        i18n::t_resolved("Remove member", cx),
                                        true,
                                        colors,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.open_dialog(Dialog::Remove(target.clone()), cx)
                                        },
                                    )),
                                ]
                            }),
                            colors,
                            window,
                            cx,
                        )),
                )
            });
            rows.push(row([name, email, permissions, actions]));
        }
        if caps.manager {
            for invitation in panel.invitations.iter() {
                let menu = Menu::Invitation(invitation.invitation_id.clone());
                let open = panel.menu.as_ref() == Some(&menu);
                let enabled = !matches!(panel.busy, Some(Busy::Resend | Busy::CancelInvite));
                let resend = invitation.email.to_string();
                let cancel = invitation.clone();
                let mut items = Vec::new();
                if caps.manage_members {
                    items.push(
                        menu_item(
                            "resend-invitation",
                            Some("product/SentIcon.svg"),
                            i18n::t_resolved("Resend invitation", cx),
                            false,
                            colors,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.deliver(Busy::Resend, resend.clone(), None, cx)
                        })),
                    );
                }
                items.push(
                    menu_item(
                        "cancel-invitation",
                        Some("product/TrashIcon.svg"),
                        i18n::t_resolved("Cancel invitation", cx),
                        true,
                        colors,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_dialog(Dialog::CancelInvite(cancel.clone()), cx)
                    })),
                );
                rows.push(row([
                    cell().child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(facehash(&invitation.email, 32.))
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .whitespace_normal()
                                    .text_color(colors.muted_foreground)
                                    .child(i18n::t("Invitation pending", cx)),
                            ),
                    ),
                    cell()
                        .text_sm()
                        .line_height(px(20.))
                        .text_color(colors.muted_foreground)
                        .child(div().truncate().child(invitation.email.to_string())),
                    cell()
                        .text_sm()
                        .text_color(colors.muted_foreground)
                        .child("—"),
                    cell().child(
                        div()
                            .relative()
                            .child(self.dots(
                                SharedString::from(format!(
                                    "invitation-actions-{}",
                                    invitation.invitation_id
                                )),
                                &invitation.email,
                                menu,
                                open,
                                enabled,
                                colors,
                                window,
                                cx,
                            ))
                            .child(self.menu(
                                SharedString::from(format!(
                                    "invitation-menu-{}",
                                    invitation.invitation_id
                                )),
                                &invitation.email,
                                open.then_some(items),
                                colors,
                                window,
                                cx,
                            )),
                    ),
                ]));
            }
        }
        let count = rows.len();
        div()
            .overflow_hidden()
            .rounded(radius::LG)
            .border_1()
            .border_color(border)
            .children(rows.into_iter().enumerate().map(|(index, row)| {
                row.when(index > 0 && index + 1 < count, |row| {
                    row.border_b_1().border_color(border)
                })
            }))
    }

    fn render_role(
        &self,
        panel: &Panel,
        member: &Member,
        person: &str,
        member_primary: bool,
        controls: MemberControls,
        transfer_disabled: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let label = i18n::t(
            if member_primary {
                "Primary owner"
            } else {
                member.role.label()
            },
            cx,
        );
        if !controls.edit_role {
            return div()
                .text_xs()
                .line_height(px(16.))
                .text_color(colors.muted_foreground)
                .child(label);
        }
        let menu = Menu::Role(member.user_id.clone());
        let open = panel.menu.as_ref() == Some(&menu);
        let enabled = panel.busy != Some(Busy::Role);
        let mut items = Vec::new();
        let mut choice = |key: &'static str,
                          label: &'static str,
                          selected: bool,
                          disabled: bool,
                          action: Option<Role>| {
            let user = member.user_id.clone();
            let target = member.clone();
            let label = i18n::t_resolved(label, cx);
            items.push(
                controls::menu_item(
                    SharedString::from(format!("role-{key}")),
                    label.text,
                    None,
                    selected,
                    colors,
                )
                .a11y_disabled_language(disabled, label.locale)
                .when(disabled, |view| view.opacity(0.5))
                .when(!disabled, |view| {
                    view.tab_index(0)
                        .focus_visible(|style| style.bg(colors.accent))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(panel) = &mut this.panel {
                                panel.menu = None;
                            }
                            match action {
                                _ if selected => cx.notify(),
                                Some(role) => this.set_role(user.clone(), role, cx),
                                None => this.open_dialog(Dialog::Transfer(target.clone()), cx),
                            }
                        }))
                }),
            );
        };
        if controls.transfer || member_primary {
            choice(
                "primary",
                "Primary owner",
                member_primary,
                transfer_disabled && !member_primary,
                None,
            );
        }
        let current = |role| !member_primary && member.role == role;
        if panel.workspace.role == Role::Owner {
            choice(
                "owner",
                "Owner",
                current(Role::Owner),
                member_primary,
                Some(Role::Owner),
            );
        }
        choice(
            "admin",
            "Admin",
            current(Role::Admin),
            member_primary,
            Some(Role::Admin),
        );
        choice(
            "member",
            "Member",
            current(Role::Member),
            member_primary,
            Some(Role::Member),
        );
        let (role_aria, role_locale) = name_for("Role", person, cx);
        let id = SharedString::from(format!("role-select-{}", member.user_id));
        div()
            .relative()
            .w(px(160.))
            .max_w_full()
            .child(
                self.opener(
                    controls::select_trigger(id.clone(), Some(label.into()), "", enabled, colors)
                        .aria_label(role_aria)
                        .aria_expanded(open)
                        .a11y_disabled_language(!enabled, role_locale)
                        .when(enabled, Accessible::a11y_press_when_uncovered)
                        .h(px(32.)),
                    id,
                    enabled,
                    colors,
                    window,
                    cx,
                    move |this, cx| this.open_menu(menu.clone(), cx),
                ),
            )
            .child(self.select_menu(
                SharedString::from(format!("role-menu-{}", member.user_id)),
                open.then_some(items),
                colors,
                window,
                cx,
            ))
    }

    fn dots(
        &self,
        id: SharedString,
        person: &str,
        menu: Menu,
        open: bool,
        enabled: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (label, locale) = name_for("More options", person, cx);
        let button = div()
            .id(id.clone())
            .a11y_button(label)
            .aria_expanded(open)
            .a11y_disabled_language(!enabled, locale)
            .size(px(32.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(radius::FULL)
            .child(controls::icon(
                "product/MoreHorizontalIcon.svg",
                16.,
                colors.foreground,
            ))
            .when(!enabled, |view| view.opacity(0.5))
            .when(enabled, |view| {
                view.cursor_pointer()
                    .hover(|style| style.bg(colors.accent))
                    .a11y_press_when_uncovered()
            });
        self.opener(button, id, enabled, colors, window, cx, move |this, cx| {
            this.open_menu(menu.clone(), cx)
        })
    }

    fn menu(
        &self,
        id: SharedString,
        person: &str,
        items: Option<Vec<Stateful<Div>>>,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (label, locale) = name_for("More options", person, cx);
        controls::dropdown_focusing(
            id,
            items.map(|items| {
                controls::menu_panel(colors)
                    .a11y_group(gpui::Role::Menu, label)
                    .a11y_language(locale)
                    .track_focus(&self.menu_focus)
                    .w(px(192.))
                    .children(items)
            }),
            true,
            Some(self.menu_focus.clone()),
            close_menu,
            window,
            cx,
        )
    }

    fn select_menu(
        &self,
        id: SharedString,
        items: Option<Vec<Stateful<Div>>>,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        controls::dropdown_focusing(
            id,
            items.map(|items| {
                controls::menu_panel(colors)
                    .track_focus(&self.menu_focus)
                    .children(items)
            }),
            false,
            Some(self.menu_focus.clone()),
            close_menu,
            window,
            cx,
        )
    }

    fn render_admin(
        &self,
        panel: &Panel,
        caps: Caps,
        window: &mut Window,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !(caps.manage_policies || caps.custom_subdomain || caps.view_usage) {
            return None;
        }
        let small = |label: &'static str, cx: &App| {
            div()
                .text_sm()
                .line_height(px(20.))
                .font(crate::ui::theme::heading_font())
                .child(i18n::t(label, cx))
        };
        let note = |text: &'static str, cx: &App| {
            div()
                .text_xs()
                .line_height(px(20.))
                .text_color(colors.muted_foreground)
                .child(i18n::t(text, cx))
        };
        let busy = panel.busy;
        let policy = panel.policy_form.as_ref().filter(|_| panel.policy.is_some()).map(|form| {
            let gated = caps.sso || caps.scim || caps.retention;
            let domain = form.domain.read(cx).buffer.text.trim().to_owned();
            let domain_claim = panel.domain_claim.clone();
            let token = form.scim.read(cx).buffer.text.trim().len();
            let claim = !domain.is_empty() && busy.is_none();
            let save_scim = !domain.is_empty() && token >= 32 && busy.is_none();
            let allow_link = form.allow_link;
            let allow_public = form.allow_public;
            let require_sso = form.require_sso;
            let require_sso_label = i18n::t_resolved("Require SSO", cx);
            let allow_link_label = i18n::t_resolved("Allow anyone-with-the-link sharing", cx);
            let allow_public_label = i18n::t_resolved("Allow public indexing", cx);
            let require_sso_switch = self.tab_stop(
                controls::switch("require-sso", require_sso, true, colors, cx.listener(move |this, _, _, cx| {
                    if let Some(form) = this.panel.as_mut().and_then(|p| p.policy_form.as_mut()) {
                        form.require_sso = !require_sso;
                        cx.notify();
                    }
                })).aria_label(require_sso_label.text).a11y_language(require_sso_label.locale),
                "require-sso",
                gated,
                colors,
                window,
                cx,
            );
            let allow_link_switch = self.tab_stop(
                controls::switch("allow-link", allow_link, true, colors, cx.listener(move |this, _, _, cx| {
                    if let Some(form) = this.panel.as_mut().and_then(|p| p.policy_form.as_mut()) {
                        form.allow_link = !allow_link;
                        cx.notify();
                    }
                })).aria_label(allow_link_label.text).a11y_language(allow_link_label.locale),
                "allow-link",
                true,
                colors,
                window,
                cx,
            );
            let allow_public_switch = self.tab_stop(
                controls::switch("allow-public", allow_public, true, colors, cx.listener(move |this, _, _, cx| {
                    if let Some(form) = this.panel.as_mut().and_then(|p| p.policy_form.as_mut()) {
                        form.allow_public = !allow_public;
                        cx.notify();
                    }
                })).aria_label(allow_public_label.text).a11y_language(allow_public_label.locale),
                "allow-public",
                true,
                colors,
                window,
                cx,
            );
            let enterprise = div()
                .flex()
                .flex_col()
                .gap_6()
                .child(controls::setting_row(
                    require_sso_label.text,
                    Some(i18n::t_shared("Members on a claimed email domain must sign in with SSO instead of Google, GitHub, or email.", cx)),
                    false,
                    require_sso_switch,
                    colors,
                ).a11y_language(require_sso_label.locale))
                .child(
                    div()
                        .max_w(px(384.))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_sm()
                        .child(i18n::t("Keep shared notes for (days)", cx))
                        .child(i18n::locale_scope(
                            "locale:retention",
                            i18n::t_resolved("Keep forever", cx).locale,
                            self.field_stop(
                                field(&form.retention, colors),
                                &form.retention,
                                i18n::t("Keep shared notes for (days)", cx),
                                gated,
                                colors,
                                window,
                                cx,
                            ),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_6()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(200.))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(div().flex().flex_col().gap_1().text_sm().child(i18n::t("Claim email domain", cx)).child(self.field_stop(
                                    field(&form.domain, colors),
                                    &form.domain,
                                    i18n::t("Claim email domain", cx),
                                    gated,
                                    colors,
                                    window,
                                    cx,
                                )))
                                .child(div().flex().child(
                                    self.tab_stop(
                                        button("verify-domain", i18n::t_resolved("Verify domain", cx), Variant::Outline, true, None, claim, colors)
                                            .disabled(domain.is_empty() || busy == Some(Busy::Domain))
                                            .when(claim, |view| view.on_click(cx.listener(|this, _, _, cx| this.claim_domain(cx)))),
                                        "verify-domain",
                                        gated && claim,
                                        colors,
                                        window,
                                        cx,
                                    ),
                                )),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(200.))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(div().flex().flex_col().gap_1().text_sm().child(i18n::t("SCIM bearer token", cx)).child(self.field_stop(
                                    field(&form.scim, colors),
                                    &form.scim,
                                    i18n::t("SCIM bearer token", cx),
                                    gated,
                                    colors,
                                    window,
                                    cx,
                                )))
                                .child(div().flex().child(
                                    self.tab_stop(
                                        button("save-scim", i18n::t_resolved("Save SCIM token", cx), Variant::Outline, true, None, save_scim, colors)
                                            .disabled(domain.is_empty() || token < 32 || busy == Some(Busy::Scim))
                                            .when(save_scim, |view| view.on_click(cx.listener(|this, _, _, cx| this.save_scim(cx)))),
                                        "save-scim",
                                        gated && save_scim,
                                        colors,
                                        window,
                                        cx,
                                    ),
                                )),
                        ),
                )
                .when_some(domain_claim, |enterprise, claim| {
                    enterprise.child(self.domain_record(
                        "admin-domain-record".into(),
                        &claim,
                        "Add this TXT record to the DNS for {0}, then select Verify domain again. Once it's verified, new sign-ups on {0} join this team and you can turn on Require SSO.",
                        colors,
                        window,
                        cx,
                    ))
                });
            div()
                .flex()
                .flex_col()
                .gap_6()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(note("These rules apply to every member. Sharing changes fail closed on the server.", cx)),
                )
                .child(controls::setting_row(
                    allow_link_label.text,
                    None,
                    false,
                    allow_link_switch,
                    colors,
                ).a11y_language(allow_link_label.locale))
                .child(controls::setting_row(
                    allow_public_label.text,
                    None,
                    false,
                    allow_public_switch,
                    colors,
                ).a11y_language(allow_public_label.locale))
                .child(plan_gate(gated, enterprise, cx.listener(|_, _, _, cx| cx.emit(PlanRequired))))
                .child(div().flex().child(
                    self.tab_stop(
                        button(
                            "save-policies",
                            i18n::t_resolved("Save policies", cx),
                            Variant::Primary,
                            true,
                            (busy == Some(Busy::Policy)).then_some("product/LoaderCircleIcon.svg"),
                            busy.is_none(),
                            colors,
                        )
                        .when(busy.is_none(), |view| view.on_click(cx.listener(|this, _, _, cx| this.save_policy(cx)))),
                        "save-policies",
                        busy.is_none(),
                        colors,
                        window,
                        cx,
                    ),
                ))
                .children(panel.policy_error.as_ref().map(|error| div().text_xs().text_color(colors.alert_foreground).child(error.clone())))
        });

        let slug = panel.slug.as_ref().filter(|_| caps.custom_subdomain);
        let domain = slug.map(|slug| {
            let status = self.slug_status(cx);
            let can_save = matches!(status, Some(SlugStatus::Available | SlugStatus::Error));
            let emerald = if colors.background.l < 0.5 {
                gpui::rgb(0x34d399)
            } else {
                gpui::rgb(0x059669)
            };
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(small("Sharing domain", cx))
                .child(
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.muted_foreground)
                        .child(i18n::t(
                            "Use this domain for links shared from this workspace.",
                            cx,
                        )),
                )
                .child(
                    self.field_stop(
                        div()
                            .h(px(36.))
                            .flex()
                            .items_center()
                            .overflow_hidden()
                            .rounded(radius::FULL)
                            .border_1()
                            .border_color(colors.input)
                            .bg(colors.card)
                            .text_sm()
                            .child(div().flex_1().min_w_0().px_3().child(slug.input.clone()))
                            .child(
                                div()
                                    .h_full()
                                    .pl_3()
                                    .pr_4()
                                    .flex()
                                    .items_center()
                                    .rounded_r(radius::FULL)
                                    .border_l_1()
                                    .border_color(colors.input)
                                    .bg(colors.muted)
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(".anarlog.so"),
                            ),
                        &slug.input,
                        i18n::t("Sharing domain", cx),
                        true,
                        colors,
                        window,
                        cx,
                    ),
                )
                .children(status.map(|status| {
                    let (text, color) = match status {
                        SlugStatus::Checking => ("Checking availability…", colors.muted_foreground),
                        SlugStatus::Available => ("Available", emerald.into()),
                        SlugStatus::Taken => ("Already taken", colors.alert_foreground),
                        SlugStatus::Invalid => (
                            "Use 3–63 lowercase letters, numbers, or hyphens.",
                            colors.alert_foreground,
                        ),
                        SlugStatus::Current => ("Current domain", colors.muted_foreground),
                        SlugStatus::Error => (
                            "Couldn’t check availability. You can still try Save.",
                            colors.muted_foreground,
                        ),
                    };
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(color)
                        .child(i18n::t(text, cx))
                }))
                .child(
                    div().flex().child(
                        self.tab_stop(
                            button(
                                "save-subdomain",
                                i18n::t_resolved("Save subdomain", cx),
                                Variant::Outline,
                                true,
                                (busy == Some(Busy::Slug))
                                    .then_some("product/LoaderCircleIcon.svg"),
                                can_save && busy.is_none(),
                                colors,
                            )
                            .when(can_save && busy.is_none(), |view| {
                                view.on_click(cx.listener(|this, _, _, cx| this.save_slug(cx)))
                            }),
                            "save-subdomain",
                            can_save && busy.is_none(),
                            colors,
                            window,
                            cx,
                        ),
                    ),
                )
                .children(slug.error.clone().map(|error| {
                    div()
                        .text_xs()
                        .text_color(colors.alert_foreground)
                        .child(error)
                }))
        });

        let usage = panel.usage.as_ref().filter(|_| caps.view_usage).map(|usage| {
            let seats = match usage.seat_limit {
                Some(limit) => format!("{} / {limit}", usage.used_seats),
                None => usage.used_seats.to_string(),
            };
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(small("Usage", cx))
                .child(note("Workspace activity from metadata only. Note content stays unreadable on the server.", cx))
                .child(
                    div()
                        .max_w(px(512.))
                        .grid()
                        .grid_cols(2)
                        .gap_x_6()
                        .gap_y_3()
                        .text_sm()
                        .children(
                            [
                                ("Members", usage.member_count.to_string()),
                                ("Seats", seats),
                                ("Devices", usage.enrolled_devices.to_string()),
                                ("Shares (30d)", usage.shares_created_30d.to_string()),
                            ]
                            .into_iter()
                            .map(|(label, value)| {
                                div()
                                    .child(div().text_xs().line_height(px(16.)).text_color(colors.muted_foreground).child(i18n::t(label, cx)))
                                    .child(div().mt_1().font_weight(MEDIUM).child(value))
                            }),
                        ),
                )
        });

        Some(
            div()
                .flex()
                .flex_col()
                .gap_8()
                .child(controls::section_title(i18n::t_resolved("Policies", cx)))
                .children(policy)
                .children(domain)
                .children(usage),
        )
    }

    fn render_dialog(
        &self,
        window: &Window,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let panel = self.panel.as_ref()?;
        let dialog = panel.dialog.as_ref()?;
        let name = panel.workspace.name.to_string();
        let pending = panel.busy.is_some();
        let cancel = cx.listener(|this, _, _, cx| this.cancel_dialog(cx));
        let confirm = cx.listener(|this, _, _, cx| this.confirm(cx));
        let error = panel.dialog_error.clone();
        Some(match dialog {
            Dialog::Invite => {
                let has_email = !panel.invite_email.read(cx).buffer.text.trim().is_empty();
                confirm_dialog(
                    i18n::tf_resolved("Add members", &[], cx),
                    "",
                    error,
                    "Add members",
                    false,
                    pending,
                    has_email,
                    cancel,
                    confirm,
                    Some(
                        i18n::locale_scope(
                            "locale:invite-email",
                            i18n::SOURCE_LOCALE,
                            field(&panel.invite_email, colors).bg(colors.background),
                        )
                        .into_any_element(),
                    ),
                    window,
                    &self.dialog_focus,
                    colors,
                    cx,
                )
            }
            Dialog::Remove(member) => confirm_dialog(
                i18n::tf_resolved("Remove member?", &[], cx),
                i18n::tf(
                    "Remove {0} from {workspaceName}? They will lose access to this workspace.",
                    &[
                        ("0", member.email.as_ref()),
                        ("workspaceName", name.as_str()),
                    ],
                    cx,
                ),
                error,
                "Remove member",
                true,
                pending,
                true,
                cancel,
                confirm,
                None,
                window,
                &self.dialog_focus,
                colors,
                cx,
            ),
            Dialog::CancelInvite(invitation) => confirm_dialog(
                i18n::tf_resolved("Cancel invitation?", &[], cx),
                i18n::tf(
                    "Cancel the invitation for {0}? They will no longer be able to join using this invitation.",
                    &[("0", invitation.email.as_ref())],
                    cx,
                ),
                error,
                "Cancel invitation",
                true,
                pending,
                true,
                cancel,
                confirm,
                None,
                window,
                &self.dialog_focus,
                colors,
                cx,
            ),
            Dialog::Transfer(member) => confirm_dialog(
                i18n::tf_resolved("Request ownership transfer?", &[], cx),
                i18n::tf(
                    "{0} must accept before becoming Primary owner. Until then, ownership and permissions stay the same. After acceptance, you remain an Owner and they can delete the workspace.",
                    &[("0", member.email.as_ref())],
                    cx,
                ),
                error,
                "Request transfer",
                false,
                pending,
                true,
                cancel,
                confirm,
                None,
                window,
                &self.dialog_focus,
                colors,
                cx,
            ),
            Dialog::AcceptTransfer => confirm_dialog(
                i18n::tf_resolved("Accept workspace ownership?", &[], cx),
                i18n::tf(
                    "You will become the Primary owner of {workspaceName}, with control over its members, billing, and deletion. The current Primary owner will remain an Owner.",
                    &[("workspaceName", name.as_str())],
                    cx,
                ),
                error,
                "Accept ownership",
                false,
                pending,
                true,
                cancel,
                confirm,
                None,
                window,
                &self.dialog_focus,
                colors,
                cx,
            ),
            Dialog::Delete => confirm_dialog(
                i18n::tf_resolved(
                    "Delete {workspaceName} for everyone?",
                    &[("workspaceName", name.as_str())],
                    cx,
                ),
                i18n::t(
                    "Deleting removes the workspace for everyone. Transfer ownership first if you only want to leave.",
                    cx,
                ),
                error,
                "Delete workspace",
                true,
                pending,
                true,
                cancel,
                confirm,
                None,
                window,
                &self.dialog_focus,
                colors,
                cx,
            ),
            Dialog::Leave => confirm_dialog(
                i18n::tf_resolved(
                    "Leave {workspaceName}?",
                    &[("workspaceName", name.as_str())],
                    cx,
                ),
                "",
                error,
                "Leave workspace",
                true,
                pending,
                true,
                cancel,
                confirm,
                None,
                window,
                &self.dialog_focus,
                colors,
                cx,
            ),
        })
    }
}

impl Render for TeamsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        self.end_compositions(window, cx);
        if let Some(panel) = &self.panel
            && panel.blur.is_none()
        {
            let name = panel.name.focus_handle(cx);
            let blur = cx.on_blur(&name, window, |this, _, cx| this.leave_name(cx));
            if let Some(panel) = &mut self.panel {
                panel.blur = Some(blur);
            }
        }
        let content = match &self.workspaces {
            None => Some(skeleton(&colors)),
            Some(Ok(workspaces)) if !workspaces.is_empty() => {
                let workspaces = workspaces.clone();
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap_8()
                        .child(self.render_tabs(&workspaces, &colors, window, cx))
                        .children(if self.creating {
                            Some(self.render_create(&colors, window, cx))
                        } else {
                            self.render_panel(window, &colors, cx)
                        }),
                )
            }
            _ => Some(self.render_create(&colors, window, cx)),
        };
        let dialog = self.render_dialog(window, &colors, cx);
        if dialog.is_none() {
            self.restore_focus(window, cx);
        } else if self.return_focus.is_none() {
            cx.defer_in(window, Self::focus_dialog);
        }
        div()
            .capture_key_down(|event, _, cx| {
                if event.is_held && event.keystroke.key == "enter" {
                    cx.stop_propagation();
                }
            })
            .on_key_down(cx.listener(Self::dialog_key))
            .on_key_down(cx.listener(Self::page_key))
            .child(
                div()
                    .id("team-page")
                    .when(dialog.is_some(), Accessible::a11y_hidden)
                    .flex()
                    .flex_col()
                    .gap_8()
                    .children(self.render_invitations(&colors, window, cx))
                    .children(content),
            )
            .children(dialog)
    }
}

fn close_menu(this: &mut TeamsView) {
    if let Some(panel) = &mut this.panel {
        panel.menu = None;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use desktop_runtime::ServiceError;
    use futures::{channel::oneshot, future::BoxFuture};
    use gpui::TestAppContext;
    use serde_json::Value;
    use zeroize::Zeroizing;

    use super::*;
    use crate::product::{
        account::{Account, User},
        cloud::calls::{SyncCommand, SyncState},
    };

    const WORKSPACE: &str = "5d8f2c1a-7b3e-4f6a-9c2d-1e0b7a6f5c4d";
    const VIEWER: &str = "7f1c2a9e-3b4d-4e5f-8a6b-9c0d1e2f3a4b";

    struct Cloud {
        hold: &'static [&'static str],
        held: Mutex<Vec<(&'static str, oneshot::Sender<Value>)>>,
        renames: Mutex<Vec<Value>>,
    }

    fn workspace(id: &str, name: &str) -> Value {
        json!({"id": id, "name": name, "kind": "shared", "owner_user_id": VIEWER,
            "share_slug": null, "logo_data": null, "workspace_memberships": [{"role": "owner"}]})
    }

    fn workspaces(name: &str) -> Value {
        json!([workspace(WORKSPACE, name)])
    }

    impl Cloud {
        fn holding(hold: &'static [&'static str]) -> Arc<Self> {
            Arc::new(Self {
                hold,
                held: Mutex::default(),
                renames: Mutex::default(),
            })
        }

        fn reply(&self, name: &'static str, value: Value) -> BoxFuture<'static, Result<Value>> {
            if !self.hold.contains(&name) {
                return Box::pin(async move { Ok(value) });
            }
            let (answer, answered) = oneshot::channel();
            self.held.lock().unwrap().push((name, answer));
            Box::pin(async move {
                answered
                    .await
                    .map_err(|_| ServiceError::Failed("unanswered".into()))
            })
        }

        fn take(&self, name: &str) -> oneshot::Sender<Value> {
            let mut held = self.held.lock().unwrap();
            let index = held
                .iter()
                .position(|(held, _)| *held == name)
                .unwrap_or_else(|| panic!("no {name} call is waiting"));
            held.remove(index).1
        }
    }

    impl CloudCalls for Cloud {
        fn rpc(&self, name: &'static str, body: Value) -> BoxFuture<'static, Result<Value>> {
            if name == "rename_workspace" {
                self.renames.lock().unwrap().push(body);
            }
            let value = match name {
                "get_workspace_access" => {
                    json!([{"workspace_role": "owner", "workspace_tier": "team",
                    "used_seats": 1, "seat_limit": 5, "capabilities": ["team.manage_members", "team.manage_workspace"]}])
                }
                "get_workspace_email_auto_join" => {
                    json!([{"domain": "acme.co", "enabled": true}])
                }
                "remove_workspace_domain" => Value::Null,
                _ => json!([]),
            };
            self.reply(name, value)
        }
        fn api(
            &self,
            _: reqwest::Method,
            _: String,
            _: Option<Value>,
        ) -> BoxFuture<'static, Result<Value>> {
            self.reply("verify_domain", Value::Null)
        }
        fn select(
            &self,
            _: &'static str,
            _: Vec<(&'static str, String)>,
        ) -> BoxFuture<'static, Result<Value>> {
            self.reply("workspaces", workspaces("Acme"))
        }
        fn open_web(
            &self,
            _: &'static str,
            _: Vec<(&'static str, String)>,
            _: Option<&'static str>,
        ) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn copy_text(&self, _: Zeroizing<String>) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn invitation_url(&self, invitation: &str, token: &str) -> Result<String> {
            Ok(format!(
                "https://anarlog.invalid/team/invite/{invitation}/#token={token}"
            ))
        }
        fn devices(&self) -> BoxFuture<'static, Result<Value>> {
            Box::pin(async { Ok(json!({})) })
        }
        fn sync_state(&self) -> BoxFuture<'static, Result<SyncState>> {
            Box::pin(async { Ok(SyncState::default()) })
        }
        fn sync(&self, _: SyncCommand) -> BoxFuture<'static, Result<Option<Zeroizing<String>>>> {
            Box::pin(async { Ok(None) })
        }
        fn refresh_account(&self, _: &mut App) {}
    }

    fn open(cx: &mut TestAppContext, cloud: Arc<Cloud>) -> Entity<TeamsView> {
        let view = cx.update(|cx| {
            cx.set_global(Account {
                user: Some(User {
                    id: VIEWER.into(),
                    email: Some("alex@acme.co".into()),
                    created_at: None,
                }),
                ..Account::default()
            });
            cx.new(|cx| TeamsView::new(cloud, cx))
        });
        cx.run_until_parked();
        view
    }

    #[gpui::test]
    fn signing_out_drops_a_workspace_list_still_on_its_way(cx: &mut TestAppContext) {
        let cloud = Cloud::holding(&["workspaces"]);
        let view = open(cx, cloud.clone());
        cx.update(|cx| cx.set_global(Account::default()));
        cx.run_until_parked();
        let _ = cloud.take("workspaces").send(workspaces("Acme"));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.workspaces.is_none() && view.panel.is_none());
        });
    }

    fn domains(view: &Entity<TeamsView>, cx: &mut TestAppContext) -> Vec<String> {
        view.read_with(cx, |view, _| {
            let panel = view.panel.as_ref().expect("the workspace is open");
            let Some(Ok(domains)) = &panel.domains else {
                panic!("the domain list has not loaded");
            };
            domains
                .iter()
                .map(|domain| domain.domain.to_string())
                .collect()
        })
    }

    #[gpui::test]
    fn a_domain_list_loaded_before_a_removal_does_not_bring_the_domain_back(
        cx: &mut TestAppContext,
    ) {
        let cloud = Cloud::holding(&["list_workspace_domains"]);
        let view = open(cx, cloud.clone());
        let acme = json!([{"domain": "acme.co", "status": "verified"}]);
        cloud
            .take("list_workspace_domains")
            .send(acme.clone())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(domains(&view, cx), ["acme.co"]);

        view.update(cx, |view, cx| view.load_panel(cx));
        cx.run_until_parked();
        let stale = cloud.take("list_workspace_domains");
        view.update(cx, |view, cx| view.remove_domain("acme.co".into(), cx));
        cx.run_until_parked();
        cloud
            .take("list_workspace_domains")
            .send(json!([]))
            .unwrap();
        cx.run_until_parked();
        stale.send(acme).unwrap();
        cx.run_until_parked();
        assert!(domains(&view, cx).is_empty());
    }

    #[gpui::test]
    fn a_domain_typed_while_another_is_added_stays_in_the_field(cx: &mut TestAppContext) {
        let cloud = Cloud::holding(&["verify_domain"]);
        let view = open(cx, cloud.clone());
        let input = view.read_with(cx, |view, _| {
            view.panel
                .as_ref()
                .expect("the workspace is open")
                .new_domain
                .clone()
        });
        input.update(cx, |input, cx| input.set_text("acme.co".into(), cx));
        view.update(cx, |view, cx| view.add_domain(cx));
        cx.run_until_parked();
        input.update(cx, |input, cx| input.set_text("example.com".into(), cx));
        cloud
            .take("verify_domain")
            .send(json!({"domain": "acme.co", "status": "unverified",
                "txt_record_name": "_anarlog-challenge.acme.co",
                "txt_record_value": "anarlog-domain-verification=token"}))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            input.read_with(cx, |input, _| input.buffer.text.clone()),
            "example.com"
        );
    }

    #[test]
    fn a_domain_claimed_again_after_verifying_waits_for_verification_again() {
        let verified = client::DomainClaim {
            domain: "acme.co".into(),
            verified: true,
            record_name: "_anarlog-challenge.acme.co".into(),
            record_value: "anarlog-domain-verification=old".into(),
        };
        let reclaimed = client::Domain {
            domain: "acme.co".into(),
            verified: false,
        };
        assert_eq!(
            waiting_record(&reclaimed, std::slice::from_ref(&verified)),
            None
        );
        let pending = client::DomainClaim {
            verified: false,
            ..verified
        };
        assert_eq!(
            waiting_record(&reclaimed, std::slice::from_ref(&pending)),
            Some(&pending)
        );
    }

    #[gpui::test]
    fn long_translated_dialog_buttons_stay_readable(cx: &mut TestAppContext) {
        let cloud = Cloud::holding(&[]);
        open(cx, cloud.clone());
        cx.update(|cx| i18n::set_locale("en", cx));
        let (view, cx) = cx.add_window_view(|_, cx| TeamsView::new(cloud, cx));
        cx.simulate_resize(gpui::size(px(500.), px(500.)));
        view.update(cx, |view, cx| view.open_dialog(Dialog::Delete, cx));
        for (locale, wraps) in [("en", false), ("ru", true)] {
            cx.update(|_, cx| i18n::set_locale(locale, cx));
            cx.run_until_parked();
            let cancel = cx.debug_bounds("dialog-cancel").unwrap();
            let confirm = cx.debug_bounds("dialog-confirm").unwrap();
            let label = cx.debug_bounds("dialog-confirm-label").unwrap();
            assert!(
                label.left() >= confirm.left() + px(12.)
                    && label.right() <= confirm.right() - px(12.),
                "{locale}: {label:?} leaves {confirm:?}"
            );
            assert_eq!(confirm.top() >= cancel.bottom(), wraps, "{locale}");
        }
    }

    #[test]
    fn signed_in_team_settings_are_tagged_with_the_language_they_are_shown_in() {
        use crate::{test_support::block_until, ui::a11y::TestA11yWindow};
        use gpui::Role as Kind;

        let window = TestA11yWindow::open(
            gpui::size(px(900.), px(1600.)),
            |cx| {
                cx.set_global(i18n::LocaleState::new("en"));
                cx.set_global(Account {
                    user: Some(User {
                        id: VIEWER.into(),
                        email: Some("alex@acme.co".into()),
                        created_at: None,
                    }),
                    ..Account::default()
                });
            },
            |_, cx| {
                let mut view = TeamsView::new(Cloud::holding(&[]), cx);
                view.open_advanced(cx);
                view
            },
        );
        block_until("the domain list", || {
            window
                .draw_tree()
                .try_find(Kind::Button, "Add domain")
                .is_some()
        });
        let check = |locale: &str, controls: &[(Kind, &'static str)]| {
            let tree = window.draw_tree();
            for &(role, msgid) in controls {
                let text = i18n::t_resolved_for(locale, msgid);
                let node = tree.find(role, text.text);
                assert_eq!(
                    node.effective_language(),
                    Some(text.locale),
                    "{msgid} in {locale}"
                );
                assert_eq!(node.disabled(), msgid == "Add domain", "{msgid}");
            }
        };
        for locale in ["ko", "ar", "en"] {
            window.set_locale(locale);
            check(
                locale,
                &[
                    (Kind::Group, "Join automatically with a work email"),
                    (Kind::TextInput, "Email domain"),
                    (Kind::Button, "Add domain"),
                    (Kind::Button, "Add members"),
                    (Kind::Button, "Manage workspace billing"),
                    (Kind::Button, "Delete workspace"),
                ],
            );
            window.update_view(|view, _, cx| view.open_dialog(Dialog::Delete, cx));
            check(
                locale,
                &[(Kind::Button, "Cancel"), (Kind::Button, "Delete workspace")],
            );
            let (title, title_locale) = i18n::tf_resolved_for(
                locale,
                "Delete {workspaceName} for everyone?",
                &[("workspaceName", "Acme")],
            );
            let tree = window.draw_tree();
            let dialog = tree.find(Kind::Dialog, &title);
            assert_eq!(dialog.effective_language(), Some(title_locale));
            let hidden = |mut node: crate::ui::a11y::test_tree::Node| loop {
                if node.raw().is_hidden() {
                    break true;
                }
                match node.parent() {
                    Some(parent) => node = parent,
                    None => break false,
                }
            };
            assert!(!hidden(dialog));
            assert!(hidden(tree.find(
                Kind::Button,
                i18n::t_resolved_for(locale, "Add members").text
            )));
            window.update_view(|view, _, cx| {
                if let Some(panel) = &mut view.panel {
                    panel.dialog = None;
                }
                cx.notify();
            });
        }
    }

    #[test]
    fn add_members_can_be_cancelled_with_or_without_an_email_but_not_while_sending() {
        use crate::ui::a11y::TestA11yWindow;
        use gpui::Role as Kind;

        let cloud = Cloud::holding(&["create_workspace_invitation"]);
        let calls = cloud.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(900.), px(900.)),
            |cx| {
                cx.set_global(i18n::LocaleState::new("en"));
                cx.set_global(Account {
                    user: Some(User {
                        id: VIEWER.into(),
                        email: Some("alex@acme.co".into()),
                        created_at: None,
                    }),
                    ..Account::default()
                });
            },
            |_, cx| TeamsView::new(calls, cx),
        );
        let sending = || cloud.held.lock().unwrap().len();
        let shown = || {
            let tree = window.draw_tree();
            tree.try_find(Kind::Dialog, "Add members").is_some()
        };
        let press = |name: &str, enabled: bool| {
            let tree = window.draw_tree();
            let dialog = tree.find(Kind::Dialog, "Add members");
            let button = dialog.find(Kind::Button, name);
            assert_eq!(button.disabled(), !enabled, "{name}");
            window.press(button.id);
        };
        let open = |email: &str| {
            window.press(window.draw_tree().find(Kind::Button, "Add members").id);
            window.update_view(|view, _, cx| {
                let input = view.panel.as_ref().unwrap().invite_email.clone();
                input.update(cx, |input, cx| input.set_text(email.into(), cx));
            });
        };

        for email in ["", "  ", "sam@example.invalid"] {
            open(email);
            if email.trim().is_empty() {
                press("Add members", false);
            }
            press("Cancel", true);
            assert!(!shown(), "{email:?} keeps the dialog open");
            assert_eq!(sending(), 0, "{email:?} was sent");
        }

        open("sam@example.invalid");
        press("Add members", true);
        press("Add members", false);
        press("Cancel", false);
        assert!(shown());
        assert_eq!(sending(), 1);
        drop(cloud.take("create_workspace_invitation"));
        window.platform.dispatcher.run_until_parked();
        press("Cancel", true);
        assert!(!shown());
        assert_eq!(sending(), 0);
    }

    #[test]
    fn team_dialogs_keep_the_keyboard_inside_and_return_it_when_they_close() {
        use crate::ui::a11y::TestA11yWindow;
        use gpui::{
            EntityInputHandler, KeyUpEvent, Keystroke, MouseDownEvent, MouseUpEvent, PlatformInput,
            Role as Kind,
        };

        let cloud = Cloud::holding(&["delete_workspace", "create_workspace_invitation"]);
        let calls = cloud.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(500.), px(500.)),
            |cx| {
                cx.set_global(i18n::LocaleState::new("en"));
                cx.set_global(Account {
                    user: Some(User {
                        id: VIEWER.into(),
                        email: Some("alex@acme.co".into()),
                        created_at: None,
                    }),
                    ..Account::default()
                });
            },
            |_, cx| TeamsView::new(calls, cx),
        );
        window.draw_tree();
        let sent = || cloud.held.lock().unwrap().len();
        let shown = || !window.draw_tree().root().items(Kind::Dialog).is_empty();
        let focused = || {
            let tree = window.draw_tree();
            (tree.focused().role(), tree.focused().label().to_owned())
        };
        let press = |key: &'static str| {
            let keystroke = Keystroke::parse(key).unwrap();
            window.app.update(|cx| {
                cx.update_window(window.window.into(), |_, window, cx| {
                    window.dispatch_keystroke(keystroke.clone(), cx);
                    let up = PlatformInput::KeyUp(KeyUpEvent { keystroke });
                    window.dispatch_event(up, cx);
                })
                .unwrap()
            });
            window.platform.dispatcher.run_until_parked();
            focused()
        };
        let button = |name: &str| (Kind::Button, name.to_owned());
        let email = window.update_view(|view, window, cx| {
            let panel = view.panel.as_ref().unwrap();
            let behind = panel.name.focus_handle(cx).tab_stop(true);
            behind.focus(window, cx);
            panel.invite_email.clone()
        });
        let name_has_focus = || {
            window.update_view(|view, window, cx| {
                let panel = view.panel.as_ref().unwrap();
                panel.name.focus_handle(cx).is_focused(window)
            })
        };

        let field = (Kind::TextInput, String::new());
        window.update_view(|view, _, cx| view.open_dialog(Dialog::Invite, cx));
        assert_eq!(focused(), field);
        assert!(!name_has_focus());
        assert_eq!(press("tab"), button("Cancel"));
        assert_eq!(press("tab"), field, "Add members waits for an email");
        window.update_view(|_, window, cx| {
            email.update(cx, |input, cx| {
                input.set_text("sam@example.invalid".into(), cx);
                input.replace_and_mark_text_in_range(None, "に", None, window, cx);
            })
        });
        for key in ["escape", "tab"] {
            assert_eq!(press(key), field, "{key} belongs to the composition");
        }
        window.update_view(|_, window, cx| {
            email.update(cx, |input, cx| input.unmark_text(window, cx))
        });
        assert_eq!(press("shift-tab"), button("Add members"));
        assert_eq!(press("shift-tab"), button("Cancel"));
        press("escape");
        assert!(!shown() && name_has_focus());
        let typed = window.update_view(|_, _, cx| email.read(cx).buffer.text.clone());
        assert_eq!(typed, "sam@example.invalidに");
        assert_eq!(sent(), 0);

        let dialog_button = |name: &str| {
            let tree = window.draw_tree();
            let dialog = tree.root().items(Kind::Dialog)[0];
            let button = dialog.find(Kind::Button, name);
            (button.id, button.raw().bounds().unwrap())
        };
        let click = |name: &str| {
            let (_, bounds) = dialog_button(name);
            let position = gpui::point(
                px(((bounds.x0 + bounds.x1) / 2.) as f32),
                px(((bounds.y0 + bounds.y1) / 2.) as f32),
            );
            window.app.update(|cx| {
                cx.update_window(window.window.into(), |_, window, cx| {
                    let down = MouseDownEvent {
                        position,
                        click_count: 1,
                        ..Default::default()
                    };
                    window.dispatch_event(PlatformInput::MouseDown(down), cx);
                    let up = MouseUpEvent {
                        position,
                        click_count: 1,
                        ..Default::default()
                    };
                    window.dispatch_event(PlatformInput::MouseUp(up), cx);
                })
                .unwrap()
            });
            window.platform.dispatcher.run_until_parked();
        };
        let compose = || {
            window.update_view(|_, window, cx| {
                email.update(cx, |input, cx| {
                    input.set_text("sam@example.invalid".into(), cx);
                    input.replace_and_mark_text_in_range(None, "に", None, window, cx);
                })
            })
        };
        for pointer in [true, false] {
            window.update_view(|view, _, cx| view.open_dialog(Dialog::Invite, cx));
            assert_eq!(focused(), field);
            compose();
            if pointer {
                click("Cancel");
            } else {
                window.press(dialog_button("Cancel").0);
            }
            assert!(!shown());
            window.update_view(|view, _, cx| view.open_dialog(Dialog::Delete, cx));
            focused();
            assert_eq!(press("tab"), button("Cancel"));
            press("escape");
            assert!(!shown(), "an abandoned composition holds another dialog");
            window.update_view(|view, _, cx| view.open_dialog(Dialog::Invite, cx));
            assert_eq!(focused(), field);
            assert_eq!(press("tab"), button("Cancel"));
            assert_eq!(press("shift-tab"), field);
            press("escape");
            assert!(!shown() && name_has_focus());
        }

        window.update_view(|view, _, cx| view.open_dialog(Dialog::Invite, cx));
        assert_eq!(focused(), field);
        compose();
        window.press(dialog_button("Add members").0);
        drop(cloud.take("create_workspace_invitation"));
        window.platform.dispatcher.run_until_parked();
        assert_eq!(focused(), button("Add members"));
        let failed = window.update_view(|view, _, _| {
            let panel = view.panel.as_ref().unwrap();
            panel.dialog_error.is_some()
        });
        assert!(
            failed,
            "ending a composition hides why the invitation failed"
        );
        assert_eq!(press("tab"), field);
        assert_eq!(press("tab"), button("Cancel"));
        press("escape");
        assert!(!shown() && name_has_focus());

        window.update_view(|view, _, cx| view.open_dialog(Dialog::Delete, cx));
        let dialog = (Kind::Dialog, "Delete Acme for everyone?".to_owned());
        for key in ["enter", "space"] {
            assert_eq!(press(key), dialog, "{key} has nothing to press yet");
        }
        assert_eq!(press("tab"), button("Cancel"));
        assert_eq!(press("tab"), button("Delete workspace"));
        assert_eq!(sent(), 0);
        for key in ["enter", "enter", "space", "escape"] {
            assert_eq!(press(key), button("Delete workspace"));
        }
        for key in ["tab", "shift-tab"] {
            assert_eq!(press(key), dialog, "both buttons are off while deleting");
        }
        assert_eq!(sent(), 1);
        drop(cloud.take("delete_workspace"));
        window.platform.dispatcher.run_until_parked();
        assert!(shown());
        assert_eq!(press("tab"), button("Cancel"));
        press("enter");
        assert!(!shown() && name_has_focus());
        assert_eq!(sent(), 0);
    }

    #[test]
    fn passing_through_the_workspace_name_never_sends_a_rename_nobody_asked_for() {
        use crate::ui::a11y::TestA11yWindow;
        use gpui::{EntityInputHandler, KeyDownEvent, Keystroke, PlatformInput};

        let cloud = Cloud::holding(&[
            "workspaces",
            "rename_workspace",
            "set_workspace_email_auto_join",
            "set_workspace_logo",
        ]);
        let calls = cloud.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(900.), px(900.)),
            |cx| {
                cx.set_global(i18n::LocaleState::new("en"));
                cx.set_global(Account {
                    user: Some(User {
                        id: VIEWER.into(),
                        email: Some("alex@acme.co".into()),
                        created_at: None,
                    }),
                    ..Account::default()
                });
            },
            |_, cx| TeamsView::new(calls, cx),
        );
        let settle = || {
            window.platform.dispatcher.run_until_parked();
            window.draw_tree();
        };
        let named = |name: &str| {
            settle();
            cloud.take("workspaces").send(workspaces(name)).unwrap();
            settle();
        };
        let press = |key: &'static str, is_held: bool| {
            let event = KeyDownEvent {
                keystroke: Keystroke::parse(key).unwrap(),
                is_held,
                prefer_character_input: false,
            };
            window.app.update(|cx| {
                cx.update_window(window.window.into(), |_, window, cx| {
                    window.dispatch_event(PlatformInput::KeyDown(event), cx);
                })
                .unwrap()
            });
            settle();
        };
        let renames = || {
            let held = cloud.held.lock().unwrap();
            held.iter()
                .filter(|(name, _)| *name == "rename_workspace")
                .count()
        };
        settle();
        window.platform.dispatcher.advance_clock(super::POLL);
        named("Acme");
        let name = window.update_view(|view, _, _| view.panel.as_ref().unwrap().name.clone());
        let focus = || {
            window.update_view(|_, window, cx| name.focus_handle(cx).focus(window, cx));
            settle();
        };
        let state = || {
            window.update_view(|_, window, cx| {
                let focused = name.focus_handle(cx).is_focused(window);
                (name.read(cx).buffer.text.clone(), focused)
            })
        };
        let marked = || window.update_view(|_, _, cx| name.read(cx).buffer.marked.is_some());
        let compose = |text: &str| {
            window.update_view(|_, window, cx| {
                name.update(cx, |input, cx| {
                    input.replace_and_mark_text_in_range(None, text, None, window, cx)
                })
            })
        };

        window.update_view(|view, _, cx| view.refresh(cx));
        named("Renamed elsewhere");
        focus();
        press("tab", false);
        assert_eq!(state(), ("Renamed elsewhere".into(), false));
        assert_eq!(renames(), 0);

        for (text, cancelled) in [("한", "Renamed elsewhere"), ("Renamed elsewhere", "")] {
            focus();
            if cancelled.is_empty() {
                window.update_view(|_, _, cx| name.update(cx, |input, cx| input.select_all(cx)));
            }
            compose(text);
            let composing = state();
            window.update_view(|view, _, cx| view.refresh(cx));
            named("Renamed again");
            assert_eq!(state(), composing, "a composition is replaced");
            assert!(marked(), "a composition is ended");
            compose("");
            assert_eq!(state().0, cancelled);
            press("tab", false);
            assert_eq!(renames(), 0, "a cancelled composition sends the old name");
            assert_eq!(state(), ("Renamed again".into(), false));
            window.update_view(|view, _, cx| view.refresh(cx));
            named("Renamed elsewhere");
            assert_eq!(state().0, "Renamed elsewhere");
        }

        focus();
        compose("한");
        for key in ["tab", "escape"] {
            press(key, false);
            assert_eq!(state(), ("Renamed elsewhere한".into(), true), "{key}");
        }
        window.update_view(|_, window, cx| window.blur(cx));
        settle();
        assert_eq!(renames(), 1);
        drop(cloud.take("rename_workspace"));
        settle();
        focus();
        press("tab", false);
        assert!(!state().1, "an abandoned composition holds Tab");
        drop(cloud.take("rename_workspace"));
        settle();

        focus();
        press("enter", false);
        drop(cloud.take("rename_workspace"));
        settle();
        press("enter", true);
        assert_eq!(renames(), 0, "holding Enter sends the failed name again");
        window.update_view(|view, _, cx| view.refresh(cx));
        settle();
        let stale = cloud.take("workspaces");
        press("enter", false);
        press("tab", false);
        cloud.take("rename_workspace").send(Value::Null).unwrap();
        settle();
        assert_eq!(renames(), 0, "the saved name is sent again");
        let _ = stale.send(workspaces("Renamed elsewhere"));
        drop(cloud.take("workspaces"));
        settle();
        assert_eq!(state(), ("Renamed elsewhere한".into(), false));

        let type_x = || {
            focus();
            window.update_view(|_, window, cx| {
                name.update(cx, |input, cx| {
                    input.replace_text_in_range(None, "x", window, cx)
                })
            });
        };
        type_x();
        press("enter", false);
        window.update_view(|_, _, cx| {
            name.update(cx, |input, cx| {
                input.set_text("Renamed elsewhere한".into(), cx)
            })
        });
        settle();
        press("tab", false);
        cloud.take("rename_workspace").send(Value::Null).unwrap();
        settle();
        assert_eq!(state(), ("Renamed elsewhere한".into(), false));
        assert_eq!(
            renames(),
            1,
            "changing the name back while it saves is lost"
        );
        cloud.take("rename_workspace").send(Value::Null).unwrap();
        settle();

        for (saved, shown) in [
            (true, "Renamed elsewhere한x"),
            (false, "Renamed elsewhere한xx"),
        ] {
            type_x();
            press("enter", false);
            press("escape", false);
            let reply = cloud.take("rename_workspace");
            let _ = saved.then(|| reply.send(Value::Null));
            settle();
            assert_eq!(renames(), 0, "Escape while saving sends the old name");
            assert_eq!(state(), (shown.into(), false));
            focus();
            press("tab", false);
            assert_eq!(renames(), 0, "a name given up with Escape is sent");
        }
        type_x();
        press("enter", false);
        type_x();
        press("tab", false);
        drop(cloud.take("rename_workspace"));
        settle();
        assert_eq!(renames(), 1, "an edit made while a save fails is lost");
        cloud.take("rename_workspace").send(Value::Null).unwrap();
        settle();

        let leave_while_busy = || {
            type_x();
            press("tab", false);
            assert_eq!(renames(), 0);
        };
        let answer = |name: &str| {
            cloud.take(name).send(Value::Null).unwrap();
            settle();
            assert_eq!(renames(), 1, "the edit left behind by {name} is lost");
        };
        window.update_view(|view, _, cx| view.set_auto_join(true, cx));
        leave_while_busy();
        answer("set_workspace_email_auto_join");
        cloud.take("rename_workspace").send(Value::Null).unwrap();
        settle();
        window.update_view(|view, _, cx| view.set_logo(None, cx));
        leave_while_busy();
        answer("set_workspace_logo");
    }

    #[test]
    fn a_name_that_could_not_be_saved_waits_in_its_own_workspace() {
        use crate::ui::a11y::TestA11yWindow;
        use gpui::Keystroke;

        const OTHER: &str = "2c4e6a8b-1d3f-4a5b-8c7d-9e0f1a2b3c4d";
        let cloud = Cloud::holding(&["workspaces", "rename_workspace"]);
        let calls = cloud.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(900.), px(900.)),
            |cx| {
                cx.set_global(i18n::LocaleState::new("en"));
                cx.set_global(Account {
                    user: Some(User {
                        id: VIEWER.into(),
                        email: Some("alex@acme.co".into()),
                        created_at: None,
                    }),
                    ..Account::default()
                });
            },
            |_, cx| TeamsView::new(calls, cx),
        );
        let settle = || {
            window.platform.dispatcher.run_until_parked();
            window.draw_tree();
        };
        let listed = |workspaces: Value| {
            settle();
            cloud.take("workspaces").send(workspaces).unwrap();
            settle();
        };
        let press = |key: &'static str| {
            let key = Keystroke::parse(key).unwrap();
            window.app.update(|cx| {
                cx.update_window(window.window.into(), |_, window, cx| {
                    window.dispatch_keystroke(key, cx);
                })
                .unwrap()
            });
            settle();
        };
        let name = || {
            window.update_view(|view, _, cx| {
                let name = &view.panel.as_ref().unwrap().name;
                name.read(cx).buffer.text.clone()
            })
        };
        let focus = || {
            window.update_view(|view, window, cx| {
                let name = view.panel.as_ref().unwrap().name.focus_handle(cx);
                name.focus(window, cx);
            });
            settle();
        };
        let edit = |text: &str| {
            focus();
            window.update_view(|view, _, cx| {
                let name = view.panel.as_ref().unwrap().name.clone();
                name.update(cx, |input, cx| input.set_text(text.into(), cx));
            });
        };
        let select = |id: &str| {
            window.update_view(|view, _, cx| view.select_workspace(id.into(), cx));
            settle();
        };
        let both = || json!([workspace(WORKSPACE, "Acme"), workspace(OTHER, "Contoso")]);
        let list = |workspaces: Value| {
            window.update_view(|view, _, cx| view.refresh(cx));
            listed(workspaces);
        };
        let renames = || std::mem::take(&mut *cloud.renames.lock().unwrap());
        let rename = |id: &str, name: &str| json!({"p_workspace_id": id, "p_name": name});

        listed(both());
        edit("Acme Labs");
        press("tab");
        drop(cloud.take("rename_workspace"));
        settle();
        assert_eq!(renames(), [rename(WORKSPACE, "Acme Labs")]);
        select(OTHER);
        assert_eq!(name(), "Contoso");
        focus();
        press("tab");
        select(WORKSPACE);
        assert_eq!(name(), "Acme Labs", "the typed name is lost");
        focus();
        press("tab");
        assert_eq!(
            renames(),
            [] as [Value; 0],
            "a rejected name is sent unasked"
        );
        focus();
        press("enter");
        assert_eq!(renames(), [rename(WORKSPACE, "Acme Labs")]);

        list(json!([workspace(OTHER, "Contoso")]));
        assert_eq!(name(), "Contoso");
        list(both());
        select(WORKSPACE);
        assert_eq!(name(), "Acme Labs");
        focus();
        press("escape");
        assert_eq!(name(), "Acme");
        select(OTHER);
        select(WORKSPACE);
        window.update_view(|view, _, cx| view.refresh(cx));
        settle();
        let stale = cloud.take("workspaces");
        cloud.take("rename_workspace").send(Value::Null).unwrap();
        settle();
        let _ = stale.send(both());
        settle();
        assert_eq!(name(), "Acme Labs", "a late reply is lost");
        focus();
        press("tab");
        assert_eq!(renames(), [] as [Value; 0], "a late reply is undone");
        select(OTHER);
        assert_eq!(name(), "Contoso", "a late reply renames another workspace");
        focus();
        press("tab");
        assert_eq!(renames(), [] as [Value; 0]);
    }

    #[test]
    fn accessibility_presses_reach_a_button_once_and_never_what_covers_it() {
        use crate::ui::a11y::TestA11yWindow;

        #[derive(Default)]
        struct Page {
            covered: bool,
            disabled: bool,
            saved: usize,
            deleted: usize,
        }

        impl Render for Page {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let colors = theme(window);
                let enabled = !self.disabled;
                div()
                    .size_full()
                    .child(
                        button(
                            "save",
                            i18n::LocalizedText::english("Save"),
                            Variant::Primary,
                            true,
                            None,
                            enabled,
                            &colors,
                        )
                        .when(enabled, |view| {
                            view.on_click(cx.listener(|this, _, _, _| this.saved += 1))
                        }),
                    )
                    .when(self.covered, |view| {
                        view.child(
                            div()
                                .id("delete")
                                .absolute()
                                .inset_0()
                                .occlude()
                                .on_click(cx.listener(|this, _, _, _| this.deleted += 1)),
                        )
                    })
            }
        }

        let window = TestA11yWindow::open(
            gpui::size(px(200.), px(100.)),
            |cx| cx.set_global(i18n::LocaleState::new("en")),
            |_, _| Page::default(),
        );
        for (covered, disabled, saved) in [
            (false, false, 1),
            (true, false, 1),
            (false, true, 1),
            (false, false, 2),
        ] {
            window.update_view(|page, _, cx| {
                page.covered = covered;
                page.disabled = disabled;
                cx.notify();
            });
            let tree = window.draw_tree();
            let save = tree.find(gpui::Role::Button, "Save");
            assert_eq!(save.disabled(), disabled);
            assert_eq!(save.clickable(), !disabled);
            window.press(save.id);
            assert_eq!(
                window.update_view(|page, _, _| (page.saved, page.deleted)),
                (saved, 0)
            );
        }
    }

    #[test]
    fn pressing_a_covered_role_picker_never_changes_another_members_role() {
        use crate::{test_support::block_until, ui::a11y::TestA11yWindow};
        use gpui::Role as Kind;

        let cloud = Cloud::holding(&[
            "list_workspace_members_with_profiles",
            "set_workspace_membership_role",
        ]);
        let calls = cloud.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(900.), px(1600.)),
            |cx| {
                cx.set_global(i18n::LocaleState::new("en"));
                cx.set_global(Account {
                    user: Some(User {
                        id: VIEWER.into(),
                        email: Some("alex@acme.co".into()),
                        created_at: None,
                    }),
                    ..Account::default()
                });
            },
            |_, cx| TeamsView::new(calls, cx),
        );
        let waiting = |name: &str| {
            cloud
                .held
                .lock()
                .unwrap()
                .iter()
                .any(|(held, _)| *held == name)
        };
        block_until("the member list request", || {
            window.draw_tree();
            waiting("list_workspace_members_with_profiles")
        });
        let members = (1..=4)
            .map(|index| {
                json!({"user_id": format!("member-{index}"), "user_email": format!("{index}@acme.co"),
                    "user_name": format!("Member {index}"), "role": "member"})
            })
            .collect::<Vec<_>>();
        cloud
            .take("list_workspace_members_with_profiles")
            .send(json!(members))
            .unwrap();
        block_until("the role pickers", || {
            window.draw_tree().root().items(Kind::ComboBox).len() == 4
        });

        window.press(window.draw_tree().root().items(Kind::ComboBox)[0].id);
        let open = Some(Menu::Role("member-1".into()));
        let menu = |view: &TeamsView| view.panel.as_ref().unwrap().menu.clone();
        assert!(window.update_view(|view, _, _| menu(view)) == open);
        let tree = window.draw_tree();
        let covered = tree
            .root()
            .items(Kind::ComboBox)
            .into_iter()
            .filter(|picker| {
                let at = picker.raw().bounds().unwrap();
                let (x, y) = ((at.x0 + at.x1) / 2., (at.y0 + at.y1) / 2.);
                tree.root()
                    .items(Kind::ListBoxOption)
                    .iter()
                    .filter_map(|option| option.raw().bounds())
                    .any(|b| b.x0 < x && x < b.x1 && b.y0 < y && y < b.y1)
            })
            .map(|picker| picker.id)
            .collect::<Vec<_>>();
        assert!(!covered.is_empty(), "{}", tree.outline());
        for picker in covered {
            window.press(picker);
            assert!(window.update_view(|view, _, _| menu(view)) == open);
        }
        assert!(!waiting("set_workspace_membership_role"));

        window.press(window.draw_tree().find(Kind::ListBoxOption, "Admin").id);
        assert!(waiting("set_workspace_membership_role"));
    }

    fn access(tier: WorkspaceTier, capabilities: &[&str]) -> Access {
        Access {
            role: Role::Owner,
            tier,
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
            used_seats: 1,
        }
    }

    #[test]
    fn admins_cannot_change_or_remove_owners_and_only_the_primary_owner_transfers() {
        let admin = |member, primary| {
            member_controls(member, primary, false, Some(Role::Admin), false, true)
        };
        assert_eq!(
            admin(Role::Member, false),
            MemberControls {
                edit_role: true,
                remove: true,
                transfer: false
            }
        );
        assert!(!admin(Role::Owner, false).edit_role && !admin(Role::Owner, false).remove);
        assert!(!admin(Role::Admin, false).edit_role);

        let owner = |member, primary, viewer_primary| {
            member_controls(
                member,
                primary,
                false,
                Some(Role::Owner),
                viewer_primary,
                true,
            )
        };
        assert!(!owner(Role::Owner, false, false).edit_role);
        assert!(owner(Role::Owner, false, true).remove && owner(Role::Owner, false, true).transfer);
        assert!(!owner(Role::Owner, true, false).remove);
        let viewer = member_controls(Role::Owner, true, true, Some(Role::Owner), true, true);
        assert!(viewer.edit_role && !viewer.remove && !viewer.transfer);
        assert_eq!(
            member_controls(Role::Member, false, false, Some(Role::Owner), true, false),
            MemberControls {
                edit_role: false,
                remove: false,
                transfer: false
            }
        );
        let team = Caps::new(
            Role::Owner,
            Some(&access(
                WorkspaceTier::Team,
                &["team.manage_members", "team.manage_policies"],
            )),
        );
        assert!(team.manage_members && team.paid && !team.manage_policies);
        assert!(
            !Caps::new(
                Role::Member,
                Some(&access(WorkspaceTier::Enterprise, &["team.manage_members"]))
            )
            .manage_members
        );
    }

    #[test]
    fn saving_policies_keeps_settings_the_plan_cannot_configure() {
        let current = Policy {
            allowed_share_scopes: vec!["restricted".into(), "workspace".into(), "public".into()],
            default_share_scope: "workspace".into(),
            retention_days: Some(30),
            model_training_opt_out: true,
            consent_notification_enabled: false,
            require_sso: true,
        };
        let limited = Caps::default();
        let saved = policy_to_save(&current, true, false, "", false, limited);
        assert_eq!(
            saved.allowed_share_scopes,
            ["restricted", "workspace", "link"]
        );
        assert_eq!((saved.retention_days, saved.require_sso), (Some(30), true));
        assert!(!saved.consent_notification_enabled);

        let enterprise = Caps {
            retention: true,
            sso: true,
            ..Caps::default()
        };
        let saved = policy_to_save(&current, false, false, " ", false, enterprise);
        assert_eq!((saved.retention_days, saved.require_sso), (None, false));
        assert_eq!(
            policy_to_save(&current, false, false, "90", true, enterprise).retention_days,
            Some(90)
        );
    }
}

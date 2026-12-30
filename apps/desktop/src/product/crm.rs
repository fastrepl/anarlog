use std::{collections::HashMap, sync::Arc};

use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError};
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Render, SharedString, Subscription, Task, Window,
    div, img, prelude::*, px,
};
use serde_json::{Value, json};

use super::{
    account,
    controls::{dropdown, icon, menu_panel},
    integrations::{self, Connection, Integrations},
    local::imports_view::{
        connect_group, group_button, group_caret, hover_label, menu_entry, spinner,
    },
};
use crate::{
    application::toasts,
    ui::theme::{MEDIUM, Theme, radius, theme},
};

#[derive(Debug, PartialEq, Eq)]
pub struct Provider {
    pub id: &'static str,
    pub name: &'static str,
    pub nango: &'static str,
}

impl Provider {
    pub fn icon(&self) -> String {
        format!("product/brands/{}.svg", self.id)
    }
}

pub const PROVIDERS: &[Provider] = &[
    Provider {
        id: "hubspot",
        name: "HubSpot",
        nango: "hubspot",
    },
    Provider {
        id: "attio",
        name: "Attio",
        nango: "attio",
    },
    Provider {
        id: "salesforce",
        name: "Salesforce",
        nango: "salesforce",
    },
    Provider {
        id: "pipedrive",
        name: "Pipedrive",
        nango: "pipedrive",
    },
    Provider {
        id: "close",
        name: "Close",
        nango: "close",
    },
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contact {
    pub name: Option<String>,
    pub email: Option<String>,
    pub company_name: Option<String>,
    pub job_title: Option<String>,
    pub phone: Option<String>,
    pub linkedin_url: Option<String>,
    pub url: Option<String>,
}

impl Contact {
    fn from_value(value: &Value) -> Self {
        let text = |key: &str| value[key].as_str().map(str::to_owned);
        Self {
            name: text("name"),
            email: text("email"),
            company_name: text("companyName"),
            job_title: text("jobTitle"),
            phone: text("phone"),
            linkedin_url: text("linkedinUrl"),
            url: text("url"),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub email: String,
    pub organization_id: String,
    pub job_title: String,
    pub phone: String,
    pub linkedin: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub name: Option<String>,
    pub email: Option<String>,
    pub company_name: Option<String>,
    pub job_title: Option<String>,
    pub phone: Option<String>,
    pub linkedin_username: Option<String>,
}

impl Changes {
    pub fn labels(&self) -> Vec<&'static str> {
        [
            (self.name.is_some(), "name"),
            (self.email.is_some(), "email"),
            (self.company_name.is_some(), "company"),
            (self.job_title.is_some(), "job title"),
            (self.phone.is_some(), "phone"),
            (self.linkedin_username.is_some(), "LinkedIn"),
        ]
        .into_iter()
        .filter_map(|(filled, label)| filled.then_some(label))
        .collect()
    }
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub fn linkedin_username(url: Option<&str>) -> Option<String> {
    static PROFILE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)linkedin\.com/in/([^/?#]+)").expect("valid LinkedIn pattern")
    });
    let value = clean(url)?;
    if let Some(name) = PROFILE
        .captures(&value)
        .and_then(|captures| captures.get(1))
    {
        return Some(decode(name.as_str()));
    }
    (!value.contains('/') && !value.contains('.')).then_some(value)
}

fn decode(value: &str) -> String {
    url::form_urlencoded::parse(format!("v={value}").as_bytes())
        .next()
        .map(|(_, decoded)| decoded.into_owned())
        .unwrap_or_else(|| value.to_owned())
}

pub fn plan(person: &Person, contact: &Contact) -> Changes {
    let empty = |value: &str| value.trim().is_empty();
    let fill = |local: &str, remote: Option<&str>| {
        if empty(local) { clean(remote) } else { None }
    };
    Changes {
        name: fill(&person.name, contact.name.as_deref()),
        email: fill(&person.email, contact.email.as_deref()),
        company_name: fill(&person.organization_id, contact.company_name.as_deref()),
        job_title: fill(&person.job_title, contact.job_title.as_deref()),
        phone: fill(&person.phone, contact.phone.as_deref()),
        linkedin_username: if empty(&person.linkedin) {
            linkedin_username(contact.linkedin_url.as_deref())
        } else {
            None
        },
    }
}

pub fn pick_best(person: &Person, contacts: Vec<Contact>) -> Option<(Contact, Changes)> {
    let mut best: Option<(Contact, Changes)> = None;
    for contact in contacts {
        let changes = plan(person, &contact);
        if best
            .as_ref()
            .is_none_or(|(_, current)| changes.labels().len() > current.labels().len())
        {
            best = Some((contact, changes));
        }
    }
    best
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    NotConnected,
    NoMatch(Vec<&'static str>),
    Matched {
        provider: &'static str,
        contact: Box<Contact>,
        changes: Changes,
    },
}

pub fn connected(connections: &[Connection]) -> Vec<(&'static Provider, String)> {
    PROVIDERS
        .iter()
        .filter_map(|provider| {
            integrations::find(connections, provider.nango)
                .filter(|connection| connection.ready())
                .map(|connection| (provider, connection.connection_id.clone()))
        })
        .collect()
}

pub async fn search(
    service: &dyn Integrations,
    provider: &Provider,
    connection: String,
    email: Option<String>,
    name: Option<String>,
) -> Result<Vec<Contact>> {
    let response = service
        .post(
            "/crm/search-contacts".into(),
            json!({"provider": provider.id, "connection_id": connection, "email": email, "name": name}),
        )
        .await
        .map_err(|_| integrations::failure(format!("Failed to look up contacts in {}", provider.name)))?;
    Ok(response["contacts"]
        .as_array()
        .map(|contacts| contacts.iter().map(Contact::from_value).collect())
        .unwrap_or_default())
}

pub async fn enrich(
    service: &dyn Integrations,
    runtime: &RuntimeHandle,
    person: Person,
    owner: String,
) -> Result<Outcome> {
    let connections = service.connections().await?;
    let connected = connected(&connections);
    if connected.is_empty() {
        return Ok(Outcome::NotConnected);
    }
    let names = connected
        .iter()
        .map(|(provider, _)| provider.name)
        .collect();
    let email = clean(Some(&person.email));
    let name = clean(Some(&person.name));
    if email.is_none() && name.is_none() {
        return Ok(Outcome::NoMatch(names));
    }
    let mut first_error = None;
    for (provider, connection) in connected {
        let contacts =
            match search(service, provider, connection, email.clone(), name.clone()).await {
                Ok(contacts) => contacts,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
        let Some((contact, changes)) = pick_best(&person, contacts) else {
            continue;
        };
        if changes != Changes::default() {
            apply(runtime, person.id.clone(), owner, changes.clone()).await?;
        }
        return Ok(Outcome::Matched {
            provider: provider.name,
            contact: Box::new(contact),
            changes,
        });
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(Outcome::NoMatch(names)),
    }
}

pub async fn apply(
    runtime: &RuntimeHandle,
    human: String,
    owner: String,
    changes: Changes,
) -> Result<()> {
    runtime
        .submit(move |services| async move {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let statement = |sql: String, params: Vec<Value>| anlg_db_execute::TransactionStatement {
                sql,
                params,
                expected_rows_affected: None,
            };
            let mut statements = Vec::new();
            let company = changes.company_name.clone().unwrap_or_default();
            if !company.is_empty() {
                statements.push(statement(
                    "INSERT INTO organizations (id, workspace_id, owner_user_id, name, memo, pinned, pin_order, metadata_json, created_at, updated_at, deleted_at) SELECT ?, NULLIF((SELECT json_extract(value_json, '$.workspace_id') FROM app_settings WHERE id = 'cloudsync_workspace_binding'), ''), COALESCE((SELECT library_workspace_id FROM local_library_connections WHERE active = 1), ?), ?, '', 0, NULL, '{}', ?, ?, NULL WHERE NOT EXISTS (SELECT 1 FROM organizations WHERE lower(name) = lower(?) AND deleted_at IS NULL)".into(),
                    vec![json!(uuid::Uuid::new_v4().to_string()), json!(owner), json!(company), json!(now), json!(now), json!(company)],
                ));
            }
            let mut assignments = Vec::new();
            let mut params = Vec::new();
            for (column, value) in [
                ("name", &changes.name),
                ("email", &changes.email),
                ("job_title", &changes.job_title),
                ("phone", &changes.phone),
                ("linkedin_username", &changes.linkedin_username),
            ] {
                if let Some(value) = value {
                    assignments.push(format!(
                        "{column} = CASE WHEN trim({column}) = '' THEN ? ELSE {column} END"
                    ));
                    params.push(json!(value));
                }
            }
            if !company.is_empty() {
                assignments.push("organization_id = CASE WHEN organization_id = '' THEN COALESCE((SELECT id FROM organizations WHERE lower(name) = lower(?) AND deleted_at IS NULL ORDER BY created_at, id LIMIT 1), organization_id) ELSE organization_id END".into());
                params.push(json!(company));
            }
            if !assignments.is_empty() {
                params.extend([json!(now), json!(human)]);
                statements.push(statement(
                    format!(
                        "UPDATE humans SET {}, updated_at = ? WHERE id = ? AND deleted_at IS NULL",
                        assignments.join(", ")
                    ),
                    params,
                ));
            }
            if statements.is_empty() {
                return Ok(());
            }
            services
                .executor
                .execute_transaction(statements)
                .await
                .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
            Ok(())
        })?
        .receive()
        .await
}

pub fn outcome_text(outcome: &Outcome) -> (String, Option<&'static str>) {
    let locale = crate::i18n::active_locale();
    match outcome {
        Outcome::NotConnected => (
            crate::i18n::t_static(locale, "No CRM connected.").into(),
            Some(crate::i18n::t_static(locale, "Connect one in Settings")),
        ),
        Outcome::NoMatch(providers) => (
            crate::i18n::tf_for(
                locale,
                "No matching contact found in {providers}.",
                &[("providers", &providers.join(", "))],
            ),
            None,
        ),
        Outcome::Matched {
            provider, changes, ..
        } => {
            let labels: Vec<&str> = changes
                .labels()
                .into_iter()
                .map(|label| crate::i18n::t_static(locale, label))
                .collect();
            if labels.is_empty() {
                (
                    crate::i18n::tf_for(
                        locale,
                        "Matched in {provider}; nothing new to add.",
                        &[("provider", provider)],
                    ),
                    None,
                )
            } else {
                (
                    crate::i18n::tf_for(
                        locale,
                        "Filled {filled} from {provider}.",
                        &[("filled", &labels.join(", ")), ("provider", provider)],
                    ),
                    None,
                )
            }
        }
    }
}

#[derive(Default)]
pub struct Enrichment {
    pub connected: Option<bool>,
    pub pending: Option<String>,
    pub result: Option<(String, std::result::Result<Outcome, String>)>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Check {
    #[default]
    Idle,
    Verifying,
    Verified,
    Disconnecting(bool),
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Verify,
    Disconnect,
    Finish(bool),
}

#[derive(Default)]
struct Row {
    connecting: Option<CancellationToken>,
    check: Check,
}

pub struct CrmView {
    signed_in: bool,
    connections: Option<std::result::Result<Vec<Connection>, String>>,
    loading: Option<Task<()>>,
    rows: HashMap<&'static str, Row>,
    menu: Option<&'static str>,
    _subscription: Subscription,
}

impl CrmView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            signed_in: account::current(cx).signed_in(),
            connections: None,
            loading: None,
            rows: HashMap::new(),
            menu: None,
            _subscription: cx.observe_global::<account::Account>(|this, cx| {
                let signed_in = account::current(cx).signed_in();
                if signed_in != this.signed_in {
                    this.signed_in = signed_in;
                    this.load(cx);
                }
            }),
        };
        this.load(cx);
        this
    }

    fn service(&self, cx: &App) -> Option<Arc<dyn Integrations>> {
        integrations::installed(cx).filter(|_| self.signed_in)
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.connections = None;
        self.loading = self.service(cx).map(|service| {
            let request = service.connections();
            cx.spawn(async move |this, cx| {
                let result = request.await;
                let _ = this.update(cx, |this, cx| {
                    this.connections = Some(result.map_err(|error| error.to_string()));
                    cx.notify();
                });
            })
        });
        cx.notify();
    }

    fn connection(&self, provider: &Provider) -> Option<Connection> {
        let connections = self.connections.as_ref()?.as_ref().ok()?;
        integrations::find(connections, provider.nango).cloned()
    }

    fn connect(&mut self, provider: &'static Provider, cx: &mut Context<Self>) {
        let row = self.rows.entry(provider.id).or_default();
        if let Some(cancel) = row.connecting.take() {
            cancel.cancel();
            cx.notify();
            return;
        }
        let Some(service) = self.service(cx) else {
            return;
        };
        let reconnect = self
            .connection(provider)
            .filter(|connection| !connection.ready())
            .map(|connection| connection.connection_id);
        let cancel = CancellationToken::new();
        let row = self.rows.entry(provider.id).or_default();
        row.connecting = Some(cancel.clone());
        cx.spawn(async move |this, cx| {
            let action = if reconnect.is_some() {
                "reconnect"
            } else {
                "connect"
            };
            let result = match service.open(provider.nango, action, reconnect, "crm").await {
                Ok(()) => {
                    integrations::wait_for_connection(
                        service.clone(),
                        provider.name,
                        provider.nango,
                        cancel.clone(),
                        cx,
                    )
                    .await
                }
                Err(ServiceError::Cancelled) => Err(ServiceError::Cancelled),
                Err(error) if integrations::is_pro_required(&error) => {
                    cx.update(account::notify_plan_required);
                    Err(ServiceError::Cancelled)
                }
                Err(error) => Err(integrations::failure(
                    cx.update(|cx| integrations::setup_error_message(&error, cx)),
                )),
            };
            if let Err(error) = &result
                && !matches!(error, ServiceError::Cancelled)
                && !cancel.is_cancelled()
            {
                cx.update(|cx| toasts::localized_error(crate::i18n::service_error(error, cx), cx));
            }
            let _ = this.update(cx, |this, cx| {
                let row = this.rows.entry(provider.id).or_default();
                row.connecting.take_if(|_| !cancel.is_cancelled());
                if result.is_ok() {
                    this.load(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn step(&mut self, id: &'static str, step: Step, cx: &mut Context<Self>) {
        let check = &mut self.rows.entry(id).or_default().check;
        *check = match (*check, step) {
            (_, Step::Verify) => Check::Verifying,
            (current, Step::Disconnect) => Check::Disconnecting(current == Check::Verified),
            (Check::Verifying, Step::Finish(true))
            | (Check::Disconnecting(true), Step::Finish(false)) => Check::Verified,
            (_, Step::Finish(_)) => Check::Idle,
        };
        cx.notify();
    }

    fn check(&mut self, provider: &'static Provider, step: Step, cx: &mut Context<Self>) {
        self.menu = None;
        let (Some(service), Some(connection)) = (self.service(cx), self.connection(provider))
        else {
            return;
        };
        self.step(provider.id, step, cx);
        let disconnect = step == Step::Disconnect;
        cx.spawn(async move |this, cx| {
            let id = connection.connection_id;
            let result = if disconnect {
                service
                    .open(provider.nango, "disconnect", Some(id), "crm")
                    .await
            } else {
                search(service.as_ref(), provider, id, None, Some("test".into()))
                    .await
                    .map(drop)
            };
            let _ = this.update(cx, |this, cx| {
                this.step(provider.id, Step::Finish(result.is_ok()), cx);
                match result {
                    Ok(()) if disconnect => this.load(cx),
                    Ok(()) | Err(ServiceError::Cancelled) => {}
                    Err(error) if disconnect => {
                        toasts::error(integrations::setup_error_message(&error, cx), cx);
                    }
                    Err(error) => {
                        toasts::localized_error(crate::i18n::service_error(&error, cx), cx)
                    }
                }
            });
        })
        .detach();
    }

    fn control(
        &self,
        provider: &'static Provider,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = provider.id;
        let row = self.rows.get(id);
        let connection = self.connection(provider);
        let connected = connection.as_ref().is_some_and(Connection::ready);
        let reconnect = connection.is_some() && !connected;
        let pending = self.connections.is_none();
        let fg = colors.primary_foreground;
        if connected {
            let verifying = row.is_some_and(|row| row.check == Check::Verifying);
            let enabled = row.is_none_or(|row| matches!(row.check, Check::Idle | Check::Verified));
            let group = SharedString::from(format!("crm-test-{id}"));
            let open = self.menu == Some(id);
            return div()
                .relative()
                .flex_none()
                .max_w_full()
                .child(
                    connect_group(format!("crm-{id}"), true, verifying, colors)
                        .child(
                            group_button(group.clone(), true, enabled, colors)
                                .group(group.clone())
                                .flex_1()
                                .min_w_0()
                                .when(enabled, |button| {
                                    button.on_click(cx.listener(
                                        move |this, _: &ClickEvent, _, cx| {
                                            this.check(provider, Step::Verify, cx)
                                        },
                                    ))
                                })
                                .child(if verifying {
                                    spinner(SharedString::from(format!("crm-spin-{id}")), 14., fg)
                                } else {
                                    icon("product/RefreshIcon.svg", 14., fg).into_any_element()
                                })
                                .child(hover_label(
                                    group,
                                    crate::i18n::t("Connected", cx),
                                    crate::i18n::t("Test", cx),
                                )),
                        )
                        .child(
                            group_caret(
                                SharedString::from(format!("crm-more-{id}")),
                                true,
                                enabled,
                                colors,
                            )
                            .when(enabled, |caret| {
                                caret.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.menu = (this.menu != Some(id)).then_some(id);
                                    cx.notify();
                                }))
                            }),
                        ),
                )
                .child(dropdown(
                    SharedString::from(format!("crm-menu-{id}")),
                    open.then(|| {
                        menu_panel(colors)
                            .min_w(px(160.))
                            .child(
                                menu_entry(
                                    SharedString::from(format!("crm-menu-test-{id}")),
                                    crate::i18n::t("Test", cx),
                                    Some("product/RefreshIcon.svg"),
                                    enabled,
                                    colors,
                                )
                                .on_click(cx.listener(
                                    move |this, _: &ClickEvent, _, cx| {
                                        this.check(provider, Step::Verify, cx)
                                    },
                                )),
                            )
                            .child(
                                menu_entry(
                                    SharedString::from(format!("crm-menu-disconnect-{id}")),
                                    crate::i18n::t("Disconnect", cx),
                                    None,
                                    enabled,
                                    colors,
                                )
                                .on_click(cx.listener(
                                    move |this, _: &ClickEvent, _, cx| {
                                        this.check(provider, Step::Disconnect, cx)
                                    },
                                )),
                            )
                    }),
                    true,
                    |this: &mut Self| this.menu = None,
                    window,
                    cx,
                ))
                .into_any_element();
        }
        let connecting = row.is_some_and(|row| row.connecting.is_some());
        let enabled = connecting || !pending;
        connect_group(format!("crm-{id}"), true, false, colors)
            .debug_selector(|| format!("crm-control-{id}"))
            .child(
                group_button(
                    SharedString::from(format!("crm-connect-{id}")),
                    true,
                    enabled,
                    colors,
                )
                .flex_1()
                .min_w_0()
                .rounded_r(radius::FULL)
                .when(enabled, |button| {
                    button.on_click(
                        cx.listener(move |this, _: &ClickEvent, _, cx| this.connect(provider, cx)),
                    )
                })
                .child(if connecting {
                    spinner(SharedString::from(format!("crm-spin-{id}")), 14., fg)
                } else {
                    icon("product/ElectricPlugsIcon.svg", 14., fg).into_any_element()
                })
                .child(div().min_w_0().truncate().child(crate::i18n::t(
                    if connecting {
                        "Cancel"
                    } else if reconnect {
                        "Reconnect"
                    } else {
                        "Connect"
                    },
                    cx,
                ))),
            )
            .into_any_element()
    }

    fn provider_row(
        &self,
        provider: &'static Provider,
        first: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let row = self.rows.get(provider.id);
        let connection = self.connection(provider);
        let status = crate::i18n::t(
            if self.connections.is_none() {
                "Checking connection…"
            } else if connection.as_ref().is_some_and(|c| !c.ready()) {
                "Reconnect required"
            } else if connection.is_some() {
                if row.is_some_and(|row| {
                    matches!(row.check, Check::Verified | Check::Disconnecting(true))
                }) {
                    "Connected and working"
                } else {
                    "Connected"
                }
            } else {
                "Not connected"
            },
            cx,
        );
        div()
            .when(!first, |view| view.border_t_1().border_color(colors.border))
            .child(
                div()
                    .min_h(px(64.))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .flex_1()
                            .flex_basis(px(160.))
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .size(px(32.))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(img(SharedString::from(provider.icon())).size(px(32.))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_sm()
                                            .line_height(px(20.))
                                            .font_weight(MEDIUM)
                                            .child(provider.name),
                                    )
                                    .child(
                                        div()
                                            .debug_selector(|| {
                                                format!("crm-status-{}", provider.id)
                                            })
                                            .text_xs()
                                            .line_height(px(16.))
                                            .text_color(colors.muted_foreground)
                                            .child(status),
                                    ),
                            ),
                    )
                    .child(self.control(provider, colors, window, cx)),
            )
    }
}

impl Render for CrmView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let muted = |text: &'static str| {
            div()
                .text_sm()
                .line_height(px(20.))
                .text_color(colors.muted_foreground)
                .child(text)
        };
        div()
            .flex()
            .flex_col()
            .gap_6()
            .child(muted(crate::i18n::t(
                "Connect a CRM to look up your contacts from Anarlog. Connections are managed through your Anarlog account.",
                cx,
            )))
            .map(|view| {
                if !self.signed_in {
                    return view.child(muted(crate::i18n::t("Sign in to connect a CRM.", cx)));
                }
                view.child(
                    div()
                        .rounded(radius::LG)
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.card)
                        .overflow_hidden()
                        .children(PROVIDERS.iter().enumerate().map(|(index, provider)| {
                            self.provider_row(provider, index == 0, &colors, window, cx)
                        })),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use desktop_runtime::Profile;

    use super::*;
    use crate::product::integrations::fake::FakeIntegrations;
    use crate::test_support::wait_until;

    #[test]
    fn best_crm_match_fills_only_empty_fields() {
        let person = Person {
            id: "h".into(),
            name: "Ada".into(),
            job_title: "CTO".into(),
            ..Default::default()
        };
        let sparse = Contact {
            email: Some("ada@acme.dev".into()),
            ..Default::default()
        };
        let rich = Contact {
            name: Some("Ada Lovelace".into()),
            job_title: Some("Engineer".into()),
            email: Some("ada@acme.dev".into()),
            company_name: Some("Acme".into()),
            linkedin_url: Some("https://www.linkedin.com/in/ada%2Dl/?trk=x".into()),
            ..Default::default()
        };
        let (contact, changes) = pick_best(&person, vec![sparse, rich.clone()]).unwrap();
        assert_eq!(
            linkedin_username(Some("https://İ.example/LinkedIn.com/in/é")),
            Some("é".into())
        );
        assert_eq!(contact, rich);
        assert_eq!(
            changes,
            Changes {
                email: Some("ada@acme.dev".into()),
                company_name: Some("Acme".into()),
                linkedin_username: Some("ada-l".into()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn enrichment_keeps_fields_edited_while_its_lookup_was_pending() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(async {
            ready.receive().await.unwrap();
            let sql = |sql: &'static str| {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(|e| ServiceError::Failed(e.to_string().into()))
                    })
                    .unwrap()
                    .receive()
            };
            sql("INSERT INTO humans (id, name, job_title) VALUES ('h', 'Ada', 'Founder')")
                .await
                .unwrap();
            let changes = Changes {
                job_title: Some("CTO".into()),
                phone: Some("+1 555".into()),
                ..Default::default()
            };
            apply(&runtime, "h".into(), "owner".into(), changes)
                .await
                .unwrap();
            let row = sql("SELECT job_title, phone FROM humans WHERE id = 'h'")
                .await
                .unwrap();
            assert_eq!(
                (&row[0]["job_title"], &row[0]["phone"]),
                (&json!("Founder"), &json!("+1 555"))
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn enrich_writes_the_planned_fields_and_links_the_company() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(async {
            ready.receive().await.unwrap();
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO humans (id, name, email) VALUES ('h', 'Ada', 'ada@acme.dev')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|e| ServiceError::Failed(e.to_string().into()))
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            let fake = FakeIntegrations::default();
            *fake.connections.lock().unwrap() =
                vec![FakeIntegrations::connection("attio", "a1", None)];
            fake.responses.lock().unwrap().push((
                "/crm/search-contacts".into(),
                Ok(json!({"contacts": [{"name": "Ada", "companyName": "Acme", "jobTitle": "CTO"}]})),
            ));
            let person = Person {
                id: "h".into(),
                name: "Ada".into(),
                email: "ada@acme.dev".into(),
                ..Default::default()
            };
            let outcome = enrich(&fake, &runtime, person, "owner".into())
                .await
                .unwrap();
            assert!(matches!(
                outcome,
                Outcome::Matched {
                    provider: "Attio",
                    ..
                }
            ));
            assert_eq!(
                fake.posts.lock().unwrap()[0].1,
                json!({"provider": "attio", "connection_id": "a1", "email": "ada@acme.dev", "name": "Ada"})
            );
            let row = runtime
                .read(CancellationToken::new(), |services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT h.job_title, o.name AS company FROM humans h JOIN organizations o ON o.id = h.organization_id WHERE h.id = 'h'".into(),
                            vec![],
                        )
                        .await
                        .map_err(|e| ServiceError::Failed(e.to_string().into()))
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert_eq!(row[0]["job_title"], "CTO");
            assert_eq!(row[0]["company"], "Acme");
            runtime.shutdown().await.unwrap();
        });
    }

    #[gpui::test]
    fn crm_connect_preserves_actionable_setup_errors_and_falls_back_on_opaque_ones(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::AppContext;

        let fake = Arc::new(FakeIntegrations::default());
        cx.update(|cx| {
            toasts::install(cx);
            cx.set_global(integrations::Installed(fake.clone()));
            account::set(
                account::Account {
                    user: Some(account::User {
                        id: "user".into(),
                        email: None,
                        created_at: None,
                    }),
                    ..Default::default()
                },
                cx,
            );
        });
        let view = cx.new(CrmView::new);
        wait_until(cx.executor(), "CRM connections load", || {
            view.read_with(cx, |view, _| view.connections.is_some())
        });

        let hubspot = &PROVIDERS[0];
        *fake.open_error.lock().unwrap() = Some(integrations::failure(
            "Your session has expired. Sign in again",
        ));
        view.update(cx, |view, cx| view.connect(hubspot, cx));
        wait_until(cx.executor(), "the expired-session HubSpot error", || {
            cx.read(|cx| toasts::is_showing("Your session has expired. Sign in again", cx))
        });
        view.read_with(cx, |view, _| {
            assert!(view.rows["hubspot"].connecting.is_none());
        });

        *fake.open_error.lock().unwrap() = Some(ServiceError::Closed);
        view.update(cx, |view, cx| view.connect(hubspot, cx));
        wait_until(cx.executor(), "the HubSpot setup error", || {
            cx.read(|cx| toasts::is_showing(integrations::SETUP_ERROR, cx))
        });
        view.read_with(cx, |view, _| {
            assert!(view.rows["hubspot"].connecting.is_none());
        });
    }

    #[derive(Default)]
    struct GatedIntegrations {
        loads: std::sync::Mutex<Vec<futures::channel::oneshot::Sender<Result<Vec<Connection>>>>>,
        opens: std::sync::Mutex<Vec<futures::channel::oneshot::Sender<Result<()>>>>,
    }

    impl Integrations for GatedIntegrations {
        fn connections(&self) -> futures::future::BoxFuture<'static, Result<Vec<Connection>>> {
            let (sender, receiver) = futures::channel::oneshot::channel();
            self.loads.lock().unwrap().push(sender);
            Box::pin(async move { receiver.await.unwrap_or(Err(ServiceError::Cancelled)) })
        }

        fn open(
            &self,
            _: &'static str,
            _: &'static str,
            _: Option<String>,
            _: &'static str,
        ) -> futures::future::BoxFuture<'static, Result<()>> {
            let (sender, receiver) = futures::channel::oneshot::channel();
            self.opens.lock().unwrap().push(sender);
            Box::pin(async move { receiver.await.unwrap_or(Err(ServiceError::Cancelled)) })
        }

        fn post(&self, _: String, _: Value) -> futures::future::BoxFuture<'static, Result<Value>> {
            Box::pin(async { Err(ServiceError::Closed) })
        }

        fn signed_in(&self) -> crate::product::integrations::SignedIn {
            Default::default()
        }

        fn contacts_request(
            &self,
            _: crate::product::integrations::SignedIn,
            _: reqwest::Method,
            _: &'static str,
            _: Option<Value>,
        ) -> futures::future::BoxFuture<'static, Result<Value>> {
            Box::pin(async { Err(ServiceError::Closed) })
        }

        fn open_contacts(
            &self,
            _: crate::product::integrations::SignedIn,
            _: &'static str,
            _: Option<String>,
        ) -> futures::future::BoxFuture<'static, Result<()>> {
            Box::pin(async { Err(ServiceError::Closed) })
        }

        fn photo(&self, _: String) -> futures::future::BoxFuture<'static, Result<Vec<u8>>> {
            Box::pin(async { Err(ServiceError::Closed) })
        }
    }

    fn signed_in_view(
        service: Arc<dyn Integrations>,
        cx: &mut gpui::TestAppContext,
    ) -> gpui::Entity<CrmView> {
        use gpui::AppContext;

        cx.update(|cx| {
            toasts::install(cx);
            cx.set_global(integrations::Installed(service));
        });
        sign_in(true, cx);
        cx.new(CrmView::new)
    }

    fn sign_in(signed_in: bool, cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            account::set(
                account::Account {
                    user: signed_in.then(|| account::User {
                        id: "user".into(),
                        email: None,
                        created_at: None,
                    }),
                    ..Default::default()
                },
                cx,
            )
        });
    }

    #[gpui::test]
    fn crm_settings_ignore_a_connection_list_loaded_for_an_earlier_sign_in(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Arc::new(GatedIntegrations::default());
        let view = signed_in_view(fake.clone(), cx);
        sign_in(false, cx);
        sign_in(true, cx);
        cx.run_until_parked();
        let (earlier, current) = {
            let mut loads = fake.loads.lock().unwrap();
            assert_eq!(loads.len(), 2);
            let current = loads.pop().unwrap();
            (loads.pop().unwrap(), current)
        };

        let hubspot = FakeIntegrations::connection("hubspot", "h1", None);
        let _ = current.send(Ok(vec![hubspot.clone()]));
        cx.run_until_parked();
        let _ = earlier.send(Ok(vec![]));
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert_eq!(view.connection(&PROVIDERS[0]), Some(hubspot));
        });
    }

    #[gpui::test]
    fn crm_connect_retried_after_cancel_stays_cancellable(cx: &mut gpui::TestAppContext) {
        let fake = Arc::new(FakeIntegrations::default());
        let view = signed_in_view(fake.clone(), cx);
        cx.run_until_parked();

        let hubspot = &PROVIDERS[0];
        view.update(cx, |view, cx| view.connect(hubspot, cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.connect(hubspot, cx));
        view.update(cx, |view, cx| view.connect(hubspot, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(integrations::POLL);
        cx.run_until_parked();
        view.update(cx, |view, cx| view.connect(hubspot, cx));
        cx.run_until_parked();

        assert_eq!(fake.opened.lock().unwrap().len(), 2);
    }

    #[gpui::test]
    fn crm_connect_cancelled_while_opening_shows_no_setup_error(cx: &mut gpui::TestAppContext) {
        let fake = Arc::new(GatedIntegrations::default());
        let view = signed_in_view(fake.clone(), cx);
        let expired = "Your session has expired. Sign in again";

        let hubspot = &PROVIDERS[0];
        view.update(cx, |view, cx| view.connect(hubspot, cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.connect(hubspot, cx));
        let opening = fake.opens.lock().unwrap().pop().unwrap();
        let _ = opening.send(Err(integrations::failure(expired)));
        cx.run_until_parked();

        assert!(!cx.read(|cx| toasts::is_showing(expired, cx)));
    }

    #[gpui::test]
    fn narrow_crm_settings_keep_the_checking_status_readable(cx: &mut gpui::TestAppContext) {
        struct Page(gpui::Entity<CrmView>);
        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .pl(crate::product::navigation_width() + px(20.))
                    .pr(px(20.))
                    .child(self.0.clone())
            }
        }

        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.set_global(crate::i18n::LocaleState::new("de"));
        });
        let view = signed_in_view(Arc::new(GatedIntegrations::default()), cx);
        let (_, cx) = cx.add_window_view(|_, _| Page(view));
        for width in [427., 500., 725., 910.] {
            cx.simulate_resize(gpui::size(px(width), px(900.)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let status = cx.debug_bounds("crm-status-hubspot").unwrap();
            let control = cx.debug_bounds("crm-control-hubspot").unwrap();
            assert!(status.size.width >= px(80.), "{width}: {status:?}");
            assert!(control.right() <= px(width - 36.), "{width}: {control:?}");
        }
    }
}

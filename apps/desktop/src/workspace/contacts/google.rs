use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
    ops::Range,
    sync::Arc,
    time::Duration,
};

use desktop_runtime::{CancellationToken, Reply, Result, RuntimeHandle, ServiceError};
use gpui::{
    AnyElement, App, AsyncApp, Bounds, Context, Pixels, RenderImage, ScrollHandle, SharedString,
    Task, WeakEntity, div, prelude::*, px, svg,
};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Contacts, ContactsEvent, avatar,
    data::{Human, Selection, SortOption, email_key},
    person::{FIELD_MIN_WIDTH, field_row},
    text_sm, text_xs,
};
use crate::{
    application::toasts,
    product::{
        account,
        integrations::{self, Connection, Integrations, SignedIn},
        local::imports_view::spinner,
    },
    ui::{
        a11y::Accessible,
        components::{Button, ButtonVariant},
        theme::{MEDIUM, Theme, radius},
    },
    workspace::resource_list as list,
};

const INTEGRATION: &str = "google-contacts";
const NAME: &str = "Google Contacts";
const LABEL_HEIGHT: f32 = 24.;
const ROW_HEIGHT: f32 = 44.;
const ROW_GAP: f32 = 2.;
const OVERDRAW: usize = 8;
const PHOTO_SIDE: u32 = 128;
const MAX_PHOTO_SIDE: u32 = 2048;
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);

const CHANGES_SQL: &str = "SELECT EXISTS(SELECT 1 FROM local_google_contacts) AS contacts,
    EXISTS(SELECT 1 FROM local_google_contact_sources) AS sources";

const CONTACTS_SQL: &str = "SELECT 'source' AS kind, '' AS id, '' AS name, '' AS emails_json,
    '' AS organization, '' AS job_title, '' AS photo_url, COALESCE(synced_at, '') AS synced_at
  FROM local_google_contact_sources WHERE account_id = ?1
  UNION ALL
  SELECT 'contact', id, name, emails_json, organization, job_title, photo_url, ''
  FROM local_google_contacts WHERE account_id = ?1";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GoogleContact {
    pub id: SharedString,
    pub name: SharedString,
    pub emails: Vec<SharedString>,
    pub organization: SharedString,
    pub job_title: SharedString,
    pub photo_url: SharedString,
}

impl GoogleContact {
    fn display_name(&self) -> SharedString {
        std::iter::once(&self.name)
            .chain(&self.emails)
            .chain([&self.organization])
            .find(|value| !value.is_empty())
            .cloned()
            .unwrap_or_default()
    }

    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || [&self.name, &self.organization]
                .into_iter()
                .chain(&self.emails)
                .any(|value| value.to_lowercase().contains(query))
    }
}

#[derive(Debug, Default, PartialEq)]
struct Links {
    by_human: HashMap<SharedString, Vec<usize>>,
    unmatched: Vec<usize>,
}

fn link(humans: &[Human], contacts: &[GoogleContact]) -> Links {
    let mut owners: HashMap<String, Vec<&SharedString>> = HashMap::new();
    for human in humans {
        for email in human.emails() {
            owners.entry(email).or_default().push(&human.id);
        }
    }
    let mut links = Links::default();
    for (index, contact) in contacts.iter().enumerate() {
        let matched: HashSet<_> = contact
            .emails
            .iter()
            .filter_map(|email| owners.get(&email_key(email)))
            .flatten()
            .collect();
        if matched.is_empty() {
            links.unmatched.push(index);
        }
        for human in matched {
            links
                .by_human
                .entry((*human).clone())
                .or_default()
                .push(index);
        }
    }
    links.unmatched.sort_by_cached_key(|index| {
        let contact = &contacts[*index];
        (
            contact.display_name().to_lowercase(),
            contact.id.to_string(),
        )
    });
    links
}

#[derive(Deserialize)]
struct Page {
    contacts: Vec<Imported>,
    next_page_token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Imported {
    resource_name: String,
    name: Option<String>,
    emails: Vec<String>,
    organization: Option<String>,
    job_title: Option<String>,
    photo_url: Option<String>,
}

impl Imported {
    fn absorb(mut self, other: Self) -> Self {
        self.name = self.name.or(other.name);
        self.emails.extend(other.emails);
        if self.organization.is_none() && self.job_title.is_none() {
            self.organization = other.organization;
            self.job_title = other.job_title;
        }
        self.photo_url = self.photo_url.or(other.photo_url);
        self
    }
}

fn merge(contacts: Vec<Imported>) -> Vec<anlg_db_app::GoogleContactRow> {
    let mut merged: Vec<Option<Imported>> = Vec::new();
    let mut owners: HashMap<String, usize> = HashMap::new();
    for contact in contacts {
        let mut shared: Vec<usize> = contact
            .emails
            .iter()
            .filter_map(|email| owners.get(&email_key(email)).copied())
            .collect();
        shared.sort_unstable();
        shared.dedup();
        let parts: Vec<_> = shared
            .iter()
            .filter_map(|index| merged[*index].take())
            .collect();
        let mut whole = parts
            .into_iter()
            .chain([contact])
            .reduce(Imported::absorb)
            .unwrap_or_default();
        let mut seen = HashSet::new();
        whole
            .emails
            .retain(|email| !email.trim().is_empty() && seen.insert(email_key(email)));
        let slot = shared.first().copied().unwrap_or(merged.len());
        for email in seen {
            owners.insert(email, slot);
        }
        if slot == merged.len() {
            merged.push(Some(whole));
        } else {
            merged[slot] = Some(whole);
        }
    }
    merged
        .into_iter()
        .flatten()
        .filter(|contact| {
            contact.name.is_some() || !contact.emails.is_empty() || contact.organization.is_some()
        })
        .map(|contact| anlg_db_app::GoogleContactRow {
            resource_name: contact.resource_name,
            name: contact.name.unwrap_or_default(),
            emails_json: Value::from(contact.emails).to_string(),
            organization: contact.organization.unwrap_or_default(),
            job_title: contact.job_title.unwrap_or_default(),
            photo_url: contact.photo_url.unwrap_or_default(),
        })
        .collect()
}

fn database_error(error: sqlx::Error) -> ServiceError {
    integrations::failure(error.to_string())
}

#[derive(Clone)]
struct Session {
    service: Arc<dyn Integrations>,
    signed_in: SignedIn,
}

impl Session {
    fn new(service: Arc<dyn Integrations>, account: &Arc<str>) -> Result<Self> {
        let signed_in = service.signed_in();
        if signed_in.1.as_ref() == Some(account) {
            Ok(Self { service, signed_in })
        } else {
            Err(ServiceError::Cancelled)
        }
    }

    fn check(&self) -> Result<()> {
        let now = self.service.signed_in();
        if now == self.signed_in {
            Ok(())
        } else if now.1 == self.signed_in.1 {
            Err(ServiceError::Conflict)
        } else {
            Err(ServiceError::Cancelled)
        }
    }

    fn is_current(&self) -> impl Fn() -> bool + Send + 'static {
        let session = self.clone();
        move || session.check().is_ok()
    }

    async fn request(
        &self,
        method: Method,
        path: &'static str,
        body: Option<Value>,
    ) -> Result<Value> {
        self.check()?;
        let result = self
            .service
            .contacts_request(self.signed_in.clone(), method, path, body)
            .await;
        self.check()?;
        result
    }

    async fn connections(&self) -> Result<Value> {
        self.request(Method::GET, "/nango/connections", None).await
    }

    async fn open(&self, action: &'static str, connection: Option<String>) -> Result<()> {
        self.check()?;
        let result = self
            .service
            .open_contacts(self.signed_in.clone(), action, connection)
            .await;
        self.check()?;
        result
    }
}

async fn retain(
    session: &Session,
    runtime: &RuntimeHandle,
    account: &Arc<str>,
) -> Result<Option<(String, String)>> {
    let (account, is_current) = (account.clone(), session.is_current());
    runtime
        .submit(move |services| async move {
            anlg_db_app::retain_google_contacts(services.db.pool(), &account, is_current)
                .await
                .map_err(database_error)
        })?
        .receive()
        .await
}

fn delete(
    runtime: &RuntimeHandle,
    account: Arc<str>,
    import: Option<String>,
    still_applies: impl Fn() -> bool + Send + 'static,
) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        anlg_db_app::delete_google_contacts(
            services.db.pool(),
            &account,
            import.as_deref(),
            still_applies,
        )
        .await
        .map_err(database_error)
    })
}

async fn reconcile(
    session: &Session,
    runtime: &RuntimeHandle,
    account: &Arc<str>,
    stored: Option<(String, String)>,
) -> Result<Option<Connection>> {
    let connections = Connection::complete_list(&session.connections().await?)?;
    if let Some((stored, import)) = stored
        && !connections.iter().any(|connection| {
            connection.integration_id == INTEGRATION && connection.connection_id == stored
        })
    {
        delete(runtime, account.clone(), Some(import), session.is_current())?
            .receive()
            .await?;
    }
    Ok(integrations::find(&connections, INTEGRATION).cloned())
}

pub(crate) fn clean_up(
    runtime: &RuntimeHandle,
    account: Option<Arc<str>>,
    cx: &mut App,
) -> Option<Task<()>> {
    let (account, service) = (account?, integrations::installed(cx)?);
    let runtime = runtime.clone();
    Some(cx.spawn(async move |cx| {
        loop {
            let result = async {
                let session = Session::new(service.clone(), &account)?;
                let stored = retain(&session, &runtime, &account).await?;
                if stored.is_none() {
                    return Ok(false);
                }
                reconcile(&session, &runtime, &account, stored).await?;
                Ok::<_, ServiceError>(true)
            }
            .await;
            match result {
                Ok(false) => return,
                Ok(true) => {}
                Err(error) => {
                    tracing::warn!(%error, "could not check imported Google contacts")
                }
            }
            cx.background_executor().timer(CHECK_EVERY).await;
        }
    }))
}

pub(crate) fn forget(runtime: &RuntimeHandle, account: Arc<str>, cx: &mut App) {
    let deleted = delete(runtime, account, None, || true);
    cx.spawn(async move |_| {
        if let Err(error) = async { deleted?.receive().await }.await {
            tracing::warn!(%error, "could not delete imported Google contacts after sign-out");
        }
    })
    .detach();
}

async fn known_connection(session: &Session) -> Result<Option<Connection>> {
    let response = session.connections().await?;
    let connections: Vec<_> = response["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Connection::from_value)
        .collect();
    Ok(integrations::find(&connections, INTEGRATION).cloned())
}

async fn authorize(session: &Session, cx: &mut AsyncApp) -> Result<Connection> {
    let known = known_connection(session).await?;
    if let Some(connection) = known.clone().filter(Connection::ready) {
        return Ok(connection);
    }
    let stale = known.map(|connection| connection.connection_id);
    let action = if stale.is_some() {
        "reconnect"
    } else {
        "connect"
    };
    session.open(action, stale).await.map_err(|error| {
        if matches!(error, ServiceError::Cancelled | ServiceError::Conflict)
            || integrations::is_pro_required(&error)
        {
            error
        } else {
            integrations::failure(cx.update(|cx| integrations::setup_error_message(&error, cx)))
        }
    })?;
    let deadline = std::time::Instant::now() + integrations::TIMEOUT;
    loop {
        let known = known_connection(session).await.map_err(|error| {
            if matches!(error, ServiceError::Failed(_)) {
                integrations::failure("Failed to load integrations")
            } else {
                error
            }
        })?;
        if let Some(connection) = known.filter(Connection::ready) {
            return Ok(connection);
        }
        if std::time::Instant::now() >= deadline {
            return Err(integrations::failure(crate::i18n::source_message(
                crate::i18n::INTEGRATION_SIGN_IN_TIMED_OUT,
                &[("name", NAME)],
            )));
        }
        cx.background_executor().timer(integrations::POLL).await;
    }
}

async fn sync(
    session: &Session,
    runtime: &RuntimeHandle,
    account: Arc<str>,
    connection: String,
) -> Result<()> {
    let import = uuid::Uuid::new_v4().to_string();
    {
        let (account, connection, import) = (account.clone(), connection.clone(), import.clone());
        let session = session.clone();
        runtime
            .submit(move |services| async move {
                session.check()?;
                let mut database = services.db.pool().acquire().await.map_err(database_error)?;
                anlg_db_app::begin_google_contacts_import(
                    &mut database,
                    &account,
                    &connection,
                    &import,
                )
                .await
                .map_err(database_error)
            })?
            .receive()
            .await?;
    }
    let mut contacts = Vec::new();
    let mut token: Option<String> = None;
    let mut seen = HashSet::new();
    loop {
        let body = json!({"connection_id": connection, "page_token": token});
        let response = session
            .request(Method::POST, "/nango/google-contacts/list", Some(body))
            .await?;
        let page: Page = serde_json::from_value(response)
            .map_err(|_| integrations::failure("Malformed cloud response"))?;
        contacts.extend(page.contacts);
        token = page.next_page_token;
        match &token {
            None => break,
            Some(next) if seen.insert(next.clone()) => {}
            Some(_) => return Err(integrations::failure("Malformed cloud response")),
        }
    }
    let is_current = session.is_current();
    let finished = runtime
        .submit(move |services| async move {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            anlg_db_app::finish_google_contacts_import(
                services.db.pool(),
                &account,
                &import,
                &merge(contacts),
                &now,
                is_current,
            )
            .await
            .map_err(database_error)
        })?
        .receive()
        .await?;
    session.check()?;
    if finished {
        Ok(())
    } else {
        Err(ServiceError::Conflict)
    }
}

fn report(error: &ServiceError, cx: &mut App) {
    match error {
        ServiceError::Cancelled => {}
        error if integrations::is_pro_required(error) => account::notify_plan_required(cx),
        error => toasts::localized_error(crate::i18n::service_error(error, cx), cx),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Activity {
    #[default]
    Idle,
    Authorizing,
    Syncing,
    Disconnecting,
}

enum Photo {
    Loading(#[allow(dead_code)] Task<()>),
    Ready(Arc<RenderImage>),
    Failed,
}

#[derive(Default)]
pub(super) struct Google {
    contacts: Vec<GoogleContact>,
    synced_at: Option<SharedString>,
    links: Links,
    connection: Option<Connection>,
    activity: Activity,
    task: Option<Task<()>>,
    status: Option<Task<()>>,
    photos: HashMap<SharedString, Photo>,
    watch_cancel: CancellationToken,
    pub failed: bool,
}

impl Google {
    pub fn suspend(&self) {
        self.watch_cancel.cancel();
    }

    pub fn contact(&self, id: &str) -> Option<&GoogleContact> {
        self.contacts.iter().find(|contact| contact.id == id)
    }

    fn connected(&self) -> bool {
        self.connection.is_some() || self.synced_at.is_some()
    }
}

fn decode(rows: &[Value]) -> (Vec<GoogleContact>, Option<SharedString>) {
    let text = |row: &Value, key: &str| -> SharedString {
        row[key].as_str().unwrap_or_default().to_owned().into()
    };
    let mut contacts = Vec::new();
    let mut synced_at = None;
    for row in rows {
        if row["kind"] == "source" {
            synced_at = Some(text(row, "synced_at"));
            continue;
        }
        let emails: Vec<String> = row["emails_json"]
            .as_str()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        contacts.push(GoogleContact {
            id: text(row, "id"),
            name: text(row, "name"),
            emails: emails.into_iter().map(Into::into).collect(),
            organization: text(row, "organization"),
            job_title: text(row, "job_title"),
            photo_url: text(row, "photo_url"),
        });
    }
    (contacts, synced_at)
}

fn decode_photo(bytes: &[u8]) -> Option<RenderImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PHOTO_SIDE);
    limits.max_image_height = Some(MAX_PHOTO_SIDE);
    reader.limits(limits);
    let mut pixels = reader
        .decode()
        .ok()?
        .resize_to_fill(
            PHOTO_SIDE,
            PHOTO_SIDE,
            image::imageops::FilterType::Triangle,
        )
        .to_rgba8();
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(RenderImage::new(vec![image::Frame::new(pixels)]))
}

impl Contacts {
    fn google_changed(&mut self, cx: &mut Context<Self>) {
        App::notify(cx, self.list.entity_id());
        cx.notify();
    }

    pub(super) fn relink_google(&mut self) {
        self.google.links = link(&self.data.humans, &self.google.contacts);
    }

    pub(super) fn reset_google(&mut self, cx: &mut Context<Self>) {
        self.google.suspend();
        for photo in std::mem::take(&mut self.google).photos.into_values() {
            if let Photo::Ready(image) = photo {
                cx.drop_image(image, None);
            }
        }
        if matches!(self.selected, Some(Selection::Google(_))) {
            self.selected = None;
        }
    }

    pub(super) fn watch_google(&mut self, cx: &mut Context<Self>) {
        self.google.suspend();
        let Some(account) = self.viewer.clone() else {
            return;
        };
        self.google.watch_cancel = CancellationToken::new();
        let cancel = self.google.watch_cancel.clone();
        self.watch(
            CHANGES_SQL,
            CONTACTS_SQL,
            vec![Value::from(account.as_ref())],
            cancel,
            cx,
            |this| &mut this.google.failed,
            |this, rows, cx| {
                let (contacts, synced_at) = decode(&rows);
                if this.google.contacts != contacts {
                    let kept: HashSet<_> =
                        contacts.iter().map(|contact| &contact.photo_url).collect();
                    this.google.photos.retain(|url, photo| {
                        let keep = kept.contains(url);
                        if !keep && let Photo::Ready(image) = photo {
                            cx.drop_image(image.clone(), None);
                        }
                        keep
                    });
                    this.google.contacts = contacts;
                    this.relink_google();
                    if let Some(Selection::Google(id)) = &this.selected
                        && this.google.contact(id).is_none()
                    {
                        this.selected = None;
                    }
                }
                this.google.synced_at = synced_at;
                this.google_changed(cx);
            },
        );
        self.load_google(cx);
    }

    fn load_google(&mut self, cx: &mut Context<Self>) {
        let (Some(account), Some(service)) = (self.viewer.clone(), integrations::installed(cx))
        else {
            return;
        };
        if self.google.activity != Activity::Idle {
            return;
        }
        let runtime = self.runtime.clone();
        self.google.status = Some(cx.spawn(async move |this, cx| {
            let connection = async {
                let session = Session::new(service, &account)?;
                let stored = retain(&session, &runtime, &account).await?;
                reconcile(&session, &runtime, &account, stored).await
            }
            .await;
            match connection {
                Ok(connection) => {
                    let _ = this.update(cx, |this, cx| {
                        this.google.connection = connection;
                        this.google_changed(cx);
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "could not check the Google Contacts connection")
                }
            }
        }));
    }

    pub(super) fn import_google(&mut self, cx: &mut Context<Self>) {
        let (Some(account), Some(service)) = (self.viewer.clone(), integrations::installed(cx))
        else {
            cx.emit(ContactsEvent::OpenSettings("account"));
            return;
        };
        let ready = self
            .google
            .connection
            .as_ref()
            .is_some_and(Connection::ready);
        let runtime = self.runtime.clone();
        self.google.status = None;
        self.google.activity = if ready {
            Activity::Syncing
        } else {
            Activity::Authorizing
        };
        let session = Session::new(service, &account);
        self.google.task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let session = session?;
                let connection = authorize(&session, cx).await?;
                let id = connection.connection_id.clone();
                this.update(cx, |this, cx| {
                    this.google.connection = Some(connection);
                    this.google.activity = Activity::Syncing;
                    this.google_changed(cx);
                })
                .map_err(|_| ServiceError::Cancelled)?;
                sync(&session, &runtime, account, id).await
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.google.activity = Activity::Idle;
                match &result {
                    Ok(()) => cx.emit(ContactsEvent::GoogleImported),
                    Err(error) => {
                        report(error, cx);
                        this.load_google(cx);
                    }
                }
                this.google_changed(cx);
            });
        }));
        self.google_changed(cx);
    }

    fn cancel_google(&mut self, cx: &mut Context<Self>) {
        self.google.task = None;
        self.google.activity = Activity::Idle;
        self.load_google(cx);
        self.google_changed(cx);
    }

    pub(super) fn disconnect_google(&mut self, cx: &mut Context<Self>) {
        let (Some(account), Some(service)) = (self.viewer.clone(), integrations::installed(cx))
        else {
            return;
        };
        let runtime = self.runtime.clone();
        self.google.status = None;
        self.google.activity = Activity::Disconnecting;
        let session = Session::new(service, &account);
        self.google.task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let session = session?;
                delete(&runtime, account, None, session.is_current())?
                    .receive()
                    .await?;
                for connection in Connection::complete_list(&session.connections().await?)? {
                    if connection.integration_id == INTEGRATION {
                        let body = json!({"integration_id": INTEGRATION,
                            "connection_id": connection.connection_id});
                        let response = session
                            .request(Method::DELETE, "/nango/connections", Some(body))
                            .await?;
                        if response["status"] != "ok" {
                            return Err(integrations::failure("Malformed cloud response"));
                        }
                    }
                }
                Ok::<_, ServiceError>(())
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.google.activity = Activity::Idle;
                match &result {
                    Ok(()) => this.google.connection = None,
                    Err(error) => {
                        report(error, cx);
                        this.load_google(cx);
                    }
                }
                this.google_changed(cx);
            });
        }));
        self.google_changed(cx);
    }

    fn google_photo(
        &mut self,
        url: &SharedString,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        if url.is_empty() {
            return None;
        }
        match self.google.photos.get(url) {
            Some(Photo::Ready(image)) => return Some(image.clone()),
            Some(_) => return None,
            None => {}
        }
        let request = integrations::installed(cx)?.photo(url.to_string());
        let key = url.clone();
        let task = cx.spawn(async move |this, cx| {
            let image = match request.await {
                Ok(bytes) => {
                    cx.background_spawn(async move { decode_photo(&bytes) })
                        .await
                }
                Err(_) => None,
            };
            let _ = this.update(cx, |this, cx| {
                let photo = image.map_or(Photo::Failed, |image| Photo::Ready(Arc::new(image)));
                this.google.photos.insert(key, photo);
                this.google_changed(cx);
            });
        });
        self.google.photos.insert(url.clone(), Photo::Loading(task));
        None
    }

    fn google_avatar(
        &mut self,
        contact: &GoogleContact,
        size: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        match self.google_photo(&contact.photo_url, cx) {
            Some(image) => avatar::picture(image, size),
            None => avatar::facehash(&contact.display_name(), size),
        }
    }

    pub(super) fn matched_photo(
        &mut self,
        human: &Human,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        let url = self
            .google
            .links
            .by_human
            .get(&human.id)?
            .iter()
            .map(|index| &self.google.contacts[*index].photo_url)
            .find(|url| !url.is_empty())?
            .clone();
        self.google_photo(&url, cx)
    }

    pub(super) fn google_page(
        &mut self,
        id: &str,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(contact) = self.google.contact(id).cloned() else {
            return div().into_any_element();
        };
        let compact = self.google_avatar(&contact, 24., cx);
        let large = self.google_avatar(&contact, 64., cx);
        let header = self.header(
            contact.display_name(),
            None,
            compact,
            true,
            false,
            false,
            None,
            colors,
            cx,
        );
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("google-contact-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                    .child(
                        div()
                            .py_6()
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_b_1()
                            .border_color(colors.border)
                            .child(large),
                    )
                    .children(fields(&contact, None, colors, cx))
                    .child(note(colors, cx)),
            )
            .into_any_element()
    }

    pub(super) fn google_details(
        &self,
        human: &Human,
        colors: Theme,
        cx: &App,
    ) -> Option<AnyElement> {
        let organization = self
            .data
            .organization(&human.organization_id)
            .map(|organization| organization.name.clone())
            .unwrap_or_default();
        let rows: Vec<_> = self
            .google
            .links
            .by_human
            .get(&human.id)?
            .iter()
            .flat_map(|index| {
                fields(
                    &self.google.contacts[*index],
                    Some((human, &organization)),
                    colors,
                    cx,
                )
            })
            .collect();
        (!rows.is_empty()).then(|| {
            div()
                .debug_selector(|| "google-contact-details".into())
                .child(
                    text_sm(div())
                        .px_4()
                        .pt_4()
                        .pb_1()
                        .font(crate::ui::theme::heading_font())
                        .text_color(colors.muted_foreground)
                        .child(NAME),
                )
                .children(rows)
                .child(note(colors, cx))
                .into_any_element()
        })
    }
}

fn fields(
    contact: &GoogleContact,
    known: Option<(&Human, &SharedString)>,
    colors: Theme,
    cx: &App,
) -> Vec<AnyElement> {
    let same = |a: &str, b: &str| a.trim().to_lowercase() == b.trim().to_lowercase();
    let known_emails = known.map(|(human, _)| human.emails()).unwrap_or_default();
    let single = [
        ("Name", &contact.name, known.map(|(human, _)| &human.name)),
        (
            "Job Title",
            &contact.job_title,
            known.map(|(human, _)| &human.job_title),
        ),
        (
            "Company",
            &contact.organization,
            known.map(|(_, organization)| organization),
        ),
    ];
    let emails = contact
        .emails
        .iter()
        .filter(|email| !known_emails.contains(&email_key(email)))
        .map(|email| ("Email", email));
    single
        .into_iter()
        .filter(|(_, value, known)| {
            !value.is_empty() && !known.is_some_and(|known| same(known, value))
        })
        .map(|(label, value, _)| (label, value))
        .chain(emails)
        .map(|(label, value)| {
            let label = crate::i18n::t(label, cx);
            field_row(Some(label), colors)
                .id(SharedString::from(format!(
                    "{}-{label}-{value}",
                    contact.id
                )))
                .a11y_text(format!("{label}: {value}"))
                .child(
                    text_sm(div())
                        .flex_1()
                        .min_w(FIELD_MIN_WIDTH)
                        .child(value.clone()),
                )
                .into_any_element()
        })
        .collect()
}

fn note(colors: Theme, cx: &App) -> impl IntoElement {
    let text = crate::i18n::t_resolved(
        "Imported from Google Contacts. Edit these details there, then sync again.",
        cx,
    );
    text_xs(div())
        .id("google-contact-note")
        .a11y_text(text.text)
        .a11y_language(text.locale)
        .px_4()
        .py_3()
        .text_color(colors.muted_foreground)
        .child(text.text)
}

fn visible_rows(
    count: usize,
    section: Option<Bounds<Pixels>>,
    viewport: Bounds<Pixels>,
    offset: Pixels,
) -> Range<usize> {
    let Some(section) = section else {
        return 0..count.min(4 * OVERDRAW);
    };
    let step = ROW_HEIGHT + ROW_GAP;
    let above = f32::from(viewport.top() - section.top() - offset) - LABEL_HEIGHT;
    let first = ((above.max(0.) / step) as usize)
        .saturating_sub(OVERDRAW)
        .min(count);
    let shown = (f32::from(viewport.size.height) / step).ceil() as usize + 2 * OVERDRAW;
    first..(first + shown).min(count)
}

pub(super) fn rows(
    contacts: &WeakEntity<Contacts>,
    search: &str,
    sort: SortOption,
    scroll: &ScrollHandle,
    colors: Theme,
    cx: &mut App,
) -> Option<AnyElement> {
    let query = search.trim().to_lowercase();
    let weak = contacts.clone();
    contacts.upgrade()?.update(cx, |contacts, cx| {
        let google = &contacts.google;
        let mut shown: Vec<usize> = google
            .links
            .unmatched
            .iter()
            .copied()
            .filter(|index| google.contacts[*index].matches(&query))
            .collect();
        if shown.is_empty() {
            return None;
        }
        if sort == SortOption::ReverseAlphabetical {
            shown.reverse();
        }
        let range = visible_rows(
            shown.len(),
            scroll.bounds_for_item(1),
            scroll.bounds(),
            scroll.offset().y,
        );
        let step = ROW_HEIGHT + ROW_GAP;
        let (before, after) = (range.start, shown.len() - range.end);
        let rows: Vec<_> = shown[range]
            .iter()
            .map(|index| {
                let contact = contacts.google.contacts[*index].clone();
                let id = contact.id.clone();
                let selector = id.clone();
                let selection = Selection::Google(id.clone());
                let active = contacts.selected.as_ref() == Some(&selection);
                let title = contact.display_name();
                let detail = contact
                    .emails
                    .first()
                    .or((!contact.organization.is_empty()).then_some(&contact.organization))
                    .filter(|detail| **detail != title)
                    .cloned();
                let label = match &detail {
                    Some(detail) => SharedString::from(format!("{title}, {detail}")),
                    None => title.clone(),
                };
                let weak = weak.clone();
                list::list_row(id, label, active, true, colors)
                    .debug_selector(move || format!("google-contact-{selector}"))
                    .h(px(ROW_HEIGHT))
                    .mb(px(ROW_GAP))
                    .on_click(move |_, _, cx| {
                        let _ = weak.update(cx, |contacts, cx| {
                            contacts.select(Some(selection.clone()), cx)
                        });
                    })
                    .child(contacts.google_avatar(&contact, 20., cx))
                    .child(list::row_label(title, detail, colors))
            })
            .collect();
        Some(
            div()
                .px_2()
                .pb_2()
                .child(
                    list::section_label(NAME, colors)
                        .debug_selector(|| "google-contacts-section".into())
                        .h(px(LABEL_HEIGHT)),
                )
                .child(div().h(px(before as f32 * step)))
                .children(rows)
                .child(div().h(px(after as f32 * step)))
                .into_any_element(),
        )
    })
}

pub(super) fn card(contacts: &WeakEntity<Contacts>, colors: Theme, cx: &App) -> Option<AnyElement> {
    let weak = contacts.clone();
    let contacts = contacts.upgrade()?;
    let google = &contacts.read(cx).google;
    let action =
        |id: &'static str, label: &'static str, act: fn(&mut Contacts, &mut Context<Contacts>)| {
            let label = crate::i18n::t_resolved(label, cx);
            let weak = weak.clone();
            Button::new(id, ButtonVariant::Outline, &colors)
                .debug_selector(move || id.into())
                .a11y_button(label.text)
                .a11y_language(label.locale)
                .h(px(24.))
                .px_2()
                .text_xs()
                .child(label.text)
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, act);
                })
        };
    let logo = || {
        svg()
            .path("editor/GoogleLogo.svg")
            .size(px(14.))
            .flex_shrink_0()
            .text_color(colors.muted_foreground)
    };
    let shell = || div().flex_shrink_0().px_2().py_2();
    if google.activity == Activity::Idle && !google.connected() {
        let label = crate::i18n::t_resolved("Import from Google Contacts", cx);
        return Some(
            shell()
                .child(
                    super::super::nav_item("google-contacts-import", false, colors)
                        .debug_selector(|| "google-contacts-import".into())
                        .a11y_button(label.text)
                        .a11y_language(label.locale)
                        .h_auto()
                        .min_h(px(28.))
                        .py_1()
                        .on_click(move |_, _, cx| {
                            let _ = weak.update(cx, Contacts::import_google);
                        })
                        .child(logo())
                        .child(div().flex_1().min_w_0().child(label.text)),
                )
                .into_any_element(),
        );
    }
    let reconnect = google
        .connection
        .as_ref()
        .is_some_and(|connection| !connection.ready());
    let status = match google.activity {
        Activity::Authorizing => {
            Some(crate::i18n::t("Waiting for authorization in your browser…", cx).to_owned())
        }
        Activity::Syncing => Some(crate::i18n::t("Syncing...", cx).to_owned()),
        Activity::Disconnecting => None,
        Activity::Idle if reconnect => Some(crate::i18n::t("Reconnect required", cx).to_owned()),
        Activity::Idle => google
            .synced_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| {
                let ago = crate::chat::state::distance_to_now(at.into(), chrono::Utc::now());
                crate::i18n::tf("Last synced {0}", &[("0", &ago)], cx)
            }),
    };
    let actions = match google.activity {
        Activity::Authorizing => vec![action(
            "google-contacts-cancel",
            "Cancel",
            Contacts::cancel_google,
        )],
        Activity::Syncing | Activity::Disconnecting => vec![],
        Activity::Idle => vec![
            action(
                "google-contacts-sync",
                if reconnect { "Reconnect" } else { "Sync now" },
                Contacts::import_google,
            ),
            action(
                "google-contacts-disconnect",
                "Disconnect",
                Contacts::disconnect_google,
            ),
        ],
    };
    let busy = google.activity != Activity::Idle;
    Some(
        shell()
            .child(
                div()
                    .debug_selector(|| "google-contacts-card".into())
                    .p_2()
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(colors.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(if busy {
                                spinner("google-contacts-spinner", 14., colors.muted_foreground)
                            } else {
                                logo().into_any_element()
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(text_xs(div()).font_weight(MEDIUM).child(NAME))
                                    .children(status.map(|status| {
                                        text_xs(div())
                                            .id("google-contacts-status")
                                            .a11y_text(status.clone())
                                            .text_color(colors.muted_foreground)
                                            .child(status)
                                    })),
                            ),
                    )
                    .when(!actions.is_empty(), |card| {
                        card.child(div().flex().flex_wrap().gap_1().children(actions))
                    }),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures::{channel::oneshot, executor::block_on, future::BoxFuture};
    use gpui::{Entity, TestAppContext};

    use super::{super::tests::start_library, *};
    use crate::{
        product::{cloud::SESSION_EXPIRED, integrations::fake::FakeIntegrations},
        test_support::{run_queued, wait_until},
    };

    const LIST: &str = "/nango/google-contacts/list";

    fn person(id: &str, name: &str, emails: &[&str]) -> Value {
        json!({"resource_name": id, "name": name, "emails": emails, "organization": null,
            "job_title": null, "photo_url": null})
    }

    fn page(contacts: Vec<Value>, next: Option<&str>) -> (String, Result<Value>) {
        (
            LIST.into(),
            Ok(json!({"contacts": contacts, "next_page_token": next})),
        )
    }

    fn sign_in(fake: &FakeIntegrations, account: Option<&str>) {
        fake.sign_in(account.map(Arc::from));
    }

    fn signed_in_fake() -> FakeIntegrations {
        let fake = FakeIntegrations::default();
        sign_in(&fake, Some("account-a"));
        fake
    }

    struct Fixture {
        runtime: RuntimeHandle,
        view: Entity<Contacts>,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new(service: Arc<dyn Integrations>, cx: &mut TestAppContext) -> Self {
            cx.update(|cx| {
                toasts::install(cx);
                cx.set_global(integrations::Installed(service));
            });
            let (_directory, runtime) = start_library(cx);
            let view = cx.new(|cx| {
                let mut view = Contacts::new(runtime.clone(), cx);
                view.set_viewer(Some("account-a".into()), cx);
                view.activate(cx);
                view
            });
            let fixture = Self {
                runtime,
                view,
                _directory,
            };
            fixture.wait(cx, "the first connection check", |view| {
                view.google.status.is_some()
            });
            fixture
        }

        fn wait(&self, cx: &mut TestAppContext, what: &str, ready: impl Fn(&Contacts) -> bool) {
            wait_until(cx.executor(), what, || {
                self.view.read_with(cx, |view, _| ready(view))
            });
        }

        fn sync(&self, cx: &mut TestAppContext) {
            self.view.update(cx, |view, cx| view.import_google(cx));
            self.wait(cx, "the import", |view| {
                view.google.activity == Activity::Idle
            });
        }

        fn rows(&self, sql: &str) -> Vec<Value> {
            block_on(
                self.runtime
                    .read_rows(sql.into(), vec![])
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        }

        fn stored(&self) -> Vec<String> {
            self.rows("SELECT name FROM local_google_contacts ORDER BY name")
                .iter()
                .map(|row| row["name"].as_str().unwrap().to_owned())
                .collect()
        }

        fn check(&self, account: &str, cx: &mut TestAppContext) {
            let _checks = cx.update(|cx| clean_up(&self.runtime, Some(account.into()), cx));
            run_queued(cx.executor(), &self.runtime);
        }

        fn close(self) {
            drop(self.view);
            block_on(self.runtime.shutdown()).unwrap();
        }
    }

    fn names(view: &Contacts) -> Vec<String> {
        view.google
            .contacts
            .iter()
            .map(|contact| contact.name.to_string())
            .collect()
    }

    #[test]
    fn google_entries_that_share_any_email_become_one_contact() {
        let imported = |value: Value| serde_json::from_value::<Imported>(value).unwrap();
        let rows = merge(vec![
            imported(person("people/1", "Ada", &["ada@home.example"])),
            imported(person("people/2", "Ada L.", &["ada@work.example"])),
            imported(person("people/3", "Grace", &["grace@work.example"])),
            imported(json!({"resource_name": "people/4", "name": null,
                "emails": [" ADA@home.example ", "Ada@Work.example"],
                "organization": "Analytical Engines", "job_title": "Founder",
                "photo_url": null})),
            imported(
                json!({"resource_name": "people/5", "name": null, "emails": [],
                "organization": null, "job_title": null, "photo_url": "https://photo"}),
            ),
        ]);
        let shown: Vec<_> = rows
            .iter()
            .map(|row| (&*row.name, &*row.emails_json, &*row.organization))
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "Ada",
                    r#"["ada@home.example","ada@work.example"]"#,
                    "Analytical Engines"
                ),
                ("Grace", r#"["grace@work.example"]"#, ""),
            ]
        );
    }

    #[test]
    fn scrolling_draws_only_the_nearby_google_contacts() {
        let bounds = |top: f32, height: f32| {
            Bounds::new(
                gpui::point(px(0.), px(top)),
                gpui::size(px(200.), px(height)),
            )
        };
        let viewport = bounds(100., 460.);
        let section = Some(bounds(300., 230_024.));
        assert_eq!(visible_rows(5000, section, viewport, px(0.)), 0..26);
        assert_eq!(
            visible_rows(5000, section, viewport, px(-46_224.)),
            992..1018
        );
        assert_eq!(
            visible_rows(5000, section, viewport, px(-229_764.)),
            4982..5000
        );
    }

    #[gpui::test]
    fn importing_syncing_and_disconnecting_never_touch_other_contacts_or_connections(
        cx: &mut TestAppContext,
    ) {
        let fake = Arc::new(signed_in_fake());
        fake.connections
            .lock()
            .unwrap()
            .push(FakeIntegrations::connection(
                "google-calendar",
                "calendar-1",
                None,
            ));
        fake.on_connect
            .lock()
            .unwrap()
            .push(FakeIntegrations::connection(
                INTEGRATION,
                "contacts-1",
                None,
            ));
        let fixture = Fixture::new(fake.clone(), cx);
        block_on(
            fixture
                .runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        r#"INSERT INTO humans (id, name, email, metadata_json) VALUES
                             ('ada', 'My Ada', 'ada@home.example',
                              '{"additionalEmails":["ada@work.example"]}')"#,
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(database_error)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let humans = "SELECT * FROM humans ORDER BY id";
        let before = fixture.rows(humans);

        fake.responses.lock().unwrap().extend([
            page(
                vec![person(
                    "people/1",
                    "Ada Lovelace",
                    &["ADA@work.example", "ada@new.example"],
                )],
                Some("next"),
            ),
            page(
                vec![person("people/2", "Grace", &["grace@x.example"])],
                None,
            ),
        ]);
        fixture.sync(cx);
        fixture.wait(cx, "both contacts and the match", |view| {
            names(view) == ["Ada Lovelace", "Grace"] && view.google.links.unmatched == [1]
        });
        fixture.view.read_with(cx, |view, _| {
            assert_eq!(view.google.links.by_human["ada"], [0]);
        });
        assert_eq!(
            *fake.opened.lock().unwrap(),
            [(
                INTEGRATION.to_owned(),
                "connect".to_owned(),
                None,
                "contacts".to_owned()
            )]
        );
        let tokens: Vec<_> = fake
            .posts
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| body["page_token"].clone())
            .collect();
        assert_eq!(tokens, [Value::Null, json!("next")]);

        fake.responses
            .lock()
            .unwrap()
            .push(page(vec![person("people/2", "Grace Hopper", &[])], None));
        fixture.sync(cx);
        fixture.wait(cx, "the upstream deletion", |view| {
            names(view) == ["Grace Hopper"]
        });

        fake.responses.lock().unwrap().extend([
            page(vec![person("people/3", "Partial", &[])], Some("next")),
            (LIST.into(), Err(integrations::failure("offline"))),
        ]);
        fixture.sync(cx);
        assert_eq!(fixture.stored(), ["Grace Hopper"]);

        fixture
            .view
            .update(cx, |view, cx| view.disconnect_google(cx));
        fixture.wait(cx, "the disconnect", |view| {
            view.google.activity == Activity::Idle
                && !view.google.connected()
                && names(view).is_empty()
        });
        assert!(fixture.stored().is_empty());
        assert_eq!(
            *fake.connections.lock().unwrap(),
            [FakeIntegrations::connection(
                "google-calendar",
                "calendar-1",
                None
            )]
        );
        assert_eq!(fixture.rows(humans), before);
        fixture.close();
    }

    #[gpui::test]
    fn a_failed_disconnect_still_deletes_the_contacts_and_can_be_retried(cx: &mut TestAppContext) {
        let fake = Arc::new(signed_in_fake());
        fake.connections
            .lock()
            .unwrap()
            .push(FakeIntegrations::connection(
                INTEGRATION,
                "contacts-1",
                None,
            ));
        fake.responses
            .lock()
            .unwrap()
            .push(page(vec![person("people/1", "Ada", &[])], None));
        let fixture = Fixture::new(fake.clone(), cx);
        fixture.sync(cx);
        assert_eq!(fixture.stored(), ["Ada"]);

        *fake.disconnect_error.lock().unwrap() = Some(integrations::failure("offline"));
        fixture
            .view
            .update(cx, |view, cx| view.disconnect_google(cx));
        fixture.wait(cx, "the failed disconnect", |view| {
            view.google.activity == Activity::Idle && names(view).is_empty()
        });
        assert!(fixture.stored().is_empty());
        fixture.view.read_with(cx, |view, _| {
            assert!(view.google.connected());
        });
        *fake.disconnect_error.lock().unwrap() = None;
        fixture
            .view
            .update(cx, |view, cx| view.disconnect_google(cx));
        fixture.wait(cx, "the retried disconnect", |view| {
            !view.google.connected()
        });
        assert!(fake.connections.lock().unwrap().is_empty());
        fixture.close();
    }

    #[gpui::test]
    fn cancelling_authorization_imports_nothing_when_google_connects_later(
        cx: &mut TestAppContext,
    ) {
        let fake = Arc::new(signed_in_fake());
        let fixture = Fixture::new(fake.clone(), cx);
        fixture.view.update(cx, |view, cx| view.import_google(cx));
        wait_until(cx.executor(), "the browser", || {
            !fake.opened.lock().unwrap().is_empty()
        });
        fixture.view.update(cx, |view, cx| view.cancel_google(cx));
        fake.connections
            .lock()
            .unwrap()
            .push(FakeIntegrations::connection(
                INTEGRATION,
                "contacts-1",
                None,
            ));
        cx.executor().advance_clock(integrations::POLL);
        cx.run_until_parked();
        assert!(fake.posts.lock().unwrap().is_empty());
        fixture.close();
    }

    #[gpui::test]
    fn access_that_google_ended_keeps_contacts_and_asks_to_reconnect(cx: &mut TestAppContext) {
        let fake = Arc::new(signed_in_fake());
        let connection = |status| FakeIntegrations::connection(INTEGRATION, "contacts-1", status);
        *fake.connections.lock().unwrap() = vec![connection(None)];
        fake.responses
            .lock()
            .unwrap()
            .push(page(vec![person("people/1", "Ada", &[])], None));
        let fixture = Fixture::new(fake.clone(), cx);
        fixture.sync(cx);

        *fake.connections.lock().unwrap() = vec![connection(Some("reconnect_required"))];
        fixture.view.update(cx, |view, cx| view.load_google(cx));
        fixture.wait(cx, "the reconnect state", |view| {
            view.google
                .connection
                .as_ref()
                .is_some_and(|connection| !connection.ready())
        });
        assert_eq!(fixture.stored(), ["Ada"]);
        fixture.view.update(cx, |view, cx| view.import_google(cx));
        wait_until(cx.executor(), "the browser", || {
            !fake.opened.lock().unwrap().is_empty()
        });
        let opened = fake.opened.lock().unwrap()[0].clone();
        assert_eq!(
            (&*opened.1, opened.2.as_deref()),
            ("reconnect", Some("contacts-1"))
        );
        fixture.close();
    }

    #[gpui::test]
    fn contacts_leave_with_their_account_and_with_a_connection_removed_elsewhere(
        cx: &mut TestAppContext,
    ) {
        let fake = Arc::new(signed_in_fake());
        fake.connections
            .lock()
            .unwrap()
            .push(FakeIntegrations::connection(
                INTEGRATION,
                "contacts-1",
                None,
            ));
        fake.responses.lock().unwrap().extend([
            page(vec![person("people/1", "Ada", &[])], None),
            page(vec![person("people/1", "Ada", &[])], None),
            page(vec![person("people/1", "Ada", &[])], None),
        ]);
        let fixture = Fixture::new(fake.clone(), cx);
        fixture.sync(cx);
        fixture.wait(cx, "the contact", |view| names(view) == ["Ada"]);

        fixture
            .view
            .update(cx, |view, cx| view.set_viewer(None, cx));
        fixture
            .view
            .read_with(cx, |view, _| assert!(names(view).is_empty()));
        assert_eq!(fixture.stored(), ["Ada"]);
        fixture.check("account-a", cx);
        assert_eq!(fixture.stored(), ["Ada"]);
        fixture.check("account-b", cx);
        assert_eq!(fixture.stored(), ["Ada"]);
        sign_in(&fake, Some("account-b"));
        fixture.check("account-a", cx);
        assert_eq!(fixture.stored(), ["Ada"]);
        fixture.check("account-b", cx);
        assert!(fixture.stored().is_empty());

        sign_in(&fake, Some("account-a"));
        fixture
            .view
            .update(cx, |view, cx| view.set_viewer(Some("account-a".into()), cx));
        fixture.sync(cx);
        assert_eq!(fixture.stored(), ["Ada"]);
        fake.connections.lock().unwrap()[0].connection_id = "contacts-2".into();
        fixture.check("account-a", cx);
        assert!(fixture.stored().is_empty());

        fixture.sync(cx);
        assert_eq!(fixture.stored(), ["Ada"]);
        cx.update(|cx| forget(&fixture.runtime, "account-a".into(), cx));
        run_queued(cx.executor(), &fixture.runtime);
        assert!(fixture.stored().is_empty());
        fixture.close();
    }

    #[gpui::test]
    fn an_app_left_open_keeps_contacts_until_their_connection_is_known_to_be_gone(
        cx: &mut TestAppContext,
    ) {
        let fake = Arc::new(signed_in_fake());
        *fake.connections.lock().unwrap() = vec![FakeIntegrations::connection(
            INTEGRATION,
            "contacts-1",
            None,
        )];
        fake.responses
            .lock()
            .unwrap()
            .push(page(vec![person("people/1", "Ada", &[])], None));
        let fixture = Fixture::new(fake.clone(), cx);
        fixture.sync(cx);
        fixture.wait(cx, "the contact", |view| names(view) == ["Ada"]);
        fixture.view.update(cx, |view, _| view.suspend());
        fake.connections.lock().unwrap().clear();

        for error in ["offline", SESSION_EXPIRED] {
            *fake.connections_error.lock().unwrap() = Some(ServiceError::Failed(error.into()));
            fixture.check("account-a", cx);
            assert_eq!(fixture.stored(), ["Ada"], "{error}");
        }
        *fake.connections_error.lock().unwrap() = None;
        *fake.signs_in_during.lock().unwrap() = Some(("connections", Some("account-a".into())));
        let _checks = cx.update(|cx| clean_up(&fixture.runtime, Some("account-a".into()), cx));
        run_queued(cx.executor(), &fixture.runtime);
        assert_eq!(fixture.stored(), ["Ada"], "a list from before a sign-in");

        cx.executor().advance_clock(CHECK_EVERY);
        fixture.wait(cx, "the contacts leave the hidden page", |view| {
            names(view).is_empty()
        });
        assert!(fixture.stored().is_empty());
        fixture.close();
    }

    #[gpui::test]
    fn a_check_from_before_a_reimport_leaves_the_new_import(cx: &mut TestAppContext) {
        let fake = Arc::new(signed_in_fake());
        fake.connections
            .lock()
            .unwrap()
            .push(FakeIntegrations::connection(
                INTEGRATION,
                "contacts-1",
                None,
            ));
        fake.responses.lock().unwrap().extend([
            page(vec![person("people/1", "Ada", &[])], None),
            page(vec![person("people/2", "Grace", &[])], None),
        ]);
        let fixture = Fixture::new(fake.clone(), cx);
        let account: Arc<str> = "account-a".into();
        let session = Session::new(fake.clone(), &account).unwrap();
        fixture.sync(cx);
        let earlier = block_on(retain(&session, &fixture.runtime, &account)).unwrap();
        fixture.sync(cx);

        fake.connections.lock().unwrap().clear();
        let check = |stored| {
            block_on(reconcile(&session, &fixture.runtime, &account, stored)).unwrap();
            fixture.stored()
        };
        assert_eq!(check(earlier), ["Grace"]);
        let current = block_on(retain(&session, &fixture.runtime, &account)).unwrap();
        assert!(check(current).is_empty());
        fixture.close();
    }

    #[gpui::test]
    fn a_new_sign_in_stops_an_import_or_disconnect_from_the_earlier_one(cx: &mut TestAppContext) {
        for (disconnects, during, disconnected) in [
            (false, "connections", &[][..]),
            (false, "post", &[]),
            (true, "connections", &[]),
            (true, "disconnect", &["contacts-1"]),
        ] {
            for account in ["account-a", "account-b"] {
                let case = format!("{disconnects} {during} {account}");
                let fake = Arc::new(signed_in_fake());
                fake.connections.lock().unwrap().extend(
                    ["contacts-1", "contacts-2"]
                        .map(|id| FakeIntegrations::connection(INTEGRATION, id, None)),
                );
                fake.responses
                    .lock()
                    .unwrap()
                    .push(page(vec![person("people/1", "Ada", &[])], None));
                let fixture = Fixture::new(fake.clone(), cx);
                run_queued(cx.executor(), &fixture.runtime);
                *fake.signs_in_during.lock().unwrap() = Some((during, Some(account.into())));
                fixture.view.update(cx, |view, cx| {
                    if disconnects {
                        view.disconnect_google(cx)
                    } else {
                        view.import_google(cx)
                    }
                });
                fixture.wait(cx, &case, |view| view.google.activity == Activity::Idle);
                assert!(fake.signs_in_during.lock().unwrap().is_none(), "{case}");
                assert_eq!(*fake.disconnected.lock().unwrap(), disconnected, "{case}");
                assert!(fixture.stored().is_empty(), "{case}");
                fixture.close();
            }
        }
    }

    struct HeldPages {
        fake: FakeIntegrations,
        pages: Mutex<Vec<oneshot::Sender<Result<Value>>>>,
    }

    impl Integrations for HeldPages {
        fn connections(&self) -> BoxFuture<'static, Result<Vec<Connection>>> {
            self.fake.connections()
        }

        fn open(
            &self,
            integration: &'static str,
            action: &'static str,
            connection: Option<String>,
            return_to: &'static str,
        ) -> BoxFuture<'static, Result<()>> {
            self.fake.open(integration, action, connection, return_to)
        }

        fn post(&self, path: String, body: Value) -> BoxFuture<'static, Result<Value>> {
            self.fake.post(path, body)
        }

        fn signed_in(&self) -> SignedIn {
            self.fake.signed_in()
        }

        fn contacts_request(
            &self,
            signed_in: SignedIn,
            method: Method,
            path: &'static str,
            body: Option<Value>,
        ) -> BoxFuture<'static, Result<Value>> {
            if path != LIST {
                return self.fake.contacts_request(signed_in, method, path, body);
            }
            let (sender, receiver) = oneshot::channel();
            self.pages.lock().unwrap().push(sender);
            Box::pin(async move { receiver.await.unwrap_or(Err(ServiceError::Cancelled)) })
        }

        fn open_contacts(
            &self,
            signed_in: SignedIn,
            action: &'static str,
            connection: Option<String>,
        ) -> BoxFuture<'static, Result<()>> {
            self.fake.open_contacts(signed_in, action, connection)
        }

        fn photo(&self, url: String) -> BoxFuture<'static, Result<Vec<u8>>> {
            self.fake.photo(url)
        }
    }

    #[gpui::test]
    fn contacts_that_arrive_after_a_disconnect_are_not_saved(cx: &mut TestAppContext) {
        let held = Arc::new(HeldPages {
            fake: signed_in_fake(),
            pages: Mutex::default(),
        });
        held.fake
            .connections
            .lock()
            .unwrap()
            .push(FakeIntegrations::connection(
                INTEGRATION,
                "contacts-1",
                None,
            ));
        let fixture = Fixture::new(held.clone(), cx);
        fixture.view.update(cx, |view, cx| view.import_google(cx));
        wait_until(cx.executor(), "the page request", || {
            !held.pages.lock().unwrap().is_empty()
        });
        fixture
            .view
            .update(cx, |view, cx| view.disconnect_google(cx));
        let late = held.pages.lock().unwrap().pop().unwrap();
        let _ = late.send(page(vec![person("people/1", "Ada", &[])], None).1);
        fixture.wait(cx, "the disconnect", |view| {
            view.google.activity == Activity::Idle && !view.google.connected()
        });
        assert!(fixture.stored().is_empty());
        assert!(
            fixture
                .rows("SELECT account_id FROM local_google_contact_sources")
                .is_empty()
        );
        fixture.close();
    }
}

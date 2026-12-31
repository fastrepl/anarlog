use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use desktop_runtime::{Reply, Result, RuntimeHandle, ServiceError};
use serde_json::Value;
use sqlx::{SqliteConnection, SqlitePool};

use super::data::{Channel, Labels};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Human,
    Organization,
}

impl Kind {
    fn table(self) -> &'static str {
        match self {
            Self::Human => "humans",
            Self::Organization => "organizations",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Name,
    JobTitle,
    Email,
    Phone,
    LinkedIn,
    Memo,
    Organization,
}

impl Channel {
    pub fn field(self) -> Field {
        match self {
            Self::Email => Field::Email,
            Self::Phone => Field::Phone,
        }
    }

    fn additional_key(self) -> &'static str {
        match self {
            Self::Email => "additionalEmails",
            Self::Phone => "additionalPhones",
        }
    }

    fn labels_key(self) -> &'static str {
        match self {
            Self::Email => "emailLabels",
            Self::Phone => "phoneLabels",
        }
    }
}

impl Field {
    fn assignment(self) -> &'static str {
        match self {
            Self::Name => "name = ?",
            Self::JobTitle => "job_title = ?",
            Self::Email => "email = ?",
            Self::Phone => "phone = ?",
            Self::LinkedIn => "linkedin_username = ?",
            Self::Memo => "memo = ?",
            Self::Organization => "organization_id = ?",
        }
    }
}

#[derive(Clone, Debug)]
pub enum Write {
    CreateHuman {
        id: String,
        owner: String,
        name: String,
    },
    CreateOrganization {
        id: String,
        owner: String,
        name: String,
    },
    UpdateHuman {
        id: String,
        field: Field,
        value: String,
    },
    TypeEmail {
        id: String,
        value: String,
    },
    FinishEmail {
        id: String,
        value: String,
        rows: Arc<Mutex<EntryRows>>,
    },
    Entry {
        id: String,
        channel: Channel,
        row: u64,
        value: String,
        label: Option<String>,
        wanted: Vec<(String, Option<String>)>,
        rows: Arc<Mutex<EntryRows>>,
    },
    EntryLabel {
        id: String,
        channel: Channel,
        primary: String,
        row: Option<u64>,
        label: Option<String>,
        rows: Arc<Mutex<EntryRows>>,
    },
    RenameOrganization {
        id: String,
        name: String,
    },
    TogglePin(Kind, String),
    Reorder(Vec<(Kind, String)>),
    Delete(Kind, String),
    SetSelfHuman(Option<String>),
    MarkSelfHuman {
        id: String,
        owner: String,
    },
    Avatar(Kind, String, Option<String>),
    Merge {
        selected: String,
        duplicate: String,
    },
    Enhance {
        id: String,
        owner: String,
        seen: [String; 3],
        name: Option<String>,
        email: Option<String>,
        company: Option<String>,
    },
}

fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

pub fn submit(runtime: &RuntimeHandle, write: Write) -> Result<Reply<()>> {
    runtime.submit(move |services| async move { apply(services.db.pool(), write).await })
}

pub async fn apply(pool: &SqlitePool, write: Write) -> Result<()> {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rows = match &write {
        Write::Entry { rows, .. }
        | Write::EntryLabel { rows, .. }
        | Write::FinishEmail { rows, .. } => Some(rows.clone()),
        _ => None,
    };
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.map_err(failure)?;
    match run(&mut transaction, write, &now).await {
        Ok(()) => {
            transaction.commit().await.map_err(failure)?;
            if let Some(rows) = rows {
                rows.lock().unwrap().committed();
            }
            Ok(())
        }
        Err(error) => {
            let _ = transaction.rollback().await;
            Err(error)
        }
    }
}

async fn run(conn: &mut SqliteConnection, write: Write, now: &str) -> Result<()> {
    use anlg_db_app as db;
    match write {
        Write::CreateHuman { id, owner, name } => {
            db::create_human(conn, &id, &owner, &name, "", now)
                .await
                .map_err(failure)?;
        }
        Write::CreateOrganization { id, owner, name } => {
            db::create_organization(conn, &id, &owner, &name, now)
                .await
                .map_err(failure)?;
        }
        Write::UpdateHuman { id, field, value } => {
            update_human(conn, &id, field, value, field == Field::Email, now).await?
        }
        Write::TypeEmail { id, value } => {
            update_human(conn, &id, Field::Email, value, false, now).await?
        }
        Write::FinishEmail { id, value, rows } => {
            rows.lock().unwrap().saving = None;
            if let Some(before) = stored_entries(conn, Channel::Email, &id).await?
                && before.primary == value
                && before.has_additional(&value)
            {
                let after = rows.lock().unwrap().finish(before.clone());
                save_entries(conn, Channel::Email, &id, &before, &after, now).await?;
            }
        }
        Write::Entry {
            id,
            channel,
            row,
            value,
            label,
            wanted,
            rows,
        } => {
            rows.lock().unwrap().saving = None;
            let Some(before) = stored_entries(conn, channel, &id).await? else {
                return if value.is_empty() {
                    Ok(())
                } else {
                    Err(ServiceError::Conflict)
                };
            };
            let after = rows
                .lock()
                .unwrap()
                .edit(before.clone(), row, &wanted, &value, label)?;
            save_entries(conn, channel, &id, &before, &after, now).await?;
        }
        Write::EntryLabel {
            id,
            channel,
            primary,
            row,
            label,
            rows,
        } => {
            rows.lock().unwrap().saving = None;
            let before = stored_entries(conn, channel, &id)
                .await?
                .filter(|before| row.is_some() || before.primary == primary)
                .ok_or(ServiceError::Conflict)?;
            let after = rows.lock().unwrap().label(before.clone(), row, label)?;
            save_entries(conn, channel, &id, &before, &after, now).await?;
        }
        Write::RenameOrganization { id, name } => {
            db::update_contact_fields(conn, "organizations", &[("name = ?", name)], now, &id)
                .await
                .map_err(failure)?;
        }
        Write::TogglePin(kind, id) => {
            db::toggle_contact_pin(conn, kind.table(), &id, now)
                .await
                .map_err(failure)?;
        }
        Write::Reorder(entries) => {
            for (index, (kind, id)) in entries.iter().enumerate() {
                db::set_pinned_order(conn, kind.table(), index as i64, id, now)
                    .await
                    .map_err(failure)?;
            }
        }
        Write::Delete(kind, id) => {
            db::soft_delete_contact(conn, kind.table(), &id, now)
                .await
                .map_err(failure)?;
            if kind == Kind::Human {
                crate::meeting::speaker::clear_self_human_id_if_matches(conn, &id).await?;
            }
        }
        Write::SetSelfHuman(Some(id)) => {
            crate::meeting::speaker::set_self_human_id(conn, &id, now).await?;
        }
        Write::MarkSelfHuman { id, owner } => {
            crate::meeting::speaker::set_self_human_id(conn, &id, now).await?;
            crate::meeting::speaker::bind_self_human_owner(conn, &owner, &id, now).await?;
        }
        Write::SetSelfHuman(None) => {
            crate::meeting::speaker::clear_self_human_id(conn).await?;
        }
        Write::Avatar(kind, id, avatar) => {
            db::update_contact_avatar(conn, kind.table(), avatar.as_deref(), &id, now)
                .await
                .map_err(failure)?;
        }
        Write::Merge {
            selected,
            duplicate,
        } => merge(conn, &selected, &duplicate, now).await?,
        Write::Enhance {
            id,
            owner,
            seen,
            name,
            email,
            company,
        } => {
            let current: Option<(String, String, String)> = sqlx::query_as(
                "SELECT name, email, organization_id FROM humans WHERE id = ? AND deleted_at IS NULL",
            )
            .bind(&id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(failure)?;
            let [seen_name, seen_email, seen_organization] = seen;
            if current != Some((seen_name, seen_email, seen_organization)) {
                return Ok(());
            }
            let company = company.unwrap_or_default();
            if !company.is_empty() {
                db::insert_organization_by_name_if_missing(
                    conn,
                    &uuid::Uuid::new_v4().to_string(),
                    &owner,
                    &company,
                    now,
                )
                .await
                .map_err(failure)?;
            }
            let mut assignments: Vec<(&'static str, String)> = Vec::new();
            assignments.extend(name.map(|name| ("name = ?", name)));
            assignments.extend(email.map(|email| ("email = ?", email)));
            if !company.is_empty() {
                assignments.push((
                    "organization_id = CASE WHEN organization_id = '' THEN COALESCE((SELECT id FROM organizations WHERE lower(name) = lower(?) AND deleted_at IS NULL ORDER BY created_at, id LIMIT 1), organization_id) ELSE organization_id END",
                    company,
                ));
            }
            if !assignments.is_empty() {
                db::update_contact_fields(conn, "humans", &assignments, now, &id)
                    .await
                    .map_err(failure)?;
            }
        }
    }
    Ok(())
}

async fn update_human(
    conn: &mut SqliteConnection,
    id: &str,
    field: Field,
    value: String,
    drop_duplicates: bool,
    now: &str,
) -> Result<()> {
    let channel = Channel::ALL
        .into_iter()
        .find(|channel| channel.field() == field);
    let before = match channel {
        Some(channel) => stored_entries(conn, channel, id).await?,
        None => None,
    };
    anlg_db_app::update_contact_fields(
        conn,
        "humans",
        &[(field.assignment(), value.clone())],
        now,
        id,
    )
    .await
    .map_err(failure)?;
    if let (Some(channel), Some(before)) = (channel, before) {
        let after = before.clone().replace_primary(value, drop_duplicates);
        save_entries(conn, channel, id, &before, &after, now).await?;
    }
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entries {
    pub primary: String,
    pub additional: Vec<String>,
    pub labels: Labels,
}

impl Entries {
    fn has_additional(&self, value: &str) -> bool {
        self.additional
            .iter()
            .any(|stored| same_value(stored, value))
    }

    fn drop_unused_labels(&mut self) {
        self.labels.retain(&self.primary, &self.additional);
    }

    fn replace_primary(mut self, value: String, drop_duplicates: bool) -> Self {
        self.drop_unused_labels();
        let from_is_additional = self.has_additional(&self.primary);
        self.labels
            .move_primary(&self.primary, &value, from_is_additional);
        self.primary = value;
        if drop_duplicates {
            return self.drop_duplicates();
        }
        self.drop_unused_labels();
        self
    }

    fn drop_duplicates(mut self) -> Self {
        self.additional = anlg_db_app::normalize_additional_values(&self.primary, self.additional);
        self.drop_unused_labels();
        self
    }

    fn change(mut self, change: &EntryChange) -> Self {
        self.drop_unused_labels();
        match change {
            EntryChange::Value {
                replaced,
                left_unlabelled,
                value,
                label,
            } => {
                let label = match replaced {
                    Some(replaced) => self.labels.additional(replaced).map(str::to_owned),
                    None => label.clone(),
                };
                let place = self
                    .additional
                    .iter()
                    .position(|stored| Some(stored) == replaced.as_ref());
                match place {
                    Some(index) => self.additional[index].clone_from(value),
                    None => self.additional.push(value.clone()),
                }
                self.additional =
                    anlg_db_app::normalize_additional_values(&self.primary, self.additional);
                if label.is_some() && self.has_additional(value) {
                    self.labels.set_additional(value, label.as_deref());
                    if let Some(left) = left_unlabelled
                        && !same_value(left, value)
                        && !same_value(left, &self.primary)
                        && self.labels.additional(left) == label.as_deref()
                    {
                        self.labels.set_additional(left, None);
                    }
                }
                self.drop_unused_labels();
            }
            EntryChange::Label { value, label } => {
                self.labels.set_additional(value, label.as_deref())
            }
            EntryChange::PrimaryLabel { value, label } if *value == self.primary => {
                if !self.has_additional(value) {
                    self.labels.set_additional(value, None);
                }
                self.labels.set_primary(value, label.as_deref())
            }
            EntryChange::PrimaryLabel { .. } => {}
            EntryChange::Finish { primary } => {
                self.additional =
                    anlg_db_app::normalize_additional_values(primary, self.additional);
            }
        }
        self
    }
}

#[derive(Debug, Default)]
pub struct EntryRows {
    stored: HashMap<u64, String>,
    dropped: Option<DroppedRows>,
    dropped_here: HashSet<u64>,
    saving: Option<(HashMap<u64, String>, Option<DroppedRows>, EntryChange)>,
    saved: Vec<EntryChange>,
}

#[derive(Debug)]
struct DroppedRows {
    left: Entries,
    labels: HashMap<u64, Option<String>>,
}

#[derive(Debug)]
enum EntryChange {
    Value {
        replaced: Option<String>,
        left_unlabelled: Option<String>,
        value: String,
        label: Option<String>,
    },
    Label {
        value: String,
        label: Option<String>,
    },
    PrimaryLabel {
        value: String,
        label: Option<String>,
    },
    Finish {
        primary: String,
    },
}

impl EntryRows {
    pub fn new(rows: impl IntoIterator<Item = (u64, String)>) -> Self {
        Self {
            stored: rows.into_iter().collect(),
            ..Self::default()
        }
    }

    pub fn forget(&mut self, row: u64) {
        self.stored.remove(&row);
    }

    pub fn dropped_here(&self, row: u64) -> bool {
        self.dropped_here.contains(&row)
    }

    pub fn refresh(&mut self, rows: impl IntoIterator<Item = (u64, String)>) {
        let mut refreshed = Self::new(
            rows.into_iter()
                .filter(|(row, value)| !value.is_empty() || self.stored.contains_key(row)),
        );
        refreshed.dropped = self.dropped.take().filter(|dropped| {
            dropped
                .labels
                .keys()
                .any(|row| refreshed.stored.get(row).is_some_and(String::is_empty))
        });
        *self = refreshed;
    }

    pub fn show_saved(&mut self, entries: Entries) -> Entries {
        self.saved
            .drain(..)
            .fold(entries, |entries, change| entries.change(&change))
    }

    fn edit(
        &mut self,
        entries: Entries,
        row: u64,
        wanted: &[(String, Option<String>)],
        value: &str,
        label: Option<String>,
    ) -> Result<Entries> {
        let dropped_by_last_save = self.dropped.take().is_some_and(|dropped| {
            dropped.left == entries && dropped.labels.get(&row) == Some(&label)
        });
        self.dropped_here.remove(&row);
        self.clear_gone(&entries.additional);
        let held = |stored: &str| {
            !stored.is_empty()
                && self
                    .stored
                    .iter()
                    .any(|(other, value)| *other != row && same_value(value, stored))
        };
        let already_listed = !self.stored.contains_key(&row) && entries.has_additional(value);
        let label = label.filter(|_| !already_listed);
        let mut left_unlabelled = None;
        let replaced = match self.stored.get(&row) {
            Some(stored) if held(stored) => {
                let mut labels = wanted
                    .iter()
                    .filter(|(wanted, _)| same_value(wanted, stored))
                    .map(|(_, label)| label)
                    .peekable();
                if labels.peek().is_some() && labels.all(Option::is_none) {
                    left_unlabelled = Some(stored.clone());
                }
                None
            }
            _ if dropped_by_last_save => None,
            Some(stored) if stored.is_empty() => {
                if !value.is_empty() && !entries.additional.iter().any(|stored| stored == value) {
                    return Err(ServiceError::Conflict);
                }
                return Ok(entries);
            }
            Some(stored) if wanted.iter().any(|(wanted, _)| same_value(wanted, stored)) => {
                if !value.is_empty() {
                    return Err(ServiceError::Conflict);
                }
                self.stored.remove(&row);
                return Ok(entries);
            }
            stored => stored.cloned(),
        };
        let change = EntryChange::Value {
            replaced,
            left_unlabelled,
            value: value.to_owned(),
            label,
        };
        let labels = entries.labels.clone();
        let entries = entries.change(&change);
        let mut dropped = self.dropped_rows(&labels, &entries, value);
        dropped.labels.remove(&row);
        let mut rows = self.stored.clone();
        match entries
            .additional
            .iter()
            .find(|stored| same_value(stored, value))
        {
            Some(stored) => {
                if !already_listed || held(value) {
                    rows.insert(row, stored.clone());
                }
                for value in rows.values_mut().filter(|value| same_value(value, stored)) {
                    value.clone_from(stored);
                }
            }
            None => {
                rows.remove(&row);
            }
        }
        self.saving = Some((rows, Some(dropped), change));
        Ok(entries)
    }

    fn label(
        &mut self,
        entries: Entries,
        row: Option<u64>,
        label: Option<String>,
    ) -> Result<Entries> {
        self.clear_gone(&entries.additional);
        let change = match row {
            Some(row) => EntryChange::Label {
                value: self
                    .stored
                    .get(&row)
                    .filter(|stored| !stored.is_empty())
                    .cloned()
                    .ok_or(ServiceError::Conflict)?,
                label,
            },
            None => EntryChange::PrimaryLabel {
                value: entries.primary.clone(),
                label,
            },
        };
        let entries = entries.change(&change);
        self.saving = Some((self.stored.clone(), None, change));
        Ok(entries)
    }

    fn finish(&mut self, entries: Entries) -> Entries {
        self.clear_gone(&entries.additional);
        let change = EntryChange::Finish {
            primary: entries.primary.clone(),
        };
        let labels = entries.labels.clone();
        let entries = entries.drop_duplicates();
        let dropped = self.dropped_rows(&labels, &entries, "");
        self.saving = Some((self.stored.clone(), Some(dropped), change));
        entries
    }

    fn dropped_rows(&self, labels: &Labels, left: &Entries, value: &str) -> DroppedRows {
        DroppedRows {
            left: left.clone(),
            labels: self
                .stored
                .iter()
                .filter(|(_, stored)| {
                    !stored.is_empty()
                        && (same_value(stored, value) || !left.has_additional(stored))
                })
                .map(|(row, stored)| (*row, labels.additional(stored).map(str::to_owned)))
                .collect(),
        }
    }

    fn clear_gone(&mut self, additional: &[String]) {
        for value in self.stored.values_mut() {
            if !additional.contains(value) {
                value.clear();
            }
        }
    }

    fn committed(&mut self) {
        if let Some((rows, dropped, change)) = self.saving.take() {
            self.stored = rows;
            self.dropped_here
                .extend(dropped.iter().flat_map(|dropped| dropped.labels.keys()));
            self.dropped = dropped;
            self.saved.push(change);
        }
    }
}

pub(super) fn same_value(left: &str, right: &str) -> bool {
    left.trim().to_lowercase() == right.trim().to_lowercase()
}

fn entries_from_metadata(channel: Channel, primary: String, metadata_json: &str) -> Entries {
    let metadata = serde_json::from_str::<Value>(metadata_json).unwrap_or_default();
    Entries {
        primary,
        additional: metadata[channel.additional_key()]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect(),
        labels: serde_json::from_value(metadata[channel.labels_key()].clone()).unwrap_or_default(),
    }
}

async fn stored_entries(
    conn: &mut SqliteConnection,
    channel: Channel,
    id: &str,
) -> Result<Option<Entries>> {
    let stored: Option<(String, String, String)> = sqlx::query_as(
        "SELECT email, phone, metadata_json FROM humans WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(failure)?;
    Ok(stored.map(|(email, phone, metadata)| {
        let primary = match channel {
            Channel::Email => email,
            Channel::Phone => phone,
        };
        entries_from_metadata(channel, primary, &metadata)
    }))
}

fn entries_metadata(
    channel: Channel,
    before: &Entries,
    after: &Entries,
) -> Result<Vec<(&'static str, Option<String>)>> {
    let mut changes = Vec::new();
    if after.additional != before.additional {
        let json = (!after.additional.is_empty())
            .then(|| serde_json::to_string(&after.additional))
            .transpose()
            .map_err(failure)?;
        changes.push((channel.additional_key(), json));
    }
    if after.labels != before.labels {
        let json = (!after.labels.is_empty())
            .then(|| serde_json::to_string(&after.labels))
            .transpose()
            .map_err(failure)?;
        changes.push((channel.labels_key(), json));
    }
    Ok(changes)
}

async fn save_entries(
    conn: &mut SqliteConnection,
    channel: Channel,
    id: &str,
    before: &Entries,
    after: &Entries,
    now: &str,
) -> Result<()> {
    let changes = entries_metadata(channel, before, after)?;
    if !changes.is_empty() {
        anlg_db_app::update_human_metadata(conn, &changes, now, id)
            .await
            .map_err(failure)?;
    }
    Ok(())
}

fn merge_entries(mut merged: Entries, mut other: Entries) -> Entries {
    merged.drop_unused_labels();
    other.drop_unused_labels();
    if merged.primary.trim().is_empty() {
        merged.primary = other.primary.clone();
        if let Some(label) = other.labels.primary(&other.primary) {
            merged.labels.set_primary(&other.primary, Some(label));
        }
    } else {
        merged.additional.push(other.primary.clone());
        if let Some(label) = other.labels.primary(&other.primary)
            && merged.labels.additional(&other.primary).is_none()
        {
            merged.labels.set_additional(&other.primary, Some(label));
        }
    }
    merged.additional.extend(other.additional);
    merged.additional =
        anlg_db_app::normalize_additional_values(&merged.primary, merged.additional);
    merged.labels.merge(&other.labels);
    merged.drop_unused_labels();
    merged
}

fn merge_text(primary: &str, duplicate: &str) -> String {
    match (primary.is_empty(), duplicate.is_empty()) {
        (_, true) => primary.to_owned(),
        (true, false) => duplicate.to_owned(),
        (false, false) => format!("{primary}, {duplicate}"),
    }
}

async fn merge(
    conn: &mut SqliteConnection,
    selected: &str,
    duplicate: &str,
    now: &str,
) -> Result<()> {
    use anlg_db_app as db;
    let rows = db::list_merge_humans(conn, selected, duplicate)
        .await
        .map_err(failure)?;
    let self_id = rows
        .iter()
        .find(|row| row.id == row.owner_user_id)
        .map(|row| row.id.as_str())
        .unwrap_or(if duplicate == db::DEFAULT_USER_ID {
            duplicate
        } else {
            selected
        });
    let (primary_id, duplicate_id) = if self_id == duplicate {
        (duplicate, selected)
    } else {
        (selected, duplicate)
    };
    let missing = || failure("Both contacts must exist before they can be merged");
    let primary = rows
        .iter()
        .find(|row| row.id == primary_id)
        .ok_or_else(missing)?;
    let other = rows
        .iter()
        .find(|row| row.id == duplicate_id)
        .ok_or_else(missing)?;
    let organization = if primary.organization_id.is_empty() {
        &other.organization_id
    } else {
        &primary.organization_id
    };
    let mut metadata = Vec::new();
    let [email, phone] = [
        (Channel::Email, &primary.email, &other.email),
        (Channel::Phone, &primary.phone, &other.phone),
    ]
    .map(|(channel, primary_value, other_value)| {
        let before = entries_from_metadata(channel, primary_value.clone(), &primary.metadata_json);
        let other = entries_from_metadata(channel, other_value.clone(), &other.metadata_json);
        let merged = merge_entries(before.clone(), other);
        entries_metadata(channel, &before, &merged).map(|changes| {
            metadata.extend(changes);
            merged.primary
        })
    });
    let (email, phone) = (email?, phone?);
    db::tombstone_duplicate_participant_mappings(conn, now, duplicate_id, primary_id)
        .await
        .map_err(failure)?;
    db::reassign_participant_mappings(conn, primary_id, duplicate_id, now)
        .await
        .map_err(failure)?;
    reassign_speakers(conn, primary_id, &primary.name, duplicate_id, now).await?;
    db::update_merged_human(
        conn,
        &merge_text(&primary.job_title, &other.job_title),
        &merge_text(&primary.linkedin_username, &other.linkedin_username),
        &phone,
        &merge_text(&primary.memo, &other.memo),
        organization,
        &email,
        &metadata,
        now,
        primary_id,
    )
    .await
    .map_err(failure)?;
    db::soft_delete_contact(conn, "humans", duplicate_id, now)
        .await
        .map_err(failure)?;
    crate::meeting::speaker::remap_self_human_id_if_matches(conn, duplicate_id, primary_id, now)
        .await?;
    Ok(())
}

fn reassign(value: &mut Value, primary: &str, duplicate: &str) -> bool {
    if value.get("human_id").and_then(Value::as_str) != Some(duplicate) {
        return false;
    }
    value["human_id"] = Value::String(primary.to_owned());
    true
}

async fn reassign_speakers(
    conn: &mut SqliteConnection,
    primary: &str,
    primary_name: &str,
    duplicate: &str,
    now: &str,
) -> Result<()> {
    let transcripts: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, speaker_hints_json FROM transcripts WHERE instr(speaker_hints_json, ?) > 0",
    )
    .bind(duplicate)
    .fetch_all(&mut *conn)
    .await
    .map_err(failure)?;
    for (id, json) in transcripts {
        let Ok(mut hints) = serde_json::from_str::<Value>(&json) else {
            continue;
        };
        let mut changed = false;
        for hint in hints.as_array_mut().into_iter().flatten() {
            if !matches!(
                hint.get("type").and_then(Value::as_str),
                Some("automatic_speaker_assignment" | "user_speaker_assignment")
            ) {
                continue;
            }
            let Some(value) = hint.get_mut("value") else {
                continue;
            };
            if let Some(encoded) = value.as_str() {
                let Ok(mut assignment) = serde_json::from_str::<Value>(encoded) else {
                    continue;
                };
                if reassign(&mut assignment, primary, duplicate) {
                    *value = Value::String(assignment.to_string());
                    changed = true;
                }
            } else {
                changed |= reassign(value, primary, duplicate);
            }
        }
        if changed {
            sqlx::query(
                "UPDATE transcripts SET speaker_hints_json = ?, updated_at = ? WHERE id = ?",
            )
            .bind(hints.to_string())
            .bind(now)
            .bind(id)
            .execute(&mut *conn)
            .await
            .map_err(failure)?;
        }
    }
    let transcript_metadata: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, metadata_json FROM transcripts WHERE instr(metadata_json, ?) > 0",
    )
    .bind(duplicate)
    .fetch_all(&mut *conn)
    .await
    .map_err(failure)?;
    for (id, json) in transcript_metadata {
        if let Some(updated) =
            crate::meeting::speaker::remap_metadata_self_human_id(&json, duplicate, primary)?
        {
            sqlx::query("UPDATE transcripts SET metadata_json = ?, updated_at = ? WHERE id = ?")
                .bind(updated)
                .bind(now)
                .bind(id)
                .execute(&mut *conn)
                .await
                .map_err(failure)?;
        }
    }
    let sessions: Vec<(String, String)> =
        sqlx::query_as("SELECT id, metadata_json FROM sessions WHERE instr(metadata_json, ?) > 0")
            .bind(duplicate)
            .fetch_all(&mut *conn)
            .await
            .map_err(failure)?;
    for (id, json) in sessions {
        let Ok(mut metadata) = serde_json::from_str::<Value>(&json) else {
            continue;
        };
        let mut changed = false;
        if let Some(object) = metadata.as_object_mut()
            && object
                .get(crate::meeting::speaker::SELF_HUMAN_ID_SETTING_KEY)
                .and_then(Value::as_str)
                .map(str::trim)
                == Some(duplicate)
        {
            object.insert(
                crate::meeting::speaker::SELF_HUMAN_ID_SETTING_KEY.to_owned(),
                Value::String(primary.to_owned()),
            );
            changed = true;
        }
        if let Some(intervals) = metadata
            .pointer_mut("/speaker_context/intervals")
            .and_then(Value::as_array_mut)
        {
            for participant in intervals
                .iter_mut()
                .filter_map(|interval| interval.get_mut("participants")?.as_array_mut())
                .flatten()
            {
                changed |= reassign(participant, primary, duplicate);
                if !primary_name.trim().is_empty()
                    && participant.get("human_id").and_then(Value::as_str) == Some(primary)
                    && participant.get("name").and_then(Value::as_str) != Some(primary_name)
                {
                    participant["name"] = Value::String(primary_name.to_owned());
                    changed = true;
                }
            }
        }
        if changed {
            sqlx::query("UPDATE sessions SET metadata_json = ?, updated_at = ? WHERE id = ?")
                .bind(metadata.to_string())
                .bind(now)
                .bind(id)
                .execute(&mut *conn)
                .await
                .map_err(failure)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use desktop_runtime::{CancellationToken, Profile, SessionId};
    use futures::executor::block_on;

    use super::*;
    use crate::meeting::store::TranscriptStore;

    async fn start() -> (tempfile::TempDir, RuntimeHandle) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("contacts.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        (directory, runtime)
    }

    async fn apply(runtime: &RuntimeHandle, write: Write) {
        submit(runtime, write).unwrap().receive().await.unwrap();
    }

    async fn sql(runtime: &RuntimeHandle, sql: &'static str) -> Value {
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap()
            .into_iter()
            .next()
            .map(|row| row["value"].clone())
            .unwrap_or(Value::Null)
    }

    #[test]
    fn a_new_primary_email_leaves_the_additional_list() {
        block_on(async {
            let (_directory, runtime) = start().await;
            apply(
                &runtime,
                Write::CreateHuman {
                    id: "h".into(),
                    owner: "u".into(),
                    name: "Ada".into(),
                },
            )
            .await;
            for email in ["a@x.com", " A@X.com ", "b@x.com", ""] {
                apply(
                    &runtime,
                    Write::Entry {
                        id: "h".into(),
                        channel: Channel::Email,
                        row: 1,
                        value: email.into(),
                        label: None,
                        wanted: Vec::new(),
                        rows: Default::default(),
                    },
                )
                .await;
            }
            assert_eq!(
                sql(
                    &runtime,
                    "SELECT json_extract(metadata_json, '$.additionalEmails') AS value FROM humans"
                )
                .await,
                r#"["a@x.com","b@x.com"]"#
            );
            apply(
                &runtime,
                Write::UpdateHuman {
                    id: "h".into(),
                    field: Field::Email,
                    value: "B@x.com".into(),
                },
            )
            .await;
            assert_eq!(
                sql(&runtime, "SELECT email || ' ' || json_extract(metadata_json, '$.additionalEmails') AS value FROM humans").await,
                r#"B@x.com ["a@x.com"]"#
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn labels_follow_the_number_they_were_chosen_for() {
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(
                &runtime,
                r#"INSERT INTO humans (id, phone, metadata_json) VALUES ('h', '+1 206 555 0142', '{"avatarDataUrl":"photo","additionalPhones":["+44 20 7946 0958","02-312-3456"]}')"#,
            )
            .await;
            let rows = Arc::new(Mutex::new(EntryRows::new([
                (1, "+44 20 7946 0958".into()),
                (2, "02-312-3456".into()),
            ])));
            let label = |row, label: Option<&str>| {
                submit(
                    &runtime,
                    Write::EntryLabel {
                        id: "h".into(),
                        channel: Channel::Phone,
                        primary: "+1 206 555 0142".into(),
                        row,
                        label: label.map(str::to_owned),
                        rows: rows.clone(),
                    },
                )
                .unwrap()
                .receive()
            };
            let edit = |row, value: &str, label: &str, wanted: &[&str]| {
                submit(
                    &runtime,
                    Write::Entry {
                        id: "h".into(),
                        channel: Channel::Phone,
                        row,
                        value: value.into(),
                        label: Some(label.into()),
                        wanted: wanted
                            .iter()
                            .map(|value| (value.to_string(), Some("work".into())))
                            .collect(),
                        rows: rows.clone(),
                    },
                )
                .unwrap()
                .receive()
            };
            let shown = || async {
                let rows = runtime
                    .submit(|services| async move {
                        services
                            .executor
                            .execute(super::super::data::CONTACTS_SQL.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
                let data = super::super::data::decode(&rows);
                let human = data.human("h").unwrap();
                assert_eq!(human.avatar.as_deref(), Some("photo"));
                std::iter::once((&human.phone, human.phone_labels.primary(&human.phone)))
                    .chain(
                        human
                            .additional_phones
                            .iter()
                            .map(|phone| (phone, human.phone_labels.additional(phone))),
                    )
                    .map(|(phone, label)| format!("{phone} {}", label.unwrap_or("-")))
                    .collect::<Vec<_>>()
            };

            label(None, Some("mobile")).await.unwrap();
            label(Some(1), Some("work")).await.unwrap();
            label(Some(2), Some("home")).await.unwrap();
            for typed in ["+1 206 555 014", "02-312-3456", "+82 10 1234 5678"] {
                apply(
                    &runtime,
                    Write::UpdateHuman {
                        id: "h".into(),
                        field: Field::Phone,
                        value: typed.into(),
                    },
                )
                .await;
            }
            edit(1, "02-312-3456", "work", &["02-312-3456"])
                .await
                .unwrap();
            edit(2, "+44 20 7946 0958", "home", &["02-312-3456"])
                .await
                .unwrap();
            assert_eq!(
                shown().await,
                [
                    "+82 10 1234 5678 mobile",
                    "02-312-3456 work",
                    "+44 20 7946 0958 home"
                ]
            );

            sql(
                &runtime,
                r#"UPDATE humans SET phone = '+1 555 0100', metadata_json = json_set(metadata_json, '$.additionalPhones', json('["02-312-3456","+33 1 23 45 67 89"]'))"#,
            )
            .await;
            assert_eq!(
                shown().await,
                ["+1 555 0100 -", "02-312-3456 work", "+33 1 23 45 67 89 -"]
            );
            assert!(matches!(
                label(Some(2), Some("home")).await,
                Err(ServiceError::Conflict)
            ));
            label(Some(1), None).await.unwrap();
            assert_eq!(
                shown().await,
                ["+1 555 0100 -", "02-312-3456 -", "+33 1 23 45 67 89 -"]
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_label_removed_from_the_primary_email_stays_removed_when_it_is_an_extra_again() {
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(
                &runtime,
                r#"INSERT INTO humans (id, email, metadata_json) VALUES ('h', 'b@x.com', '{"emailLabels":{"additional":{"b@x.com":"personal","gone@x.com":"work"}}}')"#,
            )
            .await;
            apply(
                &runtime,
                Write::EntryLabel {
                    id: "h".into(),
                    channel: Channel::Email,
                    primary: "b@x.com".into(),
                    row: None,
                    label: None,
                    rows: Default::default(),
                },
            )
            .await;
            apply(
                &runtime,
                Write::UpdateHuman {
                    id: "h".into(),
                    field: Field::Email,
                    value: "c@x.com".into(),
                },
            )
            .await;
            for (row, email) in [(1, "b@x.com"), (2, "gone@x.com")] {
                apply(
                    &runtime,
                    Write::Entry {
                        id: "h".into(),
                        channel: Channel::Email,
                        row,
                        value: email.into(),
                        label: None,
                        wanted: Vec::new(),
                        rows: Default::default(),
                    },
                )
                .await;
            }
            assert_eq!(
                sql(
                    &runtime,
                    "SELECT metadata_json AS value FROM humans WHERE id = 'h'"
                )
                .await,
                r#"{"additionalEmails":["b@x.com","gone@x.com"]}"#
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn an_address_added_again_after_an_older_version_removed_it_has_no_label() {
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(
                &runtime,
                r#"INSERT INTO humans (id, email, metadata_json) VALUES ('h', 'a@x.com', '{"emailLabels":{"additional":{"b@x.com":"work","c@x.com":"work"}}}')"#,
            )
            .await;
            apply(
                &runtime,
                Write::Entry {
                    id: "h".into(),
                    channel: Channel::Email,
                    row: 1,
                    value: "b@x.com".into(),
                    label: None,
                    wanted: Vec::new(),
                    rows: Default::default(),
                },
            )
            .await;
            assert_eq!(
                sql(&runtime, "SELECT metadata_json AS value FROM humans").await,
                r#"{"additionalEmails":["b@x.com"]}"#
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_primary_label_left_by_an_older_version_does_not_come_back_when_its_address_does() {
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(
                &runtime,
                r#"INSERT INTO humans (id, email, metadata_json) VALUES ('h', 'b@x.com', '{"emailLabels":{"primary":{"value":"a@x.com","label":"work"}}}')"#,
            )
            .await;
            apply(
                &runtime,
                Write::UpdateHuman {
                    id: "h".into(),
                    field: Field::Email,
                    value: "a@x.com".into(),
                },
            )
            .await;
            assert_eq!(
                sql(&runtime, "SELECT metadata_json AS value FROM humans").await,
                "{}"
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_label_from_the_extra_list_follows_edits_to_the_primary() {
        block_on(async {
            let (_directory, runtime) = start().await;
            for statement in [
                r#"INSERT INTO humans (id, email, phone, metadata_json) VALUES ('a', 'a@x.com', '2065550142', '{"additionalEmails":["b@x.com"],"emailLabels":{"additional":{"b@x.com":"work"}},"additionalPhones":["1"],"phoneLabels":{"additional":{"1":"home"}}}')"#,
                r#"INSERT INTO humans (id, phone, metadata_json) VALUES ('b', '2065550142', '{"phoneLabels":{"primary":{"value":"2065550142","label":"mobile"}}}')"#,
            ] {
                sql(&runtime, statement).await;
            }
            apply(
                &runtime,
                Write::Merge {
                    selected: "a".into(),
                    duplicate: "b".into(),
                },
            )
            .await;
            for (field, value) in [
                (Field::Email, "b@x.com"),
                (Field::Email, "c@x.com"),
                (Field::Phone, "206-555-0142"),
            ] {
                apply(
                    &runtime,
                    Write::UpdateHuman {
                        id: "a".into(),
                        field,
                        value: value.into(),
                    },
                )
                .await;
            }
            assert_eq!(
                sql(&runtime, "SELECT json_extract(metadata_json, '$.emailLabels') || json_extract(metadata_json, '$.phoneLabels') AS value FROM humans WHERE id = 'a'").await,
                r#"{"primary":{"value":"c@x.com","label":"work"}}{"primary":{"value":"206-555-0142","label":"mobile"},"additional":{"1":"home"}}"#
            );

            sql(
                &runtime,
                r#"UPDATE humans SET phone = '1', metadata_json = '{"additionalPhones":["1"],"phoneLabels":{"additional":{"1":"home"}}}' WHERE id = 'a'"#,
            )
            .await;
            apply(
                &runtime,
                Write::UpdateHuman {
                    id: "a".into(),
                    field: Field::Phone,
                    value: "12".into(),
                },
            )
            .await;
            assert_eq!(
                sql(&runtime, "SELECT json_extract(metadata_json, '$.phoneLabels') AS value FROM humans WHERE id = 'a'").await,
                r#"{"additional":{"1":"home"}}"#
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_saved_primary_label_is_not_shown_on_the_address_that_replaced_it() {
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(
                &runtime,
                "INSERT INTO humans (id, email) VALUES ('h', 'a@x.com')",
            )
            .await;
            let rows = Arc::new(Mutex::new(EntryRows::default()));
            let shown = |email: &str| {
                rows.lock()
                    .unwrap()
                    .show_saved(Entries {
                        primary: email.into(),
                        ..Entries::default()
                    })
                    .labels
                    .primary(email)
                    .map(str::to_owned)
            };
            for (email, expected) in [("a@x.com", Some("work")), ("b@x.com", None)] {
                apply(
                    &runtime,
                    Write::EntryLabel {
                        id: "h".into(),
                        channel: Channel::Email,
                        primary: "a@x.com".into(),
                        row: None,
                        label: Some("work".into()),
                        rows: rows.clone(),
                    },
                )
                .await;
                assert_eq!(shown(email).as_deref(), expected);
            }
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn merging_contacts_keeps_every_number_and_its_label() {
        block_on(async {
            let (_directory, runtime) = start().await;
            for statement in [
                r#"INSERT INTO humans (id, email, phone, metadata_json) VALUES ('a', 'a@x.com', '1', '{"additionalPhones":["2"],"phoneLabels":{"additional":{"2":"work"}}}')"#,
                r#"INSERT INTO humans (id, email, phone, metadata_json) VALUES ('b', 'b@x.com', '3', '{"additionalPhones":["2","4"],"emailLabels":{"primary":{"value":"b@x.com","label":"personal"}},"phoneLabels":{"primary":{"value":"3","label":"mobile"},"additional":{"2":"home","4":"home"}}}')"#,
            ] {
                sql(&runtime, statement).await;
            }
            apply(
                &runtime,
                Write::Merge {
                    selected: "a".into(),
                    duplicate: "b".into(),
                },
            )
            .await;
            assert_eq!(
                sql(&runtime, "SELECT phone || ' ' || json_extract(metadata_json, '$.additionalPhones') AS value FROM humans WHERE id = 'a'").await,
                r#"1 ["2","3","4"]"#
            );
            assert_eq!(
                sql(&runtime, "SELECT json_extract(metadata_json, '$.phoneLabels') AS value FROM humans WHERE id = 'a'").await,
                r#"{"additional":{"2":"work","3":"mobile","4":"home"}}"#
            );
            assert_eq!(
                sql(&runtime, "SELECT json_extract(metadata_json, '$.emailLabels') AS value FROM humans WHERE id = 'a'").await,
                r#"{"additional":{"b@x.com":"personal"}}"#
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn an_email_edit_spares_newer_addresses_and_deleted_contacts() {
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(
                &runtime,
                r#"INSERT INTO humans (id, metadata_json) VALUES ('h', '{"additionalEmails":["a@x.com","new@x.com"]}')"#,
            )
            .await;
            let edit = |stored: &[&str], email: &str| {
                submit(
                    &runtime,
                    Write::Entry {
                        id: "h".into(),
                        channel: Channel::Email,
                        row: 1,
                        value: email.into(),
                        label: None,
                        wanted: Vec::new(),
                        rows: Arc::new(Mutex::new(EntryRows::new(
                            stored.iter().map(|email| (1, email.to_string())),
                        ))),
                    },
                )
                .unwrap()
                .receive()
            };
            let stored = || {
                sql(
                    &runtime,
                    "SELECT json_extract(metadata_json, '$.additionalEmails') AS value FROM humans",
                )
            };

            edit(&["a@x.com"], "b@x.com").await.unwrap();
            edit(&["a@x.com"], "").await.unwrap();
            assert_eq!(stored().await, r#"["b@x.com","new@x.com"]"#);
            assert!(matches!(
                edit(&["a@x.com"], "c@x.com").await,
                Err(ServiceError::Conflict)
            ));
            edit(&["b@x.com"], "d@x.com").await.unwrap();
            assert_eq!(stored().await, r#"["d@x.com","new@x.com"]"#);

            apply(&runtime, Write::Delete(Kind::Human, "h".into())).await;
            assert!(matches!(
                edit(&[], "c@x.com").await,
                Err(ServiceError::Conflict)
            ));
            assert_eq!(stored().await, r#"["d@x.com","new@x.com"]"#);
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn queued_email_edits_follow_what_earlier_ones_really_saved() {
        const REFUSE: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF metadata_json ON humans
             BEGIN SELECT RAISE(ABORT, 'refused'); END";
        const DELETED: &str =
            r#"UPDATE humans SET metadata_json = '{"additionalEmails":["b@x.com"]}'"#;
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(&runtime, "INSERT INTO humans (id) VALUES ('h')").await;
            for (before, next, conflicts, kept) in [
                ("SELECT 1", 1, false, r#"["b@x.com","c@x.com"]"#),
                (DELETED, 1, true, r#"["b@x.com"]"#),
                (REFUSE, 1, false, r#"["c@x.com","b@x.com"]"#),
                (REFUSE, 2, true, r#"["a@x.com","b@x.com"]"#),
            ] {
                sql(
                    &runtime,
                    r#"UPDATE humans SET metadata_json = '{"additionalEmails":["a@x.com","b@x.com"]}'"#,
                )
                .await;
                let rows = Arc::new(Mutex::new(EntryRows::new([
                    (1, "a@x.com".into()),
                    (2, "b@x.com".into()),
                ])));
                let edit = |row, email: &str| {
                    submit(
                        &runtime,
                        Write::Entry {
                            id: "h".into(),
                            channel: Channel::Email,
                            row,
                            value: email.into(),
                            label: None,
                            wanted: vec![("b@x.com".into(), None)],
                            rows: rows.clone(),
                        },
                    )
                    .unwrap()
                    .receive()
                };
                sql(&runtime, before).await;
                assert_eq!(edit(1, "b@x.com").await.is_err(), before == REFUSE);
                sql(&runtime, "DROP TRIGGER IF EXISTS refuse").await;
                let result = edit(next, "c@x.com").await;
                assert_eq!(matches!(result, Err(ServiceError::Conflict)), conflicts);
                assert_eq!(
                    sql(
                        &runtime,
                        "SELECT json_extract(metadata_json, '$.additionalEmails') AS value FROM humans"
                    )
                    .await,
                    kept
                );
            }
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn swapping_two_emails_before_the_first_is_saved_keeps_each_rows_label() {
        const LABELLED_ELSEWHERE: &str = r#"UPDATE humans SET metadata_json = json_set(metadata_json, '$.emailLabels.additional."b@x.com"', 'other')"#;
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(&runtime, "INSERT INTO humans (id) VALUES ('h')").await;
            for (first, second, between, saved) in [
                (None, Some("work"), "SELECT 1", r#"{"a@x.com":"work"}"#),
                (Some("work"), None, "SELECT 1", r#"{"b@x.com":"work"}"#),
                (
                    None,
                    Some("work"),
                    LABELLED_ELSEWHERE,
                    r#"{"a@x.com":"work","b@x.com":"other"}"#,
                ),
            ] {
                sql(
                    &runtime,
                    r#"UPDATE humans SET metadata_json = '{"additionalEmails":["a@x.com","b@x.com"]}'"#,
                )
                .await;
                let rows = Arc::new(Mutex::new(EntryRows::new([
                    (1, "a@x.com".into()),
                    (2, "b@x.com".into()),
                ])));
                let label = |row, label: Option<&str>| Write::EntryLabel {
                    id: "h".into(),
                    channel: Channel::Email,
                    primary: String::new(),
                    row: Some(row),
                    label: label.map(str::to_owned),
                    rows: rows.clone(),
                };
                let edit =
                    |row, email: &str, label: Option<&str>, other: Option<&str>| Write::Entry {
                        id: "h".into(),
                        channel: Channel::Email,
                        row,
                        value: email.into(),
                        label: label.map(str::to_owned),
                        wanted: vec![("b@x.com".into(), other.map(str::to_owned))],
                        rows: rows.clone(),
                    };
                apply(&runtime, label(1, first)).await;
                apply(&runtime, label(2, second)).await;
                apply(&runtime, edit(1, "b@x.com", first, second)).await;
                sql(&runtime, between).await;
                apply(&runtime, edit(2, "a@x.com", second, first)).await;
                assert_eq!(
                    sql(
                        &runtime,
                        "SELECT json_extract(metadata_json, '$.emailLabels.additional') AS value FROM humans"
                    )
                    .await,
                    saved
                );
            }
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn only_an_extra_our_own_save_dropped_as_a_duplicate_can_still_be_edited() {
        const PROMOTED: &str = r#"UPDATE humans SET phone = '300', metadata_json = '{"additionalPhones":["200"],"phoneLabels":{"additional":{"200":"mobile"}}}'"#;
        const REMOVED: &str = r#"UPDATE humans SET metadata_json = json_set(metadata_json, '$.additionalPhones', json('["200"]'))"#;
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(&runtime, "INSERT INTO humans (id) VALUES ('h')").await;
            for (main, elsewhere, edits, accepted, saved) in [
                (
                    "UPDATE humans SET phone = '300'",
                    "SELECT 1",
                    &[(1, "300"), (2, "200")][..],
                    true,
                    r#"300 ["200"] {"200":"home","300":"home"}"#,
                ),
                (
                    "UPDATE humans SET phone = '100'",
                    PROMOTED,
                    &[(2, "100")],
                    false,
                    r#"300 ["200"] {"200":"mobile"}"#,
                ),
                (
                    "UPDATE humans SET phone = '300'",
                    REMOVED,
                    &[(1, "300"), (2, "200")],
                    false,
                    r#"300 [] {"300":"home"}"#,
                ),
            ] {
                sql(&runtime, main).await;
                sql(
                    &runtime,
                    r#"UPDATE humans SET metadata_json = '{"additionalPhones":["200","300"],"phoneLabels":{"additional":{"200":"mobile","300":"home"}}}'"#,
                )
                .await;
                let rows = Arc::new(Mutex::new(EntryRows::new([
                    (1, "200".into()),
                    (2, "300".into()),
                ])));
                sql(&runtime, elsewhere).await;
                let mut last = Ok(());
                for (row, value) in edits {
                    last = submit(
                        &runtime,
                        Write::Entry {
                            id: "h".into(),
                            channel: Channel::Phone,
                            row: *row,
                            value: (*value).into(),
                            label: Some(if *row == 1 { "mobile" } else { "home" }.into()),
                            wanted: vec![("300".into(), Some("home".into()))],
                            rows: rows.clone(),
                        },
                    )
                    .unwrap()
                    .receive()
                    .await;
                }
                assert_eq!(last.is_ok(), accepted);
                assert_eq!(
                    sql(
                        &runtime,
                        "SELECT phone || ' ' || COALESCE(json_extract(metadata_json, '$.additionalPhones'), '[]') || ' ' || json_extract(metadata_json, '$.phoneLabels.additional') AS value FROM humans"
                    )
                    .await,
                    saved
                );
            }
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_row_saved_again_after_a_refusal_leaves_a_value_added_meanwhile_alone() {
        block_on(async {
            let (_directory, runtime) = start().await;
            for (channel, contact) in [
                (
                    Channel::Email,
                    r#"INSERT INTO humans (id, email, metadata_json) VALUES ('h', 'main', '{"additionalEmails":["work","plain"],"emailLabels":{"additional":{"work":"work"}}}')"#,
                ),
                (
                    Channel::Phone,
                    r#"INSERT INTO humans (id, phone, metadata_json) VALUES ('h', 'main', '{"additionalPhones":["work","plain"],"phoneLabels":{"additional":{"work":"work"}}}')"#,
                ),
            ] {
                for (removed, values, accepted, additional, labels) in [
                    (
                        None,
                        &["work"][..],
                        true,
                        r#"["work","plain"]"#,
                        r#"{"work":"work"}"#,
                    ),
                    (
                        None,
                        &["plain"],
                        true,
                        r#"["work","plain"]"#,
                        r#"{"work":"work"}"#,
                    ),
                    (
                        None,
                        &["main"],
                        true,
                        r#"["work","plain"]"#,
                        r#"{"work":"work"}"#,
                    ),
                    (
                        None,
                        &["work", "new"],
                        true,
                        r#"["work","plain","new"]"#,
                        r#"{"new":"personal","work":"work"}"#,
                    ),
                    (
                        Some((1, "gone".into())),
                        &["work", "new"],
                        false,
                        r#"["work","plain"]"#,
                        r#"{"work":"work"}"#,
                    ),
                ] {
                    sql(&runtime, "DELETE FROM humans").await;
                    sql(&runtime, contact).await;
                    let rows = Arc::new(Mutex::new(EntryRows::new(removed)));
                    let mut last = Ok(());
                    for value in values {
                        last = submit(
                            &runtime,
                            Write::Entry {
                                id: "h".into(),
                                channel,
                                row: 1,
                                value: (*value).into(),
                                label: Some("personal".into()),
                                wanted: Vec::new(),
                                rows: rows.clone(),
                            },
                        )
                        .unwrap()
                        .receive()
                        .await;
                    }
                    assert_eq!(last.is_ok(), accepted);
                    assert_eq!(
                        sql(
                            &runtime,
                            "SELECT COALESCE(json_extract(metadata_json, '$.additionalEmails'), json_extract(metadata_json, '$.additionalPhones')) || COALESCE(json_extract(metadata_json, '$.emailLabels'), json_extract(metadata_json, '$.phoneLabels')) AS value FROM humans"
                        )
                        .await,
                        format!(r#"{additional}{{"additional":{labels}}}"#)
                    );
                }
            }
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn an_email_change_that_never_committed_is_not_recorded_later() {
        block_on(async {
            let (_directory, runtime) = start().await;
            for statement in [
                r#"INSERT INTO humans (id, metadata_json) VALUES ('h', '{"additionalEmails":["a@x.com","b@x.com"]}')"#,
                "CREATE TABLE parents (id INTEGER PRIMARY KEY)",
                "CREATE TABLE children (parent INTEGER REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED)",
                "CREATE TRIGGER orphan AFTER UPDATE OF metadata_json ON humans BEGIN INSERT INTO children VALUES (1); END",
            ] {
                sql(&runtime, statement).await;
            }
            let rows = Arc::new(Mutex::new(EntryRows::new([
                (1, "a@x.com".into()),
                (2, "b@x.com".into()),
            ])));
            let edit = |row, email: &str| {
                submit(
                    &runtime,
                    Write::Entry {
                        id: "h".into(),
                        channel: Channel::Email,
                        row,
                        value: email.into(),
                        label: None,
                        wanted: Vec::new(),
                        rows: rows.clone(),
                    },
                )
                .unwrap()
                .receive()
            };
            assert!(edit(1, "c@x.com").await.is_err());
            sql(&runtime, "DROP TRIGGER orphan").await;
            sql(&runtime, "UPDATE humans SET deleted_at = 'now'").await;
            edit(2, "").await.unwrap();
            sql(&runtime, "UPDATE humans SET deleted_at = NULL").await;
            edit(1, "d@x.com").await.unwrap();
            assert_eq!(
                sql(
                    &runtime,
                    "SELECT json_extract(metadata_json, '$.additionalEmails') AS value FROM humans"
                )
                .await,
                r#"["d@x.com","b@x.com"]"#
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn merging_into_someone_else_keeps_yourself_and_moves_their_notes() {
        block_on(async {
            let (_directory, runtime) = start().await;
            runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        "INSERT INTO humans (id, owner_user_id, name, email, phone, memo) VALUES
                           ('me', 'me', 'Me', 'me@x.com', '', 'Mine'),
                           ('dup', 'me', 'Me too', 'alt@x.com', '123', 'Theirs');
                         INSERT INTO sessions (id) VALUES ('s1'), ('s2');
                         INSERT INTO session_participants (id, session_id, human_id) VALUES
                           ('p1', 's1', 'dup'), ('p2', 's1', 'me'), ('p3', 's2', 'dup');",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
                    .map(|_| ())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            apply(
                &runtime,
                Write::Merge {
                    selected: "dup".into(),
                    duplicate: "me".into(),
                },
            )
            .await;
            assert_eq!(
                sql(
                    &runtime,
                    "SELECT group_concat(id) AS value FROM humans WHERE deleted_at IS NULL"
                )
                .await,
                "me"
            );
            assert_eq!(
                sql(&runtime, "SELECT phone || '|' || memo || '|' || json_extract(metadata_json, '$.additionalEmails') AS value FROM humans WHERE id = 'me'").await,
                r#"123|Mine, Theirs|["alt@x.com"]"#
            );
            assert_eq!(
                sql(&runtime, "SELECT group_concat(session_id) AS value FROM (SELECT session_id FROM session_participants WHERE human_id = 'me' AND deleted_at IS NULL ORDER BY session_id)").await,
                "s1,s2"
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn merging_a_named_speaker_moves_their_turns_without_touching_a_namesake() {
        block_on(async {
            let (_directory, runtime) = start().await;
            sql(
                &runtime,
                "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
            )
            .await;
            sql(
                &runtime,
                "INSERT INTO humans (id, name) VALUES
                    ('kept', 'Ana Lima'), ('duplicate', 'Ana Lima'), ('namesake', 'Ana Lima')",
            )
            .await;
            sql(
                &runtime,
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json, speaker_hints_json)
                VALUES ('t', 's', 0, 1000,
                    '[{"id":"w1","text":"One","start_ms":0,"end_ms":100,"channel":1},
                      {"id":"w2","text":"Two","start_ms":200,"end_ms":300,"channel":1},
                      {"id":"w3","text":"Three","start_ms":400,"end_ms":500,"channel":1}]',
                    '[{"id":"p1","word_id":"w1","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":0}"},
                      {"id":"p2","word_id":"w2","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":1}"},
                      {"id":"p3","word_id":"w3","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":2}"},
                      {"id":"a1","word_id":"w1","type":"user_speaker_assignment","value":"{\"human_id\":\"duplicate\",\"scope\":\"speaker\",\"channel\":1,\"speaker_index\":0}"},
                      {"id":"a2","word_id":"w2","type":"automatic_speaker_assignment","value":{"human_id":"duplicate","scope":"speaker","channel":1,"speaker_index":1}},
                      {"id":"a3","word_id":"w3","type":"user_speaker_assignment","value":"{\"human_id\":\"namesake\",\"scope\":\"speaker\",\"channel\":1,\"speaker_index\":2}"}]')"#,
            )
            .await;

            apply(
                &runtime,
                Write::Merge {
                    selected: "kept".into(),
                    duplicate: "duplicate".into(),
                },
            )
            .await;
            apply(
                &runtime,
                Write::UpdateHuman {
                    id: "kept".into(),
                    field: Field::Name,
                    value: "Ana Moreno".into(),
                },
            )
            .await;

            let loaded = TranscriptStore(runtime.clone())
                .load(SessionId("s".into()), CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap();
            let words: Vec<_> = loaded
                .segments
                .iter()
                .flat_map(|segment| {
                    segment
                        .words
                        .iter()
                        .map(|word| (word.text.trim(), segment.speaker_label.as_str()))
                })
                .collect();
            assert_eq!(
                words,
                [
                    ("One", "Ana Moreno"),
                    ("Two", "Ana Moreno"),
                    ("Three", "Ana Lima")
                ]
            );

            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn pins_toggle_across_both_tables_and_reorder_by_position() {
        block_on(async {
            let (_directory, runtime) = start().await;
            runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        "INSERT INTO humans (id, name) VALUES ('h', 'H');
                         INSERT INTO organizations (id, name, pinned, pin_order) VALUES ('o', 'O', 1, 4);",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
                    .map(|_| ())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            apply(&runtime, Write::TogglePin(Kind::Human, "h".into())).await;
            assert_eq!(
                sql(
                    &runtime,
                    "SELECT pinned || ':' || pin_order AS value FROM humans"
                )
                .await,
                "1:5"
            );
            apply(
                &runtime,
                Write::Reorder(vec![
                    (Kind::Human, "h".into()),
                    (Kind::Organization, "o".into()),
                ]),
            )
            .await;
            assert_eq!(
                sql(&runtime, "SELECT (SELECT pin_order FROM humans) || (SELECT pin_order FROM organizations) AS value").await,
                "01"
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn setting_switching_clearing_deleting_and_merging_self_human_keeps_setting_consistent() {
        block_on(async {
            let (_directory, runtime) = start().await;
            runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        "INSERT INTO humans (id, owner_user_id, name) VALUES
                           ('a', 'owner', 'Alice'),
                           ('b', 'owner', 'Bob'),
                           ('c', 'owner', 'Carol');",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
                    .map(|_| ())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();

            let self_setting = || {
                sql(
                    &runtime,
                    "SELECT value_json AS value FROM app_settings WHERE id = 'self_human_id'",
                )
            };

            apply(&runtime, Write::SetSelfHuman(Some("a".into()))).await;
            assert_eq!(self_setting().await, r#""a""#);

            apply(&runtime, Write::SetSelfHuman(Some("b".into()))).await;
            assert_eq!(self_setting().await, r#""b""#);

            apply(&runtime, Write::SetSelfHuman(None)).await;
            assert_eq!(self_setting().await, Value::Null);

            apply(&runtime, Write::SetSelfHuman(Some("a".into()))).await;
            apply(&runtime, Write::Delete(Kind::Human, "a".into())).await;
            assert_eq!(self_setting().await, Value::Null);

            runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        "INSERT INTO sessions (id, metadata_json) VALUES ('s-meta', '{\"self_human_id\":\"b\"}');
                         INSERT INTO transcripts (id, session_id, metadata_json) VALUES ('t-meta', 's-meta', '{\"self_human_id\":\"b\"}');",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
                    .map(|_| ())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            apply(&runtime, Write::SetSelfHuman(Some("b".into()))).await;
            apply(
                &runtime,
                Write::Merge {
                    selected: "c".into(),
                    duplicate: "b".into(),
                },
            )
            .await;
            assert_eq!(self_setting().await, r#""c""#);
            assert_eq!(
                sql(
                    &runtime,
                    "SELECT json_extract(metadata_json, '$.self_human_id') AS value FROM transcripts WHERE id = 't-meta'",
                )
                .await,
                "c"
            );
            assert_eq!(
                sql(
                    &runtime,
                    "SELECT json_extract(metadata_json, '$.self_human_id') AS value FROM sessions WHERE id = 's-meta'",
                )
                .await,
                "c"
            );

            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn marking_this_is_me_binds_the_owner_until_the_mark_changes() {
        block_on(async {
            let (_directory, runtime) = start().await;
            runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        "INSERT INTO humans (id, name) VALUES ('a', 'Alice'), ('b', 'Bob');",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
                    .map(|_| ())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            let binding = || {
                sql(
                    &runtime,
                    "SELECT value_json AS value FROM app_settings WHERE id = 'self_human_owner'",
                )
            };
            let mark = |id: &str| Write::MarkSelfHuman {
                id: id.into(),
                owner: "account".into(),
            };

            apply(&runtime, mark("a")).await;
            assert_eq!(binding().await, r#"{"owner":"account","human":"a"}"#);

            apply(&runtime, Write::SetSelfHuman(Some("b".into()))).await;
            assert_eq!(binding().await, Value::Null);

            apply(&runtime, mark("b")).await;
            apply(&runtime, Write::SetSelfHuman(None)).await;
            assert_eq!(binding().await, Value::Null);

            apply(&runtime, mark("a")).await;
            apply(&runtime, Write::Delete(Kind::Human, "a".into())).await;
            assert_eq!(binding().await, Value::Null);

            runtime.shutdown().await.unwrap();
        });
    }
}

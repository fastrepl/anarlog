use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use desktop_runtime::{Reply, Result, RuntimeHandle, ServiceError};
use serde_json::Value;
use sqlx::{SqliteConnection, SqlitePool};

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
    AdditionalEmail {
        id: String,
        row: u64,
        email: String,
        wanted: Vec<String>,
        rows: Arc<Mutex<EmailRows>>,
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
        Write::AdditionalEmail { rows, .. } => Some(rows.clone()),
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
            db::update_contact_fields(
                conn,
                "humans",
                &[(field.assignment(), value.clone())],
                now,
                &id,
            )
            .await
            .map_err(failure)?;
            if field == Field::Email {
                let stored = stored_additional_emails(conn, &id).await?;
                let normalized = db::normalize_additional_emails(&value, stored.iter().cloned());
                if normalized != stored {
                    save_additional_emails(conn, &id, &normalized, now).await?;
                }
            }
        }
        Write::AdditionalEmail {
            id,
            row,
            email,
            wanted,
            rows,
        } => {
            rows.lock().unwrap().saving = None;
            let primary: Option<String> =
                sqlx::query_scalar("SELECT email FROM humans WHERE id = ? AND deleted_at IS NULL")
                    .bind(&id)
                    .fetch_optional(&mut *conn)
                    .await
                    .map_err(failure)?;
            let Some(primary) = primary else {
                return if email.is_empty() {
                    Ok(())
                } else {
                    Err(ServiceError::Conflict)
                };
            };
            let stored = stored_additional_emails(conn, &id).await?;
            let emails =
                rows.lock()
                    .unwrap()
                    .edit(&primary, stored.clone(), row, &wanted, &email)?;
            if emails != stored {
                save_additional_emails(conn, &id, &emails, now).await?;
            }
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

#[derive(Debug, Default)]
pub struct EmailRows {
    stored: HashMap<u64, String>,
    saving: Option<(HashMap<u64, String>, EmailChange)>,
    saved: Vec<EmailChange>,
}

type EmailChange = (Option<String>, String);

impl EmailRows {
    pub fn new(rows: impl IntoIterator<Item = (u64, String)>) -> Self {
        Self {
            stored: rows.into_iter().collect(),
            ..Self::default()
        }
    }

    pub fn forget(&mut self, row: u64) {
        self.stored.remove(&row);
    }

    pub fn show_saved(&mut self, primary: &str, emails: Vec<String>) -> Vec<String> {
        self.saved.drain(..).fold(emails, |emails, change| {
            change_email(primary, emails, &change)
        })
    }

    fn edit(
        &mut self,
        primary: &str,
        emails: Vec<String>,
        row: u64,
        wanted: &[String],
        email: &str,
    ) -> Result<Vec<String>> {
        for address in self.stored.values_mut() {
            if !emails.contains(address) {
                address.clear();
            }
        }
        let held = |address: &str| {
            self.stored
                .iter()
                .any(|(other, stored)| *other != row && same_email(stored, address))
        };
        let replaced = match self.stored.get(&row) {
            Some(address) if address.is_empty() => {
                if !email.is_empty() && !emails.iter().any(|stored| stored == email) {
                    return Err(ServiceError::Conflict);
                }
                if !email.is_empty() && !held(email) {
                    self.stored.insert(row, email.to_owned());
                }
                return Ok(emails);
            }
            Some(address) if held(address) => None,
            Some(address) if wanted.iter().any(|wanted| same_email(wanted, address)) => {
                if !email.is_empty() {
                    return Err(ServiceError::Conflict);
                }
                self.stored.remove(&row);
                return Ok(emails);
            }
            address => address.cloned(),
        };
        let change = (replaced, email.to_owned());
        let emails = change_email(primary, emails, &change);
        let mut rows = self.stored.clone();
        match emails.iter().find(|stored| same_email(stored, email)) {
            Some(stored) => {
                rows.insert(row, stored.clone());
                for address in rows
                    .values_mut()
                    .filter(|address| same_email(address, stored))
                {
                    address.clone_from(stored);
                }
            }
            None => {
                rows.remove(&row);
            }
        }
        self.saving = Some((rows, change));
        Ok(emails)
    }

    fn committed(&mut self) {
        if let Some((rows, change)) = self.saving.take() {
            self.stored = rows;
            self.saved.push(change);
        }
    }
}

fn same_email(left: &str, right: &str) -> bool {
    left.to_lowercase() == right.to_lowercase()
}

fn change_email(
    primary: &str,
    mut emails: Vec<String>,
    (replaced, email): &EmailChange,
) -> Vec<String> {
    match emails
        .iter()
        .position(|stored| Some(stored) == replaced.as_ref())
    {
        Some(index) => emails[index].clone_from(email),
        None => emails.push(email.clone()),
    }
    anlg_db_app::normalize_additional_emails(primary, emails)
}

async fn stored_additional_emails(conn: &mut SqliteConnection, id: &str) -> Result<Vec<String>> {
    let metadata: Option<String> =
        sqlx::query_scalar("SELECT metadata_json FROM humans WHERE id = ? AND deleted_at IS NULL")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(failure)?;
    Ok(anlg_db_app::human_additional_emails_from_metadata(
        metadata.as_deref().unwrap_or("{}"),
    ))
}

async fn save_additional_emails(
    conn: &mut SqliteConnection,
    id: &str,
    emails: &[String],
    now: &str,
) -> Result<()> {
    let json = (!emails.is_empty())
        .then(|| serde_json::to_string(emails))
        .transpose()
        .map_err(failure)?;
    anlg_db_app::update_human_additional_emails(conn, json.as_deref(), now, id)
        .await
        .map_err(failure)?;
    Ok(())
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
    let mut emails = db::human_additional_emails_from_metadata(&primary.metadata_json);
    let email = if primary.email.trim().is_empty() {
        other.email.clone()
    } else {
        emails.push(other.email.clone());
        primary.email.clone()
    };
    emails.extend(db::human_additional_emails_from_metadata(
        &other.metadata_json,
    ));
    let emails = db::normalize_additional_emails(&email, emails);
    let emails = (!emails.is_empty())
        .then(|| serde_json::to_string(&emails))
        .transpose()
        .map_err(failure)?;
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
        &merge_text(&primary.phone, &other.phone),
        &merge_text(&primary.memo, &other.memo),
        organization,
        &email,
        emails.as_deref(),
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
                    Write::AdditionalEmail {
                        id: "h".into(),
                        row: 1,
                        email: email.into(),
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
                    Write::AdditionalEmail {
                        id: "h".into(),
                        row: 1,
                        email: email.into(),
                        wanted: Vec::new(),
                        rows: Arc::new(Mutex::new(EmailRows::new(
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
                let rows = Arc::new(Mutex::new(EmailRows::new([
                    (1, "a@x.com".into()),
                    (2, "b@x.com".into()),
                ])));
                let edit = |row, email: &str| {
                    submit(
                        &runtime,
                        Write::AdditionalEmail {
                            id: "h".into(),
                            row,
                            email: email.into(),
                            wanted: vec!["b@x.com".into()],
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
            let rows = Arc::new(Mutex::new(EmailRows::new([
                (1, "a@x.com".into()),
                (2, "b@x.com".into()),
            ])));
            let edit = |row, email: &str| {
                submit(
                    &runtime,
                    Write::AdditionalEmail {
                        id: "h".into(),
                        row,
                        email: email.into(),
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

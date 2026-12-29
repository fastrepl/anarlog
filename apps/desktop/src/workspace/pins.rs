use std::sync::Arc;

use anlg_desktop_identity::store_json::StoreJson;
use desktop_runtime::{Reply, RuntimeHandle, ServiceError, SessionId};
use serde_json::{Value, json};

use crate::shipping_store::{DESKTOP, PINNED_TABS};

use super::navigation::Route;

const SETTINGS_KEY: &str = "gpui_pinned_tabs";
const MAX_BYTES: usize = 64 * 1024;
const UNREADABLE: &str =
    "Couldn't load your pinned tabs. The saved list can't be read, so it was left unchanged.";

#[derive(Clone)]
pub struct Revision(Option<String>);

impl Revision {
    pub fn holds(&self, routes: &[Route]) -> bool {
        match &self.0 {
            Some(raw) => decode(raw).is_ok_and(|stored| stored == routes),
            None => routes.is_empty(),
        }
    }
}

pub fn load(
    runtime: &RuntimeHandle,
    shipping: Option<Arc<StoreJson>>,
) -> desktop_runtime::Result<Reply<(Revision, Vec<Route>)>> {
    runtime.submit(|services| async move {
        let raw = match shipping {
            Some(store) => crate::shipping_store::read(store, DESKTOP, PINNED_TABS).await?
                .map(|value| value.as_str().filter(|raw| raw.len() <= MAX_BYTES).map(str::to_owned)
                    .ok_or_else(|| ServiceError::Unsupported(UNREADABLE.into())))
                .transpose()?,
            None => {
                let rows = services.executor.execute(
                    "SELECT CASE WHEN length(CAST(value_json AS BLOB)) <= ? THEN value_json END AS value_json FROM app_settings WHERE id = ?".into(),
                    vec![json!(MAX_BYTES), json!(SETTINGS_KEY)],
                ).await.map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                rows.first().map(|row| row["value_json"].as_str().map(str::to_owned)
                    .ok_or_else(|| ServiceError::Unsupported(UNREADABLE.into()))).transpose()?
            }
        };
        let routes = raw.as_deref().map(decode).transpose()
            .map_err(|_| ServiceError::Unsupported(UNREADABLE.into()))?.unwrap_or_default();
        Ok((Revision(raw), routes))
    })
}

pub fn save(
    runtime: &RuntimeHandle,
    shipping: Option<Arc<StoreJson>>,
    base: Revision,
    routes: Arc<[Route]>,
) -> desktop_runtime::Result<Reply<Revision>> {
    runtime.submit(move |services| async move {
        let raw = encode(&routes).map_err(|error| ServiceError::Failed(error.to_string().into()))?;
        if raw.len() > MAX_BYTES {
            return Err(ServiceError::Unsupported("Pinned tabs exceed the 64 KiB limit.".into()));
        }
        let saved = match shipping {
            Some(store) => {
                let (expected, value) = (base.0.map(Value::String), Value::String(raw.clone()));
                tokio::task::spawn_blocking(move || store.compare_and_set(DESKTOP, PINNED_TABS, expected.as_ref(), value))
                    .await.map_err(|error| ServiceError::Failed(error.to_string().into()))?
                    .map_err(|error| ServiceError::Failed(format!("store.json: {error}").into()))?
            }
            None => !services.executor.execute(
                "INSERT INTO app_settings (id, value_json, updated_at) SELECT ?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE (SELECT value_json FROM app_settings WHERE id = ?1) IS ?3 ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at RETURNING id".into(),
                vec![json!(SETTINGS_KEY), json!(raw), json!(base.0)],
            ).await.map_err(|error| ServiceError::Failed(error.to_string().into()))?.is_empty(),
        };
        if !saved { return Err(ServiceError::Conflict); }
        Ok(Revision(Some(raw)))
    })
}

pub fn load_error(error: &ServiceError, cx: &gpui::App) -> (String, &'static str) {
    let unreadable = match error {
        ServiceError::Unsupported(_) => true,
        ServiceError::Failed(message) => {
            message.starts_with("store.json: ")
                && message
                    .trim_end_matches(|digit: char| digit.is_ascii_digit())
                    .ends_with(" column ")
        }
        _ => false,
    };
    if unreadable {
        crate::i18n::tf_resolved(UNREADABLE, &[], cx)
    } else {
        crate::i18n::with_reason(
            error,
            "Couldn't load your pinned tabs. Restart Anarlog to try again.",
            cx,
        )
    }
}

pub fn save_error(error: &ServiceError, cx: &gpui::App) -> (String, &'static str) {
    match error {
        ServiceError::Conflict => crate::i18n::service_error(error, cx),
        ServiceError::Unsupported(reason) => crate::i18n::message_resolved(reason, cx),
        ServiceError::Failed(message) => {
            let cause = message
                .split_once(" at path ")
                .map_or(message.as_ref(), |(cause, _)| cause);
            crate::i18n::action_error(&ServiceError::Failed(cause.into()), cx)
        }
        _ => crate::i18n::action_error(error, cx),
    }
}

pub fn decode(raw: &str) -> Result<Vec<Route>, serde_json::Error> {
    let rows: Vec<Value> = serde_json::from_str(raw)?;
    let mut routes = Vec::new();
    for row in rows {
        let id = row["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(Arc::<str>::from);
        let route = match row["type"].as_str() {
            Some("sessions") => id.map(|id| Route::Session(SessionId(id))),
            Some("humans") => id.map(Route::Human),
            Some("organizations") => id.map(Route::Organization),
            Some("edit") => id.map(Route::Edit),
            Some("contacts") => Some(Route::Contacts),
            Some("templates") => Some(Route::Templates),
            Some("automations") => Some(Route::Automations),
            Some("folders") => Some(Route::Folders),
            Some("folder") => id.map(Route::Folder),
            Some("calendar") => Some(Route::Calendar),
            Some("changelog") => Some(Route::Changelog),
            Some("onboarding") => Some(Route::Onboarding),
            Some("settings") => Some(Route::settings(
                row["state"]["tab"].as_str().unwrap_or("app"),
            )),
            Some("ai") => Some(Route::settings(
                row["state"]["tab"].as_str().unwrap_or("transcription"),
            )),
            _ => None,
        };
        if let Some(route) = route
            && route.persistent_pin()
            && !routes
                .iter()
                .any(|existing: &Route| existing.same_resource(&route))
        {
            routes.push(route);
        }
    }
    Ok(routes)
}

pub fn encode(routes: &[Route]) -> Result<String, serde_json::Error> {
    let rows = routes
        .iter()
        .filter(|route| route.persistent_pin())
        .map(|route| {
            let (kind, id) = match route {
                Route::Session(SessionId(id)) => ("sessions", Some(id)),
                Route::Human(id) => ("humans", Some(id)),
                Route::Organization(id) => ("organizations", Some(id)),
                Route::Edit(id) => ("edit", Some(id)),
                Route::Contacts => ("contacts", None),
                Route::Templates => ("templates", None),
                Route::Automations => ("automations", None),
                Route::Folders => ("folders", None),
                Route::Folder(id) => ("folder", Some(id)),
                Route::Calendar => ("calendar", None),
                Route::Changelog => ("changelog", None),
                Route::Settings(_) => ("settings", None),
                Route::Onboarding => ("onboarding", None),
                _ => unreachable!("persistent_pin allowlist"),
            };
            let mut value = json!({"type":kind,"pinned":true});
            if let Some(id) = id {
                value["id"] = json!(id);
            }
            if let Route::Settings(section) = route {
                value["state"] = json!({"tab":section});
            }
            value
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_pins_keep_stable_ids_across_renames() {
        let routes = vec![Route::Folder("folder-id".into()), Route::Folders];
        assert_eq!(decode(&encode(&routes).unwrap()).unwrap(), routes);
    }

    #[test]
    fn shipping_pin_allowlist_redirects_and_session_ids_roundtrip() {
        let routes = decode(r#"[{"type":"sessions","id":"note"},{"type":"settings","state":{"tab":"audio"}},
            {"type":"contacts"},{"type":"shared_sessions","id":"share"},{"type":"shared_note_preview","id":"preview"},
            {"type":"empty"},{"type":"daily_summary","id":"daily"},{"type":"task","id":"task"}]"#).unwrap();
        assert_eq!(
            routes,
            vec![
                Route::Session(SessionId("note".into())),
                Route::settings("meetings"),
                Route::Contacts
            ]
        );
        assert_eq!(decode(&encode(&routes).unwrap()).unwrap(), routes);
        assert!(!encode(&routes).unwrap().contains("slot"));
    }

    #[test]
    fn malformed_pin_data_is_an_error_instead_of_an_empty_success() {
        assert!(decode("{broken").is_err());
        assert!(decode("{}").is_err());
        assert_eq!(
            decode(r#"[{"type":"ai"},{"type":"settings"}]"#).unwrap(),
            vec![Route::settings("transcription")]
        );
    }
}

use anlg_api_nango::NangoIntegrationId;
use anlg_nango::{OwnedNangoHttpClient, OwnedNangoProxy};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::contacts::{
    CrmContact, CrmContactContext, CrmContactQuery, CrmDeal, CrmLoggedNote, CrmNote, CrmNoteInput,
    NameWritebackCollector, WritebackMatchError, contact_matches, is_email_query,
    normalized_name_query, resolve_writeback_contact,
};
use crate::error::{CrmError, Result};

use super::{
    CrmProvider, MAX_WRITEBACK_PAGES, WRITEBACK_PAGE_SIZE, format_note_text, keep_optional_result,
    map_writeback_error, send_json, strip_html_tags, truncate_chars,
};

pub const PROVIDER: CrmProvider = CrmProvider {
    id: "pipedrive",
    name: "Pipedrive",
    nango_integration_id: anlg_api_nango::Pipedrive::ID,
    search,
    context,
    log_note,
};

async fn search_items(
    proxy: &OwnedNangoProxy,
    query: &CrmContactQuery,
    limit: usize,
) -> Result<Vec<(CrmContact, Option<i64>)>> {
    let (term, fields) = if let Some(email) = &query.email {
        (email.clone(), "&fields=name,email&exact_match=true")
    } else if let Some(name) = &query.name {
        (name.clone(), "")
    } else {
        return Ok(Vec::new());
    };

    let path = format!(
        "/v1/persons/search?term={}{}&limit={}",
        urlencoding::encode(&term),
        fields,
        limit.min(500),
    );
    let builder = proxy
        .get(path)
        .map_err(|e| CrmError::Provider(e.to_string()))?;
    let body = send_json(builder).await?;

    Ok(body["data"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hit| hit.get("item"))
        .map(|item| {
            let org_id = item
                .get("organization")
                .and_then(|org| org.get("id"))
                .and_then(Value::as_i64);
            (contact_from_item(item, query.email.as_deref()), org_id)
        })
        .collect())
}

fn search(
    http: OwnedNangoHttpClient,
    query: CrmContactQuery,
    limit: usize,
) -> BoxFuture<'static, Result<Vec<CrmContact>>> {
    Box::pin(async move {
        let proxy = http.into_proxy();
        let items = search_items(&proxy, &query, limit).await?;
        Ok(items.into_iter().map(|(contact, _)| contact).collect())
    })
}

async fn fetch_deals(
    proxy: &OwnedNangoProxy,
    person_id: &str,
    status: Option<&str>,
    limit: usize,
) -> Result<Vec<CrmDeal>> {
    let mut path = format!(
        "/v1/persons/{}/deals?limit={}",
        urlencoding::encode(person_id),
        limit.clamp(1, 20)
    );
    if let Some(status) = status {
        path.push_str(&format!("&status={}", urlencoding::encode(status)));
    }
    let builder = proxy
        .get(path)
        .map_err(|e| CrmError::Provider(e.to_string()))?;
    let body = send_json(builder).await?;
    Ok(body["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|deal| CrmDeal {
            id: deal
                .get("id")
                .and_then(Value::as_i64)
                .map(|id| id.to_string()),
            name: text(deal, "title"),
            stage: text(deal, "status"),
            amount: text(deal, "formatted_value").or_else(|| {
                deal.get("value")
                    .and_then(|v| v.as_f64().map(|n| format!("{n:.0}")))
            }),
            close_date: text(deal, "expected_close_date"),
            url: None,
        })
        .collect())
}

async fn fetch_notes(
    proxy: &OwnedNangoProxy,
    person_id: &str,
    limit: usize,
) -> Result<Vec<CrmNote>> {
    let builder = proxy
        .get(format!(
            "/v1/notes?person_id={}&limit={}&sort=add_time%20DESC",
            urlencoding::encode(person_id),
            limit.clamp(1, 20)
        ))
        .map_err(|e| CrmError::Provider(e.to_string()))?;
    let body = send_json(builder).await?;
    Ok(body["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|note| {
            let raw = text(note, "content")?;
            let clean = strip_html_tags(&raw);
            if clean.is_empty() {
                return None;
            }
            Some(CrmNote {
                id: note
                    .get("id")
                    .and_then(Value::as_i64)
                    .map(|id| id.to_string()),
                title: None,
                body: truncate_chars(&clean, 1000),
                created_at: text(note, "add_time"),
            })
        })
        .collect())
}

fn context(
    http: OwnedNangoHttpClient,
    query: CrmContactQuery,
    limit: usize,
) -> BoxFuture<'static, Result<CrmContactContext>> {
    Box::pin(async move {
        let proxy = http.into_proxy();
        let items = search_items(&proxy, &query, limit.clamp(5, 25)).await?;
        let contact = items
            .into_iter()
            .map(|(contact, _)| contact)
            .find(|contact| contact_matches(contact, &query));
        let Some(ref person_id) = contact.as_ref().and_then(|c| c.id.clone()) else {
            return Ok(CrmContactContext {
                contact,
                deals: Vec::new(),
                notes: Vec::new(),
            });
        };
        let deals = keep_optional_result(fetch_deals(&proxy, person_id, None, limit).await)?;
        let notes = keep_optional_result(fetch_notes(&proxy, person_id, limit).await)?;
        Ok(CrmContactContext {
            contact,
            deals,
            notes,
        })
    })
}

async fn resolve_name_writeback(
    proxy: &OwnedNangoProxy,
    query: &CrmContactQuery,
) -> Result<(CrmContact, Option<i64>)> {
    let Some(mut collector) = NameWritebackCollector::new(query) else {
        return Err(map_writeback_error(
            "Pipedrive",
            WritebackMatchError::NotFound,
        ));
    };
    let Some(term) = normalized_name_query(query) else {
        return Err(map_writeback_error(
            "Pipedrive",
            WritebackMatchError::NotFound,
        ));
    };

    let mut start = 0usize;
    let mut has_more = false;
    for _ in 0..MAX_WRITEBACK_PAGES {
        let path = if start == 0 {
            format!(
                "/v1/persons/search?term={}&fields=name&limit={}",
                urlencoding::encode(&term),
                WRITEBACK_PAGE_SIZE,
            )
        } else {
            format!(
                "/v1/persons/search?term={}&fields=name&limit={}&start={}",
                urlencoding::encode(&term),
                WRITEBACK_PAGE_SIZE,
                start,
            )
        };
        let builder = proxy
            .get(path)
            .map_err(|e| CrmError::Provider(e.to_string()))?;
        let body = send_json(builder).await?;
        let raw_items = body
            .pointer("/data/items")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                CrmError::Provider("Pipedrive search response missing data.items array".to_string())
            })?;
        let raw_len = raw_items.len();
        let items: Vec<(CrmContact, Option<i64>)> = raw_items
            .iter()
            .filter_map(|hit| hit.get("item"))
            .map(|item| {
                let org_id = item
                    .get("organization")
                    .and_then(|org| org.get("id"))
                    .and_then(Value::as_i64);
                (contact_from_item(item, None), org_id)
            })
            .collect();
        collector.push_page(items, |(c, _)| c);
        if collector.is_ambiguous() {
            has_more = false;
            break;
        }
        let pagination = body.pointer("/additional_data/pagination");
        let more = pagination
            .and_then(|p| p.get("more_items_in_collection"))
            .and_then(Value::as_bool);
        let next_start = pagination
            .and_then(|p| p.get("next_start"))
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let page_has_more = more == Some(true)
            || next_start.is_some()
            || (more.is_none() && raw_len >= WRITEBACK_PAGE_SIZE);
        if !page_has_more {
            has_more = false;
            break;
        }
        has_more = true;
        let next = next_start.unwrap_or(start + raw_len);
        if next <= start {
            break;
        }
        start = next;
    }

    collector
        .finish(has_more)
        .map_err(|err| map_writeback_error("Pipedrive", err))
}

fn log_note(
    http: OwnedNangoHttpClient,
    input: CrmNoteInput,
) -> BoxFuture<'static, Result<CrmLoggedNote>> {
    Box::pin(async move {
        let proxy = http.into_proxy();
        let (person_id_str, contact_name, org_id) = match input
            .contact_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(id) => (id.to_string(), None, None),
            None => {
                let (contact, org_id) = if is_email_query(&input.query) {
                    let items = search_items(&proxy, &input.query, 10).await?;
                    resolve_writeback_contact(items, &input.query, |(c, _)| c)
                        .map_err(|err| map_writeback_error("Pipedrive", err))?
                } else {
                    resolve_name_writeback(&proxy, &input.query).await?
                };
                let id = contact.id.ok_or_else(|| {
                    CrmError::NotFound("no matching Pipedrive contact found".to_string())
                })?;
                (id, contact.name, org_id)
            }
        };

        let person_id: i64 = person_id_str
            .parse()
            .map_err(|_| CrmError::NotFound("invalid Pipedrive person id".to_string()))?;
        let deal_id =
            keep_optional_result(fetch_deals(&proxy, &person_id_str, Some("open"), 1).await)?
                .into_iter()
                .next()
                .and_then(|d| d.id);

        let mut payload = json!({
            "content": format_note_text(&input.title, &input.body),
            "person_id": person_id,
        });
        if let Some(deal_id_num) = deal_id.as_deref().and_then(|id| id.parse::<i64>().ok()) {
            payload["deal_id"] = json!(deal_id_num);
        }
        if let Some(org_id) = org_id {
            payload["org_id"] = json!(org_id);
        }

        let builder = proxy
            .post(
                "/v1/notes",
                serde_json::to_vec(&payload).map_err(|e| CrmError::Internal(e.to_string()))?,
                "application/json",
            )
            .map_err(|e| CrmError::Provider(e.to_string()))?;
        let created = send_json(builder).await?;

        Ok(CrmLoggedNote {
            note_id: created["data"]["id"].as_i64().map(|id| id.to_string()),
            contact_id: person_id_str,
            contact_name,
            deal_id,
            url: None,
        })
    })
}

fn text(record: &Value, key: &str) -> Option<String> {
    record
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn entry_values<'a>(record: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    record
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            entry
                .as_str()
                .or_else(|| entry.get("value").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn first_entry(record: &Value, key: &str) -> Option<String> {
    entry_values(record, key).next().map(str::to_string)
}

fn select_email(item: &Value, query_email: Option<&str>) -> Option<String> {
    let primary = text(item, "primary_email");
    let wanted = query_email.map(str::trim).filter(|email| !email.is_empty());
    if let Some(wanted) = wanted {
        if let Some(ref email) = primary
            && email.eq_ignore_ascii_case(wanted)
        {
            return Some(email.clone());
        }
        if let Some(matched) =
            entry_values(item, "emails").find(|candidate| candidate.eq_ignore_ascii_case(wanted))
        {
            return Some(matched.to_string());
        }
    }
    primary.or_else(|| first_entry(item, "emails"))
}

fn contact_from_item(item: &Value, query_email: Option<&str>) -> CrmContact {
    CrmContact {
        id: item
            .get("id")
            .and_then(Value::as_i64)
            .map(|id| id.to_string()),
        name: text(item, "name"),
        email: select_email(item, query_email),
        company_name: item
            .get("organization")
            .filter(|org| !org.is_null())
            .and_then(|org| text(org, "name")),
        job_title: None,
        phone: first_entry(item, "phones"),
        linkedin_url: None,
        url: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_a_search_item() {
        let item = json!({
            "id": 12,
            "name": "Jane Doe",
            "primary_email": "jane@acme.com",
            "emails": [{"value": "jane@acme.com", "primary": true}],
            "phones": [{"value": "+1 555 0100", "primary": true}],
            "organization": {"id": 5, "name": "Acme"},
        });
        let contact = contact_from_item(&item, None);
        assert_eq!(contact.id.as_deref(), Some("12"));
        assert_eq!(contact.name.as_deref(), Some("Jane Doe"));
        assert_eq!(contact.email.as_deref(), Some("jane@acme.com"));
        assert_eq!(contact.company_name.as_deref(), Some("Acme"));
        assert_eq!(contact.phone.as_deref(), Some("+1 555 0100"));
    }

    #[test]
    fn falls_back_to_the_first_email_entry() {
        let item = json!({
            "id": 7,
            "name": "Bob",
            "primary_email": null,
            "emails": [{"value": ""}, {"value": "bob@corp.io"}],
        });
        let contact = contact_from_item(&item, None);
        assert_eq!(contact.email.as_deref(), Some("bob@corp.io"));
    }

    #[test]
    fn parses_v1_search_string_email_arrays_and_prefers_queried_email() {
        let item = json!({
            "id": 9,
            "name": "Ada Lovelace",
            "primary_email": "ada@personal.org",
            "emails": ["ada@personal.org", "ada@acme.com"],
            "phones": ["+1 555 0199"],
        });
        let matched = contact_from_item(&item, Some("ADA@ACME.COM"));
        assert_eq!(matched.email.as_deref(), Some("ada@acme.com"));
        assert_eq!(matched.phone.as_deref(), Some("+1 555 0199"));

        let no_primary = json!({
            "id": 10,
            "name": "Grace Hopper",
            "emails": ["", "grace@navy.mil", "grace@work.com"],
        });
        assert_eq!(
            contact_from_item(&no_primary, None).email.as_deref(),
            Some("grace@navy.mil")
        );
        assert_eq!(
            contact_from_item(&no_primary, Some("grace@work.com"))
                .email
                .as_deref(),
            Some("grace@work.com")
        );
    }
}

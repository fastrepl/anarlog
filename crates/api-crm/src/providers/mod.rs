mod attio;
mod close;
mod hubspot;
mod pipedrive;
mod salesforce;

use anlg_nango::OwnedNangoHttpClient;
use futures_util::future::BoxFuture;
use reqwest::StatusCode;
use serde_json::Value;

use crate::contacts::{
    CrmContact, CrmContactContext, CrmContactQuery, CrmLoggedNote, CrmNoteInput,
    WritebackMatchError,
};
use crate::error::{CrmError, Result, is_crm_auth_failure};

pub const MAX_CONTACT_RESULTS: usize = 5;
const MAX_NOTE_CHARS: usize = 30_000;
pub(super) const WRITEBACK_PAGE_SIZE: usize = 100;
pub(super) const MAX_WRITEBACK_PAGES: usize = 5;

pub type SearchFn =
    fn(OwnedNangoHttpClient, CrmContactQuery, usize) -> BoxFuture<'static, Result<Vec<CrmContact>>>;
pub type ContextFn = fn(
    OwnedNangoHttpClient,
    CrmContactQuery,
    usize,
) -> BoxFuture<'static, Result<CrmContactContext>>;
pub type LogNoteFn =
    fn(OwnedNangoHttpClient, CrmNoteInput) -> BoxFuture<'static, Result<CrmLoggedNote>>;

/// A CRM reachable through a Nango integration. `nango_integration_id` must
/// match the integration configured in the Nango dashboard; `search` and
/// `context` query the CRM via the Nango proxy, and `log_note` attaches a
/// meeting note/activity to a matched contact.
pub struct CrmProvider {
    pub id: &'static str,
    pub name: &'static str,
    pub nango_integration_id: &'static str,
    pub search: SearchFn,
    pub context: ContextFn,
    pub log_note: LogNoteFn,
}

pub fn resolve(provider_id: &str) -> Option<&'static CrmProvider> {
    PROVIDERS
        .iter()
        .find(|provider| provider.id == provider_id)
        .copied()
}

pub static PROVIDERS: &[&CrmProvider] = &[
    &hubspot::PROVIDER,
    &attio::PROVIDER,
    &salesforce::PROVIDER,
    &pipedrive::PROVIDER,
    &close::PROVIDER,
];

pub(super) async fn send_json(builder: reqwest::RequestBuilder) -> Result<Value> {
    let response = builder
        .send()
        .await
        .map_err(|e| CrmError::Provider(e.to_string()))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|e| CrmError::Provider(e.to_string()))?;
    if !status.is_success() {
        let body = String::from_utf8_lossy(&bytes);
        let snippet: String = body.chars().take(512).collect();
        return Err(CrmError::Provider(format!(
            "API error (status {}): {}",
            status.as_u16(),
            snippet
        )));
    }
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|e| CrmError::Provider(e.to_string()))
}

pub(super) async fn send_json_allow_not_found(
    builder: reqwest::RequestBuilder,
) -> Result<Option<Value>> {
    let response = builder
        .send()
        .await
        .map_err(|e| CrmError::Provider(e.to_string()))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|e| CrmError::Provider(e.to_string()))?;
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        let body = String::from_utf8_lossy(&bytes);
        let snippet: String = body.chars().take(512).collect();
        return Err(CrmError::Provider(format!(
            "API error (status {}): {}",
            status.as_u16(),
            snippet
        )));
    }
    if bytes.is_empty() {
        return Ok(Some(Value::Null));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| CrmError::Provider(e.to_string()))
}

pub(super) fn map_writeback_error(provider_name: &str, err: WritebackMatchError) -> CrmError {
    match err {
        WritebackMatchError::NotFound => {
            CrmError::NotFound(format!("no matching {provider_name} contact found"))
        }
        WritebackMatchError::Ambiguous(count) => CrmError::AmbiguousContact(format!(
            "multiple ({count}) {provider_name} contacts matched the provided name; supply an email or contact_id"
        )),
        WritebackMatchError::UnverifiedUniqueness => CrmError::AmbiguousContact(format!(
            "could not verify a unique {provider_name} contact match for the provided name because more search results exist; supply an email or contact_id"
        )),
    }
}

pub(super) fn keep_optional_result<T: Default>(res: Result<T>) -> Result<T> {
    match res {
        Ok(value) => Ok(value),
        Err(CrmError::Provider(message)) if is_crm_auth_failure(&message) => {
            Err(CrmError::Provider(message))
        }
        Err(_) => Ok(T::default()),
    }
}

pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

pub(super) fn format_note_text(title: &str, body: &str) -> String {
    let title = title.trim();
    let body = truncate_chars(body.trim(), MAX_NOTE_CHARS);
    match (title.is_empty(), body.is_empty()) {
        (true, true) => String::new(),
        (false, true) => title.to_string(),
        (true, false) => body,
        (false, false) => format!("{title}\n\n{body}"),
    }
}

pub(super) fn date_prefix(occurred_at: Option<&str>) -> Option<&str> {
    let raw = occurred_at?.trim();
    let date = raw.get(..10)?;
    let bytes = date.as_bytes();
    let valid = bytes.len() == 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit);
    valid.then_some(date)
}

pub(super) fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => {
                in_tag = true;
                if !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn unix_millis_string() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anlg_nango::{NangoClient, OwnedNangoProxy};
    use serde_json::json;
    use wiremock::matchers::{body_json, body_string_contains, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_http(server: &MockServer, integration: &str) -> OwnedNangoHttpClient {
        let client = NangoClient::builder()
            .api_key("test-key")
            .api_base(server.uri())
            .build()
            .unwrap();
        OwnedNangoHttpClient::new(OwnedNangoProxy::new(
            &client,
            integration.to_string(),
            "conn-1".to_string(),
        ))
    }

    #[tokio::test]
    async fn hubspot_context_returns_deals_and_survives_notes_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "101",
                    "properties": {
                        "firstname": "Ada",
                        "lastname": "Lovelace",
                        "email": "ada@acme.com",
                        "company": "Acme",
                        "jobtitle": "CTO",
                    }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/proxy/crm/v4/objects/contacts/101/associations/deals",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"toObjectId": 501}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/deals/batch/read"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "501",
                    "properties": {
                        "dealname": "Acme Enterprise",
                        "dealstage": "qualifiedtobuy",
                        "amount": "24000",
                        "closedate": "2026-12-31"
                    }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/proxy/crm/v4/objects/contacts/101/associations/notes",
            ))
            .respond_with(ResponseTemplate::new(500).set_body_string("temporary error"))
            .mount(&server)
            .await;

        let ctx = (hubspot::PROVIDER.context)(
            test_http(&server, "hubspot"),
            CrmContactQuery {
                email: Some("ada@acme.com".to_string()),
                name: None,
            },
            5,
        )
        .await
        .unwrap();

        assert_eq!(
            ctx.contact.as_ref().and_then(|c| c.name.as_deref()),
            Some("Ada Lovelace")
        );
        assert_eq!(ctx.deals.len(), 1);
        assert_eq!(ctx.deals[0].name.as_deref(), Some("Acme Enterprise"));
        assert!(ctx.notes.is_empty());
    }

    #[tokio::test]
    async fn hubspot_log_note_associates_contact_deal_and_company() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "101",
                    "properties": {"firstname": "Ada", "lastname": "Lovelace", "email": "ada@acme.com"}
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/proxy/crm/v4/objects/contacts/101/associations/deals",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"toObjectId": 501}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/proxy/crm/v4/objects/contacts/101/associations/companies",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"toObjectId": 701}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/notes"))
            .and(body_string_contains("\"associationTypeId\":202"))
            .and(body_string_contains("\"associationTypeId\":214"))
            .and(body_string_contains("\"associationTypeId\":190"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": "note-9"})))
            .expect(1)
            .mount(&server)
            .await;

        let logged = (hubspot::PROVIDER.log_note)(
            test_http(&server, "hubspot"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: Some("ada@acme.com".to_string()),
                    name: None,
                },
                title: "Q4 Sync".to_string(),
                body: "Agreed on pilot scope.".to_string(),
                occurred_at: Some("2026-11-25T10:00:00Z".to_string()),
            },
        )
        .await
        .unwrap();

        assert_eq!(logged.note_id.as_deref(), Some("note-9"));
        assert_eq!(logged.contact_id, "101");
        assert_eq!(logged.deal_id.as_deref(), Some("501"));
    }

    #[tokio::test]
    async fn attio_context_and_log_note_work() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": {"record_id": "rec_1"},
                    "values": {
                        "name": [{"full_name": "Ada Lovelace"}],
                        "email_addresses": [{"email_address": "ada@acme.com"}]
                    }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/v2/notes"))
            .and(query_param("parent_object", "people"))
            .and(query_param("parent_record_id", "rec_1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": {"note_id": "n_1"},
                    "title": "Intro",
                    "content_plaintext": "Wants SOC2 report",
                    "created_at": "2026-11-20T09:00:00Z"
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/deals/records/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": {"record_id": "deal_1"},
                    "values": {
                        "name": [{"value": "Annual Plan"}],
                        "stage": [{"status": {"title": "Evaluation"}}],
                        "value": [{"currency_value": 12000}]
                    }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/notes"))
            .and(body_json(json!({
                "data": {
                    "parent_object": "people",
                    "parent_record_id": "rec_1",
                    "title": "Demo Call",
                    "format": "markdown",
                    "content": "Send contract"
                }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": {"note_id": "n_2"}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = (attio::PROVIDER.context)(
            test_http(&server, "attio"),
            CrmContactQuery {
                email: Some("ada@acme.com".to_string()),
                name: None,
            },
            5,
        )
        .await
        .unwrap();
        assert_eq!(ctx.notes.len(), 1);
        assert_eq!(ctx.deals.len(), 1);
        assert_eq!(ctx.deals[0].stage.as_deref(), Some("Evaluation"));

        let logged = (attio::PROVIDER.log_note)(
            test_http(&server, "attio"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: Some("ada@acme.com".to_string()),
                    name: None,
                },
                title: "Demo Call".to_string(),
                body: "Send contract".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(logged.note_id.as_deref(), Some("n_2"));
    }

    #[tokio::test]
    async fn salesforce_log_note_returns_not_found_when_unmatched() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .and(header("Provider-Config-Key", "salesforce"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"records": []})))
            .mount(&server)
            .await;

        let err = (salesforce::PROVIDER.log_note)(
            test_http(&server, "salesforce"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: Some("nobody@acme.com".to_string()),
                    name: None,
                },
                title: "Sync".to_string(),
                body: "Summary".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CrmError::NotFound(_)));
    }

    #[tokio::test]
    async fn pipedrive_and_close_log_note_work() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/v1/persons/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "items": [{
                        "item": {
                            "id": 77,
                            "name": "Ada Lovelace",
                            "primary_email": "ada@acme.com",
                            "organization": {"id": 9, "name": "Acme"}
                        }
                    }]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/v1/persons/77/deals"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": 33, "title": "Pilot", "status": "open"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v1/notes"))
            .and(body_string_contains("\"person_id\":77"))
            .and(body_string_contains("\"deal_id\":33"))
            .and(body_string_contains("\"org_id\":9"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"data": {"id": 500}})))
            .mount(&server)
            .await;

        let pipedrive_logged = (pipedrive::PROVIDER.log_note)(
            test_http(&server, "pipedrive"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: Some("ada@acme.com".to_string()),
                    name: None,
                },
                title: "Call".to_string(),
                body: "Next steps".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(pipedrive_logged.note_id.as_deref(), Some("500"));
        assert_eq!(pipedrive_logged.deal_id.as_deref(), Some("33"));

        Mock::given(method("GET"))
            .and(path("/proxy/api/v1/contact"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "cont_1",
                    "lead_id": "lead_1",
                    "name": "Ada Lovelace",
                    "emails": [{"email": "ada@acme.com"}]
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/api/v1/activity/note"))
            .and(body_string_contains("\"lead_id\":\"lead_1\""))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": "note_c1"})))
            .mount(&server)
            .await;

        let close_logged = (close::PROVIDER.log_note)(
            test_http(&server, "close"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: Some("ada@acme.com".to_string()),
                    name: None,
                },
                title: "Call".to_string(),
                body: "Next steps".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(close_logged.note_id.as_deref(), Some("note_c1"));
    }

    #[test]
    fn strip_html_tags_decodes_common_entities() {
        assert_eq!(
            strip_html_tags(
                "<p>Q1 &amp; Q2&nbsp;&quot;pilot&quot; &#39;ok&#39; &lt;5&gt; &amp;lt;raw&amp;gt;</p>"
            ),
            r#"Q1 & Q2 "pilot" 'ok' <5> &lt;raw&gt;"#
        );
    }

    #[tokio::test]
    async fn hubspot_context_propagates_missing_scopes_403_instead_of_swallowing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "101",
                    "properties": {"firstname": "Ada", "lastname": "Lovelace", "email": "ada@acme.com"}
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/proxy/crm/v4/objects/contacts/101/associations/deals",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/proxy/crm/v4/objects/contacts/101/associations/notes",
            ))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "status": "error",
                "message": "This app hasn't been granted all required scopes to make this call.",
                "category": "MISSING_SCOPES"
            })))
            .mount(&server)
            .await;

        let err = (hubspot::PROVIDER.context)(
            test_http(&server, "hubspot"),
            CrmContactQuery {
                email: Some("ada@acme.com".to_string()),
                name: None,
            },
            5,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CrmError::Provider(msg) if is_crm_auth_failure(&msg)));
    }

    #[tokio::test]
    async fn close_log_note_maps_upstream_404_on_explicit_contact_id_to_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/api/v1/contact/cont_missing/"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"error": "Not found"})))
            .mount(&server)
            .await;

        let err = (close::PROVIDER.log_note)(
            test_http(&server, "close"),
            CrmNoteInput {
                contact_id: Some("cont_missing".to_string()),
                query: CrmContactQuery {
                    email: None,
                    name: None,
                },
                title: "Call".to_string(),
                body: "Summary".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CrmError::NotFound(_)));
    }

    #[tokio::test]
    async fn hubspot_log_note_rejects_name_only_substring_and_ambiguous_matches() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "101",
                    "properties": {"firstname": "Joann", "lastname": "Lee"}
                }]
            })))
            .mount(&server)
            .await;

        let err = (hubspot::PROVIDER.log_note)(
            test_http(&server, "hubspot"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: None,
                    name: Some("Ann Lee".to_string()),
                },
                title: "Sync".to_string(),
                body: "Notes".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CrmError::NotFound(_)));

        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"id": "101", "properties": {"firstname": "Ada", "lastname": "Lovelace"}},
                    {"id": "102", "properties": {"firstname": "Ada", "lastname": "Lovelace"}}
                ]
            })))
            .mount(&server2)
            .await;

        let err = (hubspot::PROVIDER.log_note)(
            test_http(&server2, "hubspot"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: None,
                    name: Some("Ada Lovelace".to_string()),
                },
                title: "Sync".to_string(),
                body: "Notes".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));
    }

    #[tokio::test]
    async fn salesforce_task_without_description_does_not_duplicate_subject_into_title_and_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .and(query_param("q", "SELECT Id, Name, Email, Phone, Title, AccountId, Account.Name FROM Contact WHERE Email = 'ada@acme.com' LIMIT 5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "records": [{"Id": "0031", "Name": "Ada Lovelace", "Email": "ada@acme.com"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .and(query_param("q", "SELECT Id, Name, StageName, Amount, CloseDate FROM Opportunity WHERE Id IN (SELECT OpportunityId FROM OpportunityContactRole WHERE ContactId = '0031') ORDER BY LastModifiedDate DESC LIMIT 5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"records": []})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .and(query_param("q", "SELECT Id, Subject, Description, ActivityDate, CreatedDate FROM Task WHERE WhoId = '0031' ORDER BY CreatedDate DESC LIMIT 5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "records": [
                    {"Id": "t1", "Subject": "Follow up call", "Description": null, "CreatedDate": "2026-11-20"},
                    {"Id": "t2", "Subject": "Demo", "Description": "Reviewed pricing", "CreatedDate": "2026-11-19"}
                ]
            })))
            .mount(&server)
            .await;

        let ctx = (salesforce::PROVIDER.context)(
            test_http(&server, "salesforce"),
            CrmContactQuery {
                email: Some("ada@acme.com".to_string()),
                name: None,
            },
            5,
        )
        .await
        .unwrap();
        assert_eq!(ctx.notes.len(), 2);
        assert_eq!(ctx.notes[0].title, None);
        assert_eq!(ctx.notes[0].body, "Follow up call");
        assert_eq!(ctx.notes[1].title.as_deref(), Some("Demo"));
        assert_eq!(ctx.notes[1].body, "Reviewed pricing");
    }

    #[tokio::test]
    async fn writeback_name_search_matches_spacing_variants_in_both_directions() {
        // Attio: "Ada   Lovelace" queries via token $and and matches stored "Ada Lovelace".
        let attio_ok = MockServer::start().await;
        let expected_attio_filter = json!({
            "filter": {
                "$and": [
                    {"name": {"full_name": {"$contains": "Ada"}}},
                    {"name": {"full_name": {"$contains": "Lovelace"}}}
                ]
            },
            "limit": WRITEBACK_PAGE_SIZE,
        });
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .and(body_json(&expected_attio_filter))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": {"record_id": "rec-1"},
                    "values": {"name": [{"full_name": "Ada Lovelace"}]}
                }]
            })))
            .mount(&attio_ok)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/notes"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": {"id": {"note_id": "n1"}}})),
            )
            .expect(1)
            .mount(&attio_ok)
            .await;
        let logged = (attio::PROVIDER.log_note)(
            test_http(&attio_ok, "attio"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: None,
                    name: Some("Ada   Lovelace".to_string()),
                },
                title: "Sync".to_string(),
                body: "Notes".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(logged.contact_id, "rec-1");

        // Attio reverse direction: "Ada Lovelace" catches ambiguity with stored "Ada   Lovelace".
        let attio_amb = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .and(body_json(&expected_attio_filter))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id": {"record_id": "rec-1"}, "values": {"name": [{"full_name": "Ada Lovelace"}]}},
                    {"id": {"record_id": "rec-2"}, "values": {"name": [{"full_name": "Ada   Lovelace"}]}}
                ]
            })))
            .mount(&attio_amb)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/notes"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&attio_amb)
            .await;
        let err = (attio::PROVIDER.log_note)(
            test_http(&attio_amb, "attio"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: None,
                    name: Some("Ada Lovelace".to_string()),
                },
                title: "Sync".to_string(),
                body: "Notes".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        // Salesforce: "Ada   Lovelace" uses LIKE '%Ada%Lovelace%' and matches stored "Ada Lovelace".
        let sf_soql = "SELECT Id, Name, Email, Phone, Title, AccountId, Account.Name FROM Contact WHERE Name LIKE '%Ada%Lovelace%'";
        let sf_ok = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .and(query_param("q", sf_soql))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "done": true,
                "records": [{"Id": "0031", "Name": "Ada Lovelace"}]
            })))
            .mount(&sf_ok)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .and(query_param(
                "q",
                "SELECT Id, IsClosed FROM Opportunity WHERE Id IN (SELECT OpportunityId FROM OpportunityContactRole WHERE ContactId = '0031') ORDER BY IsClosed ASC, LastModifiedDate DESC LIMIT 1",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"records": []})))
            .mount(&sf_ok)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/services/data/v65.0/sobjects/Task"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": "00T1"})))
            .expect(1)
            .mount(&sf_ok)
            .await;
        let logged = (salesforce::PROVIDER.log_note)(
            test_http(&sf_ok, "salesforce"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: None,
                    name: Some("Ada   Lovelace".to_string()),
                },
                title: "Sync".to_string(),
                body: "Notes".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(logged.contact_id, "0031");

        // Salesforce reverse direction: "Ada Lovelace" catches ambiguity with stored "Ada   Lovelace".
        let sf_amb = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .and(query_param("q", sf_soql))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "done": true,
                "records": [
                    {"Id": "0031", "Name": "Ada Lovelace"},
                    {"Id": "0032", "Name": "Ada   Lovelace"}
                ]
            })))
            .mount(&sf_amb)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/services/data/v65.0/sobjects/Task"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&sf_amb)
            .await;
        let err = (salesforce::PROVIDER.log_note)(
            test_http(&sf_amb, "salesforce"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: None,
                    name: Some("Ada Lovelace".to_string()),
                },
                title: "Sync".to_string(),
                body: "Notes".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        // HubSpot, Close, and Pipedrive normalize whitespace in writeback search terms.
        let hs = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .and(body_string_contains("\"query\":\"Ada Lovelace\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"id": "1", "properties": {"firstname": "Ada", "lastname": "Lovelace"}},
                    {"id": "2", "properties": {"firstname": "Ada  ", "lastname": "  Lovelace"}}
                ]
            })))
            .mount(&hs)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/notes"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&hs)
            .await;
        let err = (hubspot::PROVIDER.log_note)(
            test_http(&hs, "hubspot"),
            CrmNoteInput {
                contact_id: None,
                query: CrmContactQuery {
                    email: None,
                    name: Some("Ada   Lovelace".to_string()),
                },
                title: "Sync".to_string(),
                body: "Notes".to_string(),
                occurred_at: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));
    }

    #[tokio::test]
    async fn name_only_writeback_paginates_to_verify_uniqueness_and_rejects_truncated_results() {
        let name_input = || CrmNoteInput {
            contact_id: None,
            query: CrmContactQuery {
                email: None,
                name: Some("Ann Lee".to_string()),
            },
            title: "Sync".to_string(),
            body: "Summary".to_string(),
            occurred_at: None,
        };

        // 1. HubSpot: duplicate on page 2 + truncated total without cursor both reject without writing.
        let hs_paged = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .and(body_string_contains("\"after\":\"100\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"id": "2", "properties": {"firstname": "Ann", "lastname": "Lee"}}]
            })))
            .with_priority(1)
            .mount(&hs_paged)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total": 101,
                "results": [{"id": "1", "properties": {"firstname": "Ann", "lastname": "Lee"}}],
                "paging": {"next": {"after": "100"}}
            })))
            .with_priority(2)
            .mount(&hs_paged)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/notes"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&hs_paged)
            .await;
        let err = (hubspot::PROVIDER.log_note)(test_http(&hs_paged, "hubspot"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        let hs_trunc = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total": 250,
                "results": [{"id": "1", "properties": {"firstname": "Ann", "lastname": "Lee"}}]
            })))
            .mount(&hs_trunc)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/notes"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&hs_trunc)
            .await;
        let err = (hubspot::PROVIDER.log_note)(test_http(&hs_trunc, "hubspot"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        // 2. Close: duplicate on page 2 + truncated has_more past safety cap both reject without writing.
        let close_paged = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/api/v1/contact"))
            .and(query_param("_skip", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "has_more": false,
                "data": [{"id": "cont_2", "name": "Ann Lee", "lead_id": "lead_2"}]
            })))
            .with_priority(1)
            .mount(&close_paged)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/api/v1/contact"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "has_more": true,
                "data": [{"id": "cont_1", "name": "Ann Lee", "lead_id": "lead_1"}]
            })))
            .with_priority(2)
            .mount(&close_paged)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/api/v1/activity/note"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&close_paged)
            .await;
        let err = (close::PROVIDER.log_note)(test_http(&close_paged, "close"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        let close_trunc = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/api/v1/contact"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "has_more": true,
                "data": [{"id": "cont_1", "name": "Ann Lee", "lead_id": "lead_1"}]
            })))
            .expect(MAX_WRITEBACK_PAGES as u64)
            .mount(&close_trunc)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/api/v1/activity/note"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&close_trunc)
            .await;
        let err = (close::PROVIDER.log_note)(test_http(&close_trunc, "close"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        // 3. Pipedrive: duplicate on page 2 rejects without writing.
        let pd = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/v1/persons/search"))
            .and(query_param("start", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"items": [{"item": {"id": 2, "name": "Ann Lee"}}]},
                "additional_data": {"pagination": {"more_items_in_collection": false}}
            })))
            .with_priority(1)
            .mount(&pd)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/v1/persons/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"items": [{"item": {"id": 1, "name": "Ann Lee"}}]},
                "additional_data": {"pagination": {"more_items_in_collection": true, "next_start": 100}}
            })))
            .with_priority(2)
            .mount(&pd)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v1/notes"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&pd)
            .await;
        let err = (pipedrive::PROVIDER.log_note)(test_http(&pd, "pipedrive"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        // 4. Salesforce: duplicate via nextRecordsUrl + truncated done=false reject without writing.
        let sf = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query/page-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "done": true,
                "records": [{"Id": "0032", "Name": "Ann Lee"}]
            })))
            .mount(&sf)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "done": false,
                "nextRecordsUrl": "/services/data/v65.0/query/page-2",
                "records": [{"Id": "0031", "Name": "Ann Lee"}]
            })))
            .mount(&sf)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/services/data/v65.0/sobjects/Task"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&sf)
            .await;
        let err = (salesforce::PROVIDER.log_note)(test_http(&sf, "salesforce"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        let sf_trunc = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "done": false,
                "records": [{"Id": "0031", "Name": "Ann Lee"}]
            })))
            .mount(&sf_trunc)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/services/data/v65.0/sobjects/Task"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&sf_trunc)
            .await;
        let err = (salesforce::PROVIDER.log_note)(test_http(&sf_trunc, "salesforce"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        // 5. Attio: full page of 100 triggers offset=100 fetch and catches duplicate; 5 full pages
        // without exhaustion rejects as unverified uniqueness without writing.
        let attio_paged = MockServer::start().await;
        let mut full_page: Vec<Value> = (0..WRITEBACK_PAGE_SIZE - 1)
            .map(|i| {
                json!({
                    "id": {"record_id": format!("other-{i}")},
                    "values": {"name": [{"full_name": format!("Joann Lee {i}")}]}
                })
            })
            .collect();
        full_page.push(json!({
            "id": {"record_id": "rec-1"},
            "values": {"name": [{"full_name": "Ann Lee"}]}
        }));
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .and(body_string_contains("\"offset\":100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": {"record_id": "rec-2"}, "values": {"name": [{"full_name": "Ann Lee"}]}}]
            })))
            .with_priority(1)
            .mount(&attio_paged)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": full_page})))
            .with_priority(2)
            .mount(&attio_paged)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/notes"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&attio_paged)
            .await;
        let err = (attio::PROVIDER.log_note)(test_http(&attio_paged, "attio"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));

        let attio_trunc = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": full_page})))
            .expect(MAX_WRITEBACK_PAGES as u64)
            .mount(&attio_trunc)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/notes"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&attio_trunc)
            .await;
        let err = (attio::PROVIDER.log_note)(test_http(&attio_trunc, "attio"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::AmbiguousContact(_)));
    }

    #[tokio::test]
    async fn name_only_writeback_rejects_malformed_search_page_without_posting() {
        let name_input = || CrmNoteInput {
            contact_id: None,
            query: CrmContactQuery {
                email: None,
                name: Some("Ann Lee".to_string()),
            },
            title: "Sync".to_string(),
            body: "Summary".to_string(),
            occurred_at: None,
        };

        let mut attio_full_page: Vec<Value> = (0..WRITEBACK_PAGE_SIZE - 1)
            .map(|i| {
                json!({
                    "id": {"record_id": format!("other-{i}")},
                    "values": {"name": [{"full_name": format!("Joann Lee {i}")}]}
                })
            })
            .collect();
        attio_full_page.push(json!({
            "id": {"record_id": "rec-1"},
            "values": {"name": [{"full_name": "Ann Lee"}]}
        }));

        // 1. Attio: malformed `200 {}` on page 2 fails with Provider error and never posts a note,
        // while a valid empty `{"data": []}` page 2 cleanly terminates and logs the note.
        let attio_bad = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .and(body_string_contains("\"offset\":100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .with_priority(1)
            .mount(&attio_bad)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": attio_full_page})),
            )
            .with_priority(2)
            .mount(&attio_bad)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/notes"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&attio_bad)
            .await;
        let err = (attio::PROVIDER.log_note)(test_http(&attio_bad, "attio"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::Provider(_)), "got {err:?}");

        let attio_ok = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .and(body_string_contains("\"offset\":100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .with_priority(1)
            .mount(&attio_ok)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/objects/people/records/query"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": attio_full_page})),
            )
            .with_priority(2)
            .mount(&attio_ok)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v2/notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": {"note_id": "n-ok"}}
            })))
            .expect(1)
            .mount(&attio_ok)
            .await;
        let logged = (attio::PROVIDER.log_note)(test_http(&attio_ok, "attio"), name_input())
            .await
            .unwrap();
        assert_eq!(logged.contact_id, "rec-1");

        // 2. HubSpot: malformed `200 {}` on page 2 fails with Provider error and never posts.
        let hs_bad = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .and(body_string_contains("\"after\":\"100\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .with_priority(1)
            .mount(&hs_bad)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/contacts/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total": 101,
                "results": [{"id": "1", "properties": {"firstname": "Ann", "lastname": "Lee"}}],
                "paging": {"next": {"after": "100"}}
            })))
            .with_priority(2)
            .mount(&hs_bad)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/crm/v3/objects/notes"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&hs_bad)
            .await;
        let err = (hubspot::PROVIDER.log_note)(test_http(&hs_bad, "hubspot"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::Provider(_)), "got {err:?}");

        // 3. Close: malformed `200 {}` on page 2 fails with Provider error and never posts.
        let close_bad = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/api/v1/contact"))
            .and(query_param("_skip", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .with_priority(1)
            .mount(&close_bad)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/api/v1/contact"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "has_more": true,
                "data": [{"id": "cont_1", "name": "Ann Lee", "lead_id": "lead_1"}]
            })))
            .with_priority(2)
            .mount(&close_bad)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/api/v1/activity/note"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&close_bad)
            .await;
        let err = (close::PROVIDER.log_note)(test_http(&close_bad, "close"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::Provider(_)), "got {err:?}");

        // 4. Pipedrive: malformed `200 {}` on page 2 fails with Provider error and never posts.
        let pd_bad = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/v1/persons/search"))
            .and(query_param("start", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .with_priority(1)
            .mount(&pd_bad)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/v1/persons/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"items": [{"item": {"id": 1, "name": "Ann Lee"}}]},
                "additional_data": {"pagination": {"more_items_in_collection": true, "next_start": 100}}
            })))
            .with_priority(2)
            .mount(&pd_bad)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/v1/notes"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&pd_bad)
            .await;
        let err = (pipedrive::PROVIDER.log_note)(test_http(&pd_bad, "pipedrive"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::Provider(_)), "got {err:?}");

        // 5. Salesforce: malformed `200 {}` on page 2 fails with Provider error and never posts.
        let sf_bad = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query/page-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&sf_bad)
            .await;
        Mock::given(method("GET"))
            .and(path("/proxy/services/data/v65.0/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "done": false,
                "nextRecordsUrl": "/services/data/v65.0/query/page-2",
                "records": [{"Id": "0031", "Name": "Ann Lee"}]
            })))
            .mount(&sf_bad)
            .await;
        Mock::given(method("POST"))
            .and(path("/proxy/services/data/v65.0/sobjects/Task"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&sf_bad)
            .await;
        let err = (salesforce::PROVIDER.log_note)(test_http(&sf_bad, "salesforce"), name_input())
            .await
            .unwrap_err();
        assert!(matches!(err, CrmError::Provider(_)), "got {err:?}");
    }
}

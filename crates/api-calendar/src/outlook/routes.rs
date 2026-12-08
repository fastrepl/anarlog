use anlg_api_auth::AuthContext;
use anlg_api_nango::{NangoConnectionError, NangoConnectionState, NangoIntegrationId, Outlook};
use anlg_outlook_calendar::{ListCalendarsResponse, ListEventsResponse, OutlookCalendarClient};
use axum::{Extension, Json};
use serde::Deserialize;
use utoipa::ToSchema;

use crate::error::{CalendarError, Result, map_provider_error};

#[derive(Debug, Deserialize, ToSchema)]
pub struct OutlookListCalendarsRequest {
    pub connection_id: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct OutlookListEventsRequest {
    pub connection_id: String,
    pub calendar_id: String,
    #[serde(default)]
    pub time_min: Option<String>,
    #[serde(default)]
    pub time_max: Option<String>,
    #[serde(default)]
    pub max_results: Option<u32>,
    #[serde(default)]
    pub order_by: Option<String>,
}

#[utoipa::path(
    post,
    path = "/outlook/list-calendars",
    operation_id = "outlook_list_calendars",
    request_body = OutlookListCalendarsRequest,
    responses(
        (status = 200, description = "Outlook calendars fetched", body = ListCalendarsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Calendar provider denied access to the calendar"),
        (status = 404, description = "Calendar is no longer available from the provider"),
        (status = 424, description = "Calendar connection requires reconnect or mailbox is unavailable"),
        (status = 429, description = "Calendar provider is rate limiting requests"),
        (status = 500, description = "Internal server error"),
        (status = 502, description = "Calendar provider is unavailable"),
    ),
    tag = "calendar",
)]
pub async fn list_calendars(
    Extension(auth): Extension<AuthContext>,
    Extension(nango_state): Extension<NangoConnectionState>,
    Json(req): Json<OutlookListCalendarsRequest>,
) -> Result<Json<ListCalendarsResponse>> {
    let http = nango_state
        .build_http_client(
            &auth.token,
            &auth.claims.sub,
            Outlook::ID,
            &req.connection_id,
        )
        .await
        .map_err(connection_error)?
        .with_retries(0)
        .with_base_url_override("https://graph.microsoft.com/v1.0");

    let client = OutlookCalendarClient::new(http);

    let response = match client.list_calendars().await {
        Ok(response) => response,
        Err(e) => {
            return Err(outlook_read_error(&nango_state, &req.connection_id, e).await);
        }
    };

    Ok(Json(response))
}

#[utoipa::path(
    post,
    path = "/outlook/list-events",
    operation_id = "outlook_list_events",
    request_body = OutlookListEventsRequest,
    responses(
        (status = 200, description = "Outlook events fetched", body = ListEventsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Calendar provider denied access to the calendar"),
        (status = 404, description = "Calendar is no longer available from the provider"),
        (status = 424, description = "Calendar connection requires reconnect or mailbox is unavailable"),
        (status = 429, description = "Calendar provider is rate limiting requests"),
        (status = 500, description = "Internal server error"),
        (status = 502, description = "Calendar provider is unavailable"),
    ),
    tag = "calendar",
)]
pub async fn list_events(
    Extension(auth): Extension<AuthContext>,
    Extension(nango_state): Extension<NangoConnectionState>,
    Json(req): Json<OutlookListEventsRequest>,
) -> Result<Json<ListEventsResponse>> {
    let http = nango_state
        .build_http_client(
            &auth.token,
            &auth.claims.sub,
            Outlook::ID,
            &req.connection_id,
        )
        .await
        .map_err(connection_error)?
        .with_retries(0)
        .with_base_url_override("https://graph.microsoft.com/v1.0");

    let client = OutlookCalendarClient::new(http);

    let start_date_time = req
        .time_min
        .as_deref()
        .map(|s| {
            chrono::DateTime::parse_from_rfc3339(s)
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .map_err(|e| CalendarError::BadRequest(format!("Invalid time_min: {e}")))
        })
        .transpose()?;

    let end_date_time = req
        .time_max
        .as_deref()
        .map(|s| {
            chrono::DateTime::parse_from_rfc3339(s)
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .map_err(|e| CalendarError::BadRequest(format!("Invalid time_max: {e}")))
        })
        .transpose()?;

    let order_by = req.order_by.as_deref().map(|s| match s {
        "startTime" => "start/dateTime".to_string(),
        "updated" => "lastModifiedDateTime".to_string(),
        other => other.to_string(),
    });

    let outlook_req = anlg_outlook_calendar::ListEventsRequest {
        calendar_id: req.calendar_id,
        start_date_time,
        end_date_time,
        top: req.max_results,
        order_by,
        ..Default::default()
    };

    let response = match client.list_events(outlook_req).await {
        Ok(response) => response,
        Err(e) => {
            return Err(outlook_read_error(&nango_state, &req.connection_id, e).await);
        }
    };

    Ok(Json(response))
}

fn connection_error(err: NangoConnectionError) -> CalendarError {
    if matches!(err, NangoConnectionError::Database(_)) {
        tracing::warn!(
            anarlog.error.stage = "connection_lookup",
            error.type = "database",
            "outlook_calendar_read_failed"
        );
    }
    err.into()
}

async fn outlook_read_error(
    state: &NangoConnectionState,
    connection_id: &str,
    err: anlg_outlook_calendar::Error,
) -> CalendarError {
    use anlg_outlook_calendar::Error;
    let mapped = map_provider_error(state, Outlook::ID, connection_id, &err).await;
    if matches!(mapped, CalendarError::Internal(_)) {
        let (stage, kind, status) = match &err {
            Error::InvalidNextLink => ("pagination", "invalid_next_link", None),
            Error::RepeatedNextLink => ("pagination", "repeated_next_link", None),
            Error::TooManyPages => ("pagination", "too_many_pages", None),
            Error::Json(_) => ("decode", "invalid_graph_response", None),
            Error::Http(source) => match source.downcast_ref::<anlg_nango::Error>() {
                Some(anlg_nango::Error::Api(status, _)) => {
                    ("upstream", "provider_http", Some(*status))
                }
                _ => ("transport", "http_client", None),
            },
        };
        tracing::warn!(
            anarlog.error.stage = stage,
            error.type = kind,
            upstream.status_code = status,
            "outlook_calendar_read_failed"
        );
    }
    mapped
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use anlg_nango::{NangoClient, OwnedNangoHttpClient, OwnedNangoProxy};
    use anlg_outlook_calendar::{ListEventsRequest, OutlookCalendarClient};
    use axum::{Router, extract::OriginalUri, routing::get};
    use serde_json::json;

    #[tokio::test]
    async fn outlook_pagination_preserves_adjacent_slashes_in_quoted_calendar_id_through_nango_proxy()
     {
        let seen_uris: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen_uris.clone();

        let app = Router::new().route(
            "/proxy/{*rest}",
            get(move |OriginalUri(uri): OriginalUri| {
                let recorded = recorded.clone();
                async move {
                    let raw = uri.to_string();
                    let call_index = {
                        let mut list = recorded.lock().unwrap();
                        list.push(raw);
                        list.len()
                    };
                    if call_index == 1 {
                        axum::Json(json!({
                            "value": [{"id": "ev-1"}],
                            "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/calendars('AAMk//8=')/calendarView?$skiptoken=opaque%2B1%2F2"
                        }))
                    } else {
                        axum::Json(json!({
                            "value": [{"id": "ev-2"}]
                        }))
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let nango = NangoClient::builder()
            .api_base(format!("http://{addr}"))
            .api_key("test-nango-key")
            .build()
            .unwrap();
        let proxy = OwnedNangoProxy::new(&nango, "outlook".into(), "conn-1".into())
            .retries(0)
            .base_url_override("https://graph.microsoft.com/v1.0");
        let client = OutlookCalendarClient::new(OwnedNangoHttpClient::new(proxy));

        let response = client
            .list_events(ListEventsRequest {
                calendar_id: "AAMk//8=".into(),
                start_date_time: Some("2026-10-01T00:00:00Z".parse().unwrap()),
                end_date_time: Some("2026-11-01T00:00:00Z".parse().unwrap()),
                ..Default::default()
            })
            .await
            .unwrap();

        server.abort();

        let event_ids: Vec<&str> = response.value.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(event_ids, ["ev-1", "ev-2"]);

        let uris = seen_uris.lock().unwrap();
        assert_eq!(
            uris.as_slice(),
            [
                "/proxy/me/calendars/AAMk%2F%2F8%3D/calendarView?startDateTime=2026-10-01T00%3A00%3A00%2B00%3A00&endDateTime=2026-11-01T00%3A00%3A00%2B00%3A00",
                "/proxy/me/calendars('AAMk%2F%2F8=')/calendarView?$skiptoken=opaque%2B1%2F2",
            ]
        );
    }
}

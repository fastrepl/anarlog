use super::*;
use serde_json::json;
use std::collections::HashMap;

struct FixtureHttp {
    pages: HashMap<String, Result<Vec<u8>, &'static str>>,
}

impl HttpClient for FixtureHttp {
    async fn get(&self, path: &str) -> Result<Vec<u8>, anlg_http::Error> {
        self.pages
            .get(path)
            .unwrap_or_else(|| panic!("unexpected pagination URL: {path}"))
            .clone()
            .map_err(Into::into)
    }

    async fn post(&self, path: &str, _: Vec<u8>, _: &str) -> Result<Vec<u8>, anlg_http::Error> {
        self.pages
            .get(path)
            .unwrap_or_else(|| panic!("unexpected POST URL: {path}"))
            .clone()
            .map_err(Into::into)
    }
    async fn put(&self, _: &str, _: Vec<u8>) -> Result<Vec<u8>, anlg_http::Error> {
        unreachable!()
    }
    async fn patch(&self, _: &str, _: Vec<u8>) -> Result<Vec<u8>, anlg_http::Error> {
        unreachable!()
    }
    async fn delete(&self, _: &str) -> Result<Vec<u8>, anlg_http::Error> {
        unreachable!()
    }
}

async fn list(resource: &str, pages: FixtureHttp) -> Result<Vec<String>, Error> {
    let client = OutlookCalendarClient::new(pages);
    if resource == "/me/calendars" {
        let response = client.list_calendars().await?;
        assert!(response.odata_next_link.is_none());
        Ok(response.value.into_iter().map(|item| item.id).collect())
    } else {
        let mut request = ListEventsRequest {
            calendar_id: "calendar-id".into(),
            ..Default::default()
        };
        if resource.ends_with("calendarView") {
            request.start_date_time = Some("2026-10-01T00:00:00Z".parse().unwrap());
            request.end_date_time = Some("2026-11-01T00:00:00Z".parse().unwrap());
        }
        let response = client.list_events(request).await?;
        assert!(response.odata_next_link.is_none());
        Ok(response.value.into_iter().map(|item| item.id).collect())
    }
}

fn page(ids: &[&str], next: Option<&str>) -> Result<Vec<u8>, &'static str> {
    Ok(serde_json::to_vec(&json!({
        "value": ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>(),
        "@odata.nextLink": next,
    }))
    .unwrap())
}

#[tokio::test]
async fn explicit_event_limit_preserves_the_bounded_page_and_continuation() {
    for view in [false, true] {
        let resource = if view { "calendarView" } else { "events" };
        let base = format!("/me/calendars/calendar-id/{resource}");
        let next = format!("https://graph.microsoft.com/v1.0{base}?$skiptoken=next");
        let query = if view {
            "startDateTime=2026-10-01T00%3A00%3A00%2B00%3A00&endDateTime=2026-11-01T00%3A00%3A00%2B00%3A00&$top=1"
        } else {
            "$top=1"
        };
        let client = OutlookCalendarClient::new(FixtureHttp {
            pages: HashMap::from([(format!("{base}?{query}"), page(&["first"], Some(&next)))]),
        });
        let response = client
            .list_events(ListEventsRequest {
                calendar_id: "calendar-id".into(),
                top: Some(1),
                start_date_time: view.then(|| "2026-10-01T00:00:00Z".parse().unwrap()),
                end_date_time: view.then(|| "2026-11-01T00:00:00Z".parse().unwrap()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(response.value.len(), 1);
        assert_eq!(response.value[0].id, "first");
        assert_eq!(response.odata_next_link.as_deref(), Some(next.as_str()));
    }
}

#[tokio::test]
async fn lists_complete_snapshots_or_errors_without_returning_partial_pages() {
    for resource in [
        "/me/calendars",
        "/me/calendars/calendar-id/events",
        "/me/calendars/calendar-id/calendarView",
    ] {
        let first_path = if resource.ends_with("calendarView") {
            format!(
                "{resource}?startDateTime=2026-10-01T00%3A00%3A00%2B00%3A00&endDateTime=2026-11-01T00%3A00%3A00%2B00%3A00"
            )
        } else {
            resource.into()
        };
        let second_path = format!("{resource}?$skiptoken=opaque%2Btoken%2F%3D&$top=1");
        let last_path = format!("{resource}?$skiptoken=last");
        let second_link = format!("https://graph.microsoft.com/v1.0{second_path}");
        let last_link = format!("https://graph.microsoft.com/v1.0{last_path}");
        let fixture = |last| FixtureHttp {
            pages: HashMap::from([
                (first_path.clone(), page(&["first"], Some(&second_link))),
                (second_path.clone(), page(&[], Some(&last_link))),
                (last_path.clone(), last),
            ]),
        };

        assert_eq!(
            list(resource, fixture(page(&["last"], None)))
                .await
                .unwrap(),
            ["first", "last"]
        );
        assert!(matches!(
            list(resource, fixture(Err("provider unavailable"))).await,
            Err(Error::Http(_))
        ));
        assert!(matches!(
            list(resource, fixture(Ok(b"invalid JSON".to_vec()))).await,
            Err(Error::Json(_))
        ));
        assert!(matches!(
            list(resource, fixture(page(&[], Some(&second_link)))).await,
            Err(Error::RepeatedNextLink)
        ));
        let mut pages = HashMap::new();
        for index in 0..MAX_PAGES {
            let path = if index == 0 {
                first_path.clone()
            } else {
                format!("{resource}?$skiptoken={index}")
            };
            let next = format!(
                "https://graph.microsoft.com/v1.0{resource}?$skiptoken={}",
                index + 1
            );
            pages.insert(path, page(&["item"], Some(&next)));
        }
        assert!(matches!(
            list(resource, FixtureHttp { pages }).await,
            Err(Error::TooManyPages)
        ));
        for invalid in [
            format!("https://graph.microsoft.com/v1.0{resource}"),
            format!("https://graph.microsoft.com/v1.0{resource}?"),
        ] {
            assert!(matches!(
                list(resource, fixture(page(&[], Some(&invalid)))).await,
                Err(Error::InvalidNextLink)
            ));
        }
        for invalid in [
            "https://example.com/v1.0/me/calendars?$skiptoken=x",
            "https://graph.microsoft.com.evil/v1.0/me/calendars?$skiptoken=x",
            "https://graph.microsoft.com/v1.0.evil/me/calendars?$skiptoken=x",
            "https://graph.microsoft.com/v1.0/me/messages?$skiptoken=x",
            "https://graph.microsoft.com/v1.0/me/calendars/../messages?$skiptoken=x",
            "https://graph.microsoft.com/v1.0/me/calendars?$skiptoken=x#fragment",
            "",
        ] {
            assert!(matches!(
                list(resource, fixture(page(&[], Some(invalid)))).await,
                Err(Error::InvalidNextLink)
            ));
        }
    }
}

#[tokio::test]
async fn encodes_base64_calendar_ids_and_follows_graph_entra_next_link_variants() {
    let calendar_id = "AAMkAGVm+123//456==";
    let encoded_id = "AAMkAGVm%2B123%2F%2F456%3D%3D";
    let slash_encoded_id = "AAMkAGVm+123%2F%2F456==";
    let query = "startDateTime=2026-10-01T00%3A00%3A00%2B00%3A00&endDateTime=2026-11-01T00%3A00%3A00%2B00%3A00";
    let first_path = format!("/me/calendars/{encoded_id}/calendarView?{query}");

    // Each pair is (raw `@odata.nextLink` suffix from Graph, normalized path sent to HttpClient).
    let next_variants = [
        (
            format!("/me/calendars/{encoded_id}/calendarView?$skip=10"),
            format!("/me/calendars/{encoded_id}/calendarView?$skip=10"),
        ),
        (
            format!("/me/calendars('{calendar_id}')/calendarView?$skip=20"),
            format!("/me/calendars('{slash_encoded_id}')/calendarView?$skip=20"),
        ),
        (
            format!("/me/calendars('{encoded_id}')/calendarView?$skip=30"),
            format!("/me/calendars('{encoded_id}')/calendarView?$skip=30"),
        ),
        (
            format!("/me/calendars(%27{encoded_id}%27)/calendarView?$skip=40"),
            format!("/me/calendars(%27{encoded_id}%27)/calendarView?$skip=40"),
        ),
        (
            format!(
                "/users/48d31887-5fad-4d73-a9f5-3c356e68a038/calendars/{encoded_id}/calendarView?$skip=50"
            ),
            format!(
                "/users/48d31887-5fad-4d73-a9f5-3c356e68a038/calendars/{encoded_id}/calendarView?$skip=50"
            ),
        ),
        (
            format!(
                "/users('48d31887-5fad-4d73-a9f5-3c356e68a038')/calendars('{encoded_id}')/calendarView?$skip=60"
            ),
            format!(
                "/users('48d31887-5fad-4d73-a9f5-3c356e68a038')/calendars('{encoded_id}')/calendarView?$skip=60"
            ),
        ),
    ];

    let mut pages = HashMap::new();
    pages.insert(
        first_path,
        page(
            &["ev-0"],
            Some(&format!(
                "https://graph.microsoft.com/v1.0{}",
                next_variants[0].0
            )),
        ),
    );
    for (idx, (_, request_path)) in next_variants.iter().enumerate() {
        let next = next_variants
            .get(idx + 1)
            .map(|(link_suffix, _)| format!("https://graph.microsoft.com/v1.0{link_suffix}"));
        let id = format!("ev-{}", idx + 1);
        pages.insert(request_path.clone(), page(&[&id], next.as_deref()));
    }

    let client = OutlookCalendarClient::new(FixtureHttp { pages });
    let response = client
        .list_events(ListEventsRequest {
            calendar_id: calendar_id.into(),
            start_date_time: Some("2026-10-01T00:00:00Z".parse().unwrap()),
            end_date_time: Some("2026-11-01T00:00:00Z".parse().unwrap()),
            ..Default::default()
        })
        .await
        .unwrap();
    let ids: Vec<String> = response.value.into_iter().map(|e| e.id).collect();
    assert_eq!(
        ids,
        ["ev-0", "ev-1", "ev-2", "ev-3", "ev-4", "ev-5", "ev-6"]
    );

    // `create_event` also percent-encodes the calendar ID path segment.
    let create_client = OutlookCalendarClient::new(FixtureHttp {
        pages: HashMap::from([(
            format!("/me/calendars/{encoded_id}/events"),
            Ok(serde_json::to_vec(&json!({"id": "created-1"})).unwrap()),
        )]),
    });
    let created = create_client
        .create_event(CreateEventRequest {
            calendar_id: calendar_id.into(),
            event: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(created.id, "created-1");

    // `list_calendars` follows Entra `/users/{id}/calendars` and `/users('{id}')/calendars`.
    let cal_client = OutlookCalendarClient::new(FixtureHttp {
        pages: HashMap::from([
            (
                "/me/calendars".into(),
                page(
                    &["c-0"],
                    Some("https://graph.microsoft.com/v1.0/users/user-guid/calendars?$skip=10"),
                ),
            ),
            (
                "/users/user-guid/calendars?$skip=10".into(),
                page(
                    &["c-1"],
                    Some(
                        "https://graph.microsoft.com/v1.0/users('alice%40contoso.com')/calendars?$skip=20",
                    ),
                ),
            ),
            (
                "/users('alice%40contoso.com')/calendars?$skip=20".into(),
                page(&["c-2"], None),
            ),
        ]),
    });
    let calendars = cal_client.list_calendars().await.unwrap();
    let cal_ids: Vec<String> = calendars.value.into_iter().map(|c| c.id).collect();
    assert_eq!(cal_ids, ["c-0", "c-1", "c-2"]);
}

#[tokio::test]
async fn rejects_next_links_targeting_other_calendars_resources_or_traversal() {
    let calendar_id = "AAMk+123/456=";
    let encoded_id = "AAMk%2B123%2F456%3D";
    let query = "startDateTime=2026-10-01T00%3A00%3A00%2B00%3A00&endDateTime=2026-11-01T00%3A00%3A00%2B00%3A00";
    let first_path = format!("/me/calendars/{encoded_id}/calendarView?{query}");

    for invalid in [
        // Wrong calendar ID (slash or OData key syntax)
        "https://graph.microsoft.com/v1.0/me/calendars/other-cal/calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/me/calendars('other-cal')/calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/users('user-1')/calendars('other-cal')/calendarView?$skip=10",
        // Case mismatch in base64 calendar ID
        "https://graph.microsoft.com/v1.0/me/calendars('aamk%2B123%2F456%3D')/calendarView?$skip=10",
        // Wrong collection endpoint
        "https://graph.microsoft.com/v1.0/me/calendars/AAMk%2B123%2F456%3D/events?$skip=10",
        "https://graph.microsoft.com/v1.0/users('user-1')/messages?$skip=10",
        // Traversal / malformed user or path segments
        "https://graph.microsoft.com/v1.0/users/../me/calendars/AAMk%2B123%2F456%3D/calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/users('..')/calendars('AAMk%2B123%2F456%3D')/calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/users('a%2Fb')/calendars('AAMk%2B123%2F456%3D')/calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/users('')/calendars('AAMk%2B123%2F456%3D')/calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/me/calendars('AAMk%2B123%2F456%3D')/calendarView/?$skip=10",
        "https://graph.microsoft.com/v1.0/me/calendars('AAMk%2B123%2F456%3D')\\calendarView?$skip=10",
        // Empty path segments outside quoted calendar keys
        "https://graph.microsoft.com/v1.0//me/calendars('AAMk%2B123%2F456%3D')/calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/me//calendars('AAMk%2B123%2F456%3D')/calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/me/calendars('AAMk%2B123%2F456%3D')//calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/users/user-1//calendars('AAMk%2B123%2F456%3D')/calendarView?$skip=10",
        "https://graph.microsoft.com/v1.0/me/calendars//AAMk%2B123%2F456%3D/calendarView?$skip=10",
        // Non-ASCII boundary probe in OData key parser
        "https://graph.microsoft.com/v1.0/me/calendars(é)/calendarView?$skip=10",
    ] {
        let client = OutlookCalendarClient::new(FixtureHttp {
            pages: HashMap::from([(first_path.clone(), page(&["ev-0"], Some(invalid)))]),
        });
        let result = client
            .list_events(ListEventsRequest {
                calendar_id: calendar_id.into(),
                start_date_time: Some("2026-10-01T00:00:00Z".parse().unwrap()),
                end_date_time: Some("2026-11-01T00:00:00Z".parse().unwrap()),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(result, Err(Error::InvalidNextLink)),
            "expected InvalidNextLink for {invalid}, got {result:?}"
        );
    }
}

use anlg_analytics::{AnalyticsClient, AnalyticsOptOut, ToAnalyticsPayload};
use anlg_api_auth::AuthContext;
use axum::{
    Extension,
    extract::{Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;

use crate::state::AppState;
use crate::stripe::{
    create_trial_subscription, customer_has_subscription_history, get_or_create_customer,
    trial_subscription_idempotency_key,
};
use crate::trial::{Interval, StartTrialQuery, StartTrialResponse, TrialOffer, TrialOutcome};

#[utoipa::path(
    post,
    path = "/start-trial",
    params(StartTrialQuery),
    responses(
        (status = 200, description = "Trial started successfully", body = StartTrialResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "subscription",
)]
#[tracing::instrument(
    name = "subscription.start_trial",
    skip(state, query, auth, headers, analytics_opt_out),
    fields(anarlog.subsystem = "subscription")
)]
pub async fn start_trial(
    State(state): State<AppState>,
    Query(query): Query<StartTrialQuery>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
    analytics_opt_out: Option<Extension<AnalyticsOptOut>>,
) -> Response {
    let user_id = &auth.claims.sub;
    let analytics = state
        .config
        .analytics
        .as_deref()
        .filter(|_| analytics_opt_out.is_none());
    let device_fingerprint = super::device_fingerprint(&headers);

    let source = if device_fingerprint.is_some() {
        "desktop"
    } else {
        "web"
    };

    #[derive(Deserialize)]
    struct TrialReservation {
        reservation_id: String,
        reserved_until: String,
    }

    let mut reservations: Vec<TrialReservation> = match state
        .supabase
        .rpc(
            "reserve_pro_trial",
            &auth.token,
            Some(json!({
                "p_channel": "native",
                "p_device_fingerprint": device_fingerprint.as_deref(),
            })),
        )
        .await
    {
        Ok(v) => v,
        Err(e) => {
            return emit_and_respond(
                analytics,
                user_id,
                source,
                TrialOutcome::RpcError(e.to_string()),
            )
            .await;
        }
    };

    if reservations.len() != 1
        || chrono::DateTime::parse_from_rfc3339(&reservations[0].reserved_until).is_err()
        || uuid::Uuid::parse_str(&reservations[0].reservation_id).is_err()
    {
        return emit_and_respond(analytics, user_id, source, TrialOutcome::NotEligible).await;
    }
    let reservation_id = reservations
        .pop()
        .expect("reservation count was checked")
        .reservation_id;

    let mut saga = TrialSaga::Reserved;
    let outcome = loop {
        saga = match saga {
            TrialSaga::Reserved => {
                match get_or_create_customer(&state.supabase, &state.stripe, &auth.token, user_id)
                    .await
                {
                    Ok(Some(id)) => TrialSaga::Customer(id),
                    Ok(None) => TrialSaga::Release(TrialOutcome::CustomerError(
                        "customer not found".to_string(),
                    )),
                    Err(e) => TrialSaga::Release(TrialOutcome::CustomerError(e.to_string())),
                }
            }
            TrialSaga::Customer(customer_id) => {
                match customer_has_subscription_history(&state.stripe, &customer_id).await {
                    Ok(false) => TrialSaga::Eligible(customer_id),
                    Ok(true) => TrialSaga::Release(TrialOutcome::NotEligible),
                    Err(e) => TrialSaga::Release(TrialOutcome::StripeError(e.to_string())),
                }
            }
            TrialSaga::Eligible(customer_id) => match state
                .supabase
                .rpc::<Option<TrialOffer>>("get_pro_trial_offer", &auth.token, None)
                .await
            {
                Ok(offer) => {
                    TrialSaga::Offered(customer_id, offer.unwrap_or(TrialOffer::PersonalEmail))
                }
                Err(e) => TrialSaga::Release(TrialOutcome::RpcError(e.to_string())),
            },
            TrialSaga::Offered(customer_id, offer) => {
                let price_id = match query.interval {
                    Interval::Monthly => &state.config.stripe.stripe_monthly_price_id,
                    Interval::Yearly => &state.config.stripe.stripe_yearly_price_id,
                };
                match trial_subscription_idempotency_key(&reservation_id) {
                    Err(e) => TrialSaga::Release(TrialOutcome::StripeError(e.to_string())),
                    Ok(key) => match create_trial_subscription(
                        &state.stripe,
                        &customer_id,
                        price_id,
                        offer.days(),
                        key,
                    )
                    .await
                    {
                        Ok(trial_end) => TrialSaga::Retain(TrialOutcome::Started(
                            query.interval,
                            trial_end,
                            offer,
                        )),
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                reservation_id = %reservation_id,
                                "trial_subscription_create_failed_reservation_retained"
                            );
                            TrialSaga::Retain(TrialOutcome::StripeError(e.to_string()))
                        }
                    },
                }
            }
            TrialSaga::Retain(outcome) => break outcome,
            TrialSaga::Release(outcome) => {
                release_trial_reservation(&state, user_id, &reservation_id).await;
                break outcome;
            }
        };
    };

    emit_and_respond(analytics, user_id, source, outcome).await
}

enum TrialSaga {
    Reserved,
    Customer(String),
    Eligible(String),
    Offered(String, TrialOffer),
    Retain(TrialOutcome),
    Release(TrialOutcome),
}

async fn release_trial_reservation(state: &AppState, user_id: &str, reservation_id: &str) {
    if let Err(error) = state
        .supabase
        .admin_release_pro_trial_reservation(user_id, reservation_id)
        .await
    {
        tracing::warn!(%error, "release_trial_reservation_failed");
    }
}

async fn emit_and_respond<O>(
    analytics: Option<&AnalyticsClient>,
    user_id: &str,
    source: &str,
    outcome: O,
) -> Response
where
    O: IntoResponse + ToAnalyticsPayload,
{
    if let Some(analytics) = analytics {
        let mut payload = outcome.to_analytics_payload();
        payload.props.insert("source".to_string(), source.into());
        payload
            .groups
            .get_or_insert_default()
            .insert("account".to_string(), user_id.to_string());
        if let Err(e) = analytics.event(user_id, payload).await {
            tracing::warn!("analytics event error: {e}");
        }
        if let Some(props) = outcome.to_analytics_properties()
            && let Err(e) = analytics.set_properties(user_id, props).await
        {
            tracing::warn!("analytics set_properties error: {e}");
        }
    }
    outcome.into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anlg_analytics::{AnalyticsClientBuilder, AnalyticsOptOut};
    use anlg_api_auth::{AuthContext, Claims};
    use anlg_api_env::{LoopsEnv, StripeEnv, SupabaseEnv};
    use axum::{
        Extension,
        body::Body,
        http::{Method, Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    use crate::{SubscriptionConfig, billing_router};

    const USER_ID: &str = "00000000-0000-4000-8000-000000000501";

    async fn start_trial_events(usage_data_off: bool) -> Vec<Value> {
        let supabase = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/reserve_pro_trial"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&supabase)
            .await;
        let posthog = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&posthog)
            .await;
        let analytics = AnalyticsClientBuilder::default()
            .with_posthog_endpoint("test-key", posthog.uri())
            .build();
        let config = SubscriptionConfig::new(
            &SupabaseEnv {
                supabase_url: supabase.uri(),
                supabase_anon_key: "anon-key".to_string(),
                supabase_service_role_key: "service-role-key".to_string(),
            },
            &StripeEnv {
                stripe_secret_key: "sk_test_fake".to_string(),
                stripe_monthly_price_id: "price_monthly".to_string(),
                stripe_yearly_price_id: "price_yearly".to_string(),
            },
            &LoopsEnv {
                loops_key: "loops-key".to_string(),
            },
        )
        .with_analytics(Arc::new(analytics));

        let mut router = billing_router(config).layer(Extension(AuthContext {
            token: "user-token".to_string(),
            claims: Claims {
                sub: USER_ID.to_string(),
                email: None,
                entitlements: Vec::new(),
                subscription_status: None,
                trial_end: None,
                has_payment_method: None,
                referral_extension: None,
            },
        }));
        if usage_data_off {
            router = router.layer(Extension(AnalyticsOptOut));
        }
        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/start-trial")
                    .header("x-device-fingerprint", "device-fingerprint")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        posthog
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn desktop_trial_events_are_keyed_on_the_account_not_the_device() {
        let events = start_trial_events(false).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"], "trial_skipped");
        assert_eq!(events[0]["$distinct_id"], USER_ID);
        assert_eq!(events[0]["properties"]["source"], "desktop");
        assert_eq!(events[0]["properties"]["$groups"]["account"], USER_ID);
    }

    #[tokio::test]
    async fn trial_starts_with_usage_data_off_send_no_analytics() {
        assert!(start_trial_events(true).await.is_empty());
    }

    #[tokio::test]
    async fn customer_lookup_failure_releases_the_trial_reservation() {
        const RESERVATION_ID: &str = "00000000-0000-4000-8000-000000000502";
        let supabase = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/reserve_pro_trial"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "reservation_id": RESERVATION_ID,
                "reserved_until": "2026-12-21T00:00:00Z",
            }])))
            .mount(&supabase)
            .await;
        Mock::given(method("GET"))
            .and(path("/auth/v1/user"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&supabase)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/release_pro_trial_reservation"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(null)))
            .expect(1)
            .mount(&supabase)
            .await;
        let config = SubscriptionConfig::new(
            &SupabaseEnv {
                supabase_url: supabase.uri(),
                supabase_anon_key: "anon-key".to_string(),
                supabase_service_role_key: "service-role-key".to_string(),
            },
            &StripeEnv {
                stripe_secret_key: "sk_test_fake".to_string(),
                stripe_monthly_price_id: "price_monthly".to_string(),
                stripe_yearly_price_id: "price_yearly".to_string(),
            },
            &LoopsEnv {
                loops_key: "loops-key".to_string(),
            },
        );
        let response = billing_router(config)
            .layer(Extension(AuthContext {
                token: "user-token".to_string(),
                claims: Claims {
                    sub: USER_ID.to_string(),
                    email: None,
                    entitlements: Vec::new(),
                    subscription_status: None,
                    trial_end: None,
                    has_payment_method: None,
                    referral_extension: None,
                },
            }))
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/start-trial")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let released = supabase
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|request| request.url.path() == "/rest/v1/rpc/release_pro_trial_reservation")
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&released.body).unwrap(),
            json!({ "p_user_id": USER_ID, "p_reservation_id": RESERVATION_ID })
        );
    }
}

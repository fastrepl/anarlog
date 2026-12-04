use std::sync::Arc;

use anlg_api_auth::AuthContext;
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::future::BoxFuture;
use hickory_resolver::{Resolver, proto::rr::RData};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::state::AppState;
use anlg_api_error::error_response;

const TXT_RECORD_LABEL: &str = "_anarlog-challenge";
const TXT_VALUE_PREFIX: &str = "anarlog-domain-verification=";

/// Resolves a DNS name to its TXT record values, or None when DNS could not answer.
pub(crate) type TxtLookup =
    Arc<dyn Fn(String) -> BoxFuture<'static, Option<Vec<String>>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct DomainState {
    app: AppState,
    txt_lookup: TxtLookup,
}

pub(crate) fn router(app: AppState, txt_lookup: TxtLookup) -> Router {
    Router::new()
        .route(
            "/workspaces/{workspace_id}/domains/verify",
            post(verify_domain),
        )
        .with_state(DomainState { app, txt_lookup })
}

pub(crate) fn system_txt_lookup() -> TxtLookup {
    Arc::new(|name| {
        Box::pin(async move {
            let resolver = match Resolver::builder_tokio().and_then(|builder| builder.build()) {
                Ok(resolver) => resolver,
                Err(error) => {
                    tracing::warn!(%error, "dns_resolver_unavailable");
                    return None;
                }
            };
            match resolver.txt_lookup(name).await {
                Ok(lookup) => Some(
                    lookup
                        .answers()
                        .iter()
                        .filter_map(|record| match &record.data {
                            RData::TXT(txt) => Some(
                                txt.txt_data
                                    .iter()
                                    .map(|chunk| String::from_utf8_lossy(chunk))
                                    .collect(),
                            ),
                            _ => None,
                        })
                        .collect(),
                ),
                Err(error) if error.is_no_records_found() => Some(Vec::new()),
                Err(error) => {
                    tracing::warn!(%error, "dns_txt_lookup_failed");
                    None
                }
            }
        })
    })
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct VerifyDomainRequest {
    pub domain: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DomainStatus {
    Unverified,
    PendingReview,
    Verified,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VerifyDomainResponse {
    pub domain: String,
    pub status: DomainStatus,
    pub txt_record_name: String,
    pub txt_record_value: String,
}

#[derive(Debug, Deserialize)]
struct ClaimRow {
    domain: String,
    status: DomainStatus,
    verification_token: String,
}

#[derive(Debug, Deserialize)]
struct VerifiedRow {
    status: DomainStatus,
}

#[utoipa::path(
    post,
    path = "/workspaces/{workspace_id}/domains/verify",
    params(("workspace_id" = String, Path, description = "Workspace ID")),
    request_body(content = VerifyDomainRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "Current verification state of the domain claim", body = VerifyDomainResponse),
        (status = 400, description = "The domain cannot be claimed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not allowed to manage this workspace's domains"),
        (status = 409, description = "Another workspace already verified this domain"),
        (status = 502, description = "Directory service unavailable"),
        (status = 503, description = "DNS lookup failed; retry later"),
    ),
    tag = "subscription",
)]
pub async fn verify_domain(
    State(state): State<DomainState>,
    Extension(auth): Extension<AuthContext>,
    Path(workspace_id): Path<Uuid>,
    Json(request): Json<VerifyDomainRequest>,
) -> Response {
    let claim = match state
        .app
        .supabase
        .rpc::<Vec<ClaimRow>>(
            "claim_workspace_domain",
            &auth.token,
            Some(json!({
                "p_workspace_id": workspace_id,
                "p_domain": request.domain,
            })),
        )
        .await
    {
        Ok(rows) => rows.into_iter().next(),
        Err(error) => {
            let message = error.to_string();
            let code = |code: &str| message.contains(&format!("\"code\":\"{code}\""));
            if code("42501") {
                return error_response(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    "not allowed to manage this workspace's domains",
                );
            }
            if code("23505") {
                return domain_in_use();
            }
            if code("22023") || code("23514") {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_domain",
                    "this domain cannot be claimed",
                );
            }
            tracing::warn!(%error, "workspace_domain_claim_failed");
            return directory_unavailable();
        }
    };
    let Some(claim) = claim else {
        return directory_unavailable();
    };

    let txt_record_name = format!("{TXT_RECORD_LABEL}.{}", claim.domain);
    let txt_record_value = format!("{TXT_VALUE_PREFIX}{}", claim.verification_token);
    let mut status = claim.status;

    let published = if status == DomainStatus::Verified {
        false
    } else {
        let Some(records) = (state.txt_lookup)(format!("{txt_record_name}.")).await else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "dns_unavailable",
                "could not look up the domain's DNS records, try again",
            );
        };
        records.iter().any(|value| value.trim() == txt_record_value)
    };
    if published {
        match state
            .app
            .supabase
            .admin_rpc::<_, Vec<VerifiedRow>>(
                "mark_workspace_domain_verified",
                &json!({
                    "p_workspace_id": workspace_id,
                    "p_domain": claim.domain,
                    "p_verification_token": claim.verification_token,
                }),
            )
            .await
        {
            Ok(rows) => {
                if let Some(row) = rows.into_iter().next() {
                    status = row.status;
                }
            }
            Err(error) if error.to_string().contains("23505") => return domain_in_use(),
            Err(error) => {
                tracing::warn!(%error, "workspace_domain_verification_failed");
                return directory_unavailable();
            }
        }
    }

    Json(VerifyDomainResponse {
        domain: claim.domain,
        status,
        txt_record_name,
        txt_record_value,
    })
    .into_response()
}

fn domain_in_use() -> Response {
    error_response(
        StatusCode::CONFLICT,
        "domain_in_use",
        "another workspace already verified this domain",
    )
}

fn directory_unavailable() -> Response {
    error_response(
        StatusCode::BAD_GATEWAY,
        "directory_unavailable",
        "directory service unavailable",
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anlg_api_auth::{AuthContext, Claims};
    use anlg_api_env::{LoopsEnv, StripeEnv, SupabaseEnv};
    use axum::{
        Extension,
        body::{Body, to_bytes},
        http::{Method, Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_partial_json, header, method, path},
    };

    use super::{TxtLookup, router};
    use crate::{SubscriptionConfig, state::AppState};

    const WORKSPACE: &str = "00000000-0000-4000-8000-000000000501";

    fn app(server: &MockServer, published: &'static [&'static str]) -> axum::Router {
        app_with_lookup(
            server,
            Arc::new(move |name| {
                let records = if name == "_anarlog-challenge.acme.example." {
                    published.iter().map(|value| value.to_string()).collect()
                } else {
                    Vec::new()
                };
                Box::pin(async move { Some(records) })
            }),
        )
    }

    fn app_with_lookup(server: &MockServer, lookup: TxtLookup) -> axum::Router {
        let config = SubscriptionConfig::new(
            &SupabaseEnv {
                supabase_url: server.uri(),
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
        router(AppState::new(config), lookup).layer(Extension(AuthContext {
            token: "user-token".to_string(),
            claims: Claims {
                sub: "00000000-0000-4000-8000-000000000502".to_string(),
                email: None,
                entitlements: Vec::new(),
                subscription_status: None,
                trial_end: None,
                has_payment_method: None,
                referral_extension: None,
            },
        }))
    }

    async fn mount_claim(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/claim_workspace_domain"))
            .and(header("authorization", "Bearer user-token"))
            .and(body_partial_json(json!({
                "p_workspace_id": WORKSPACE,
                "p_domain": "acme.example",
            })))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    fn unverified_claim() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!([{
            "workspace_id": WORKSPACE,
            "domain": "acme.example",
            "status": "unverified",
            "verification_token": "0123abcd",
        }]))
    }

    async fn verify(app: axum::Router) -> (StatusCode, Value) {
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/workspaces/{WORKSPACE}/domains/verify"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"domain": "acme.example"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn verifies_a_claim_once_its_txt_record_is_published() {
        let server = MockServer::start().await;
        mount_claim(&server, unverified_claim()).await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/mark_workspace_domain_verified"))
            .and(header("authorization", "Bearer service-role-key"))
            .and(body_partial_json(json!({
                "p_workspace_id": WORKSPACE,
                "p_domain": "acme.example",
                "p_verification_token": "0123abcd",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "workspace_id": WORKSPACE,
                "domain": "acme.example",
                "status": "verified",
            }])))
            .expect(1)
            .mount(&server)
            .await;

        let (status, body) = verify(app(
            &server,
            &["v=spf1 -all", "anarlog-domain-verification=0123abcd"],
        ))
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "verified");
    }

    #[tokio::test]
    async fn keeps_a_claim_unverified_until_the_txt_record_matches() {
        let server = MockServer::start().await;
        mount_claim(&server, unverified_claim()).await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/mark_workspace_domain_verified"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(0)
            .mount(&server)
            .await;

        let (status, body) = verify(app(&server, &["anarlog-domain-verification=other"])).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "domain": "acme.example",
                "status": "unverified",
                "txt_record_name": "_anarlog-challenge.acme.example",
                "txt_record_value": "anarlog-domain-verification=0123abcd",
            })
        );
    }

    #[tokio::test]
    async fn rejects_domains_that_cannot_be_claimed() {
        let server = MockServer::start().await;
        mount_claim(
            &server,
            ResponseTemplate::new(400).set_body_json(json!({
                "code": "22023",
                "message": "public email domains cannot be claimed",
            })),
        )
        .await;

        let (status, body) = verify(app(&server, &[])).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "invalid_domain");
    }

    #[tokio::test]
    async fn asks_for_a_retry_when_dns_cannot_answer() {
        let server = MockServer::start().await;
        mount_claim(&server, unverified_claim()).await;
        Mock::given(method("POST"))
            .and(path("/rest/v1/rpc/mark_workspace_domain_verified"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(0)
            .mount(&server)
            .await;

        let (status, body) = verify(app_with_lookup(
            &server,
            Arc::new(|_| Box::pin(async { None })),
        ))
        .await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "dns_unavailable");
    }

    #[tokio::test]
    async fn rejects_malformed_domains_whatever_they_contain() {
        let server = MockServer::start().await;
        mount_claim(
            &server,
            ResponseTemplate::new(400).set_body_json(json!({
                "code": "23514",
                "details": "Failing row contains (acme-23505.example)",
                "message": "new row violates check constraint",
            })),
        )
        .await;

        let (status, body) = verify(app(&server, &[])).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "invalid_domain");
    }

    #[tokio::test]
    async fn reports_a_domain_another_workspace_verified() {
        let server = MockServer::start().await;
        mount_claim(
            &server,
            ResponseTemplate::new(409).set_body_json(json!({
                "code": "23505",
                "message": "email domain is already used by another workspace",
            })),
        )
        .await;

        let (status, body) = verify(app(&server, &[])).await;

        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "domain_in_use");
    }
}

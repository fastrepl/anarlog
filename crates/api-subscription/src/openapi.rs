use utoipa::OpenApi;

use crate::routes::{
    CanStartTrialReason, CanStartTrialResponse, DeleteAccountResponse, DomainStatus, Interval,
    StartTrialReason, StartTrialResponse, VerifyDomainRequest, VerifyDomainResponse,
};

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::routes::rpc::can_start_trial,
        crate::routes::billing::start_trial,
        crate::routes::account::delete_account,
        crate::routes::domain::verify_domain,
    ),
    components(
        schemas(
            CanStartTrialResponse,
            CanStartTrialReason,
            StartTrialResponse,
            StartTrialReason,
            Interval,
            DeleteAccountResponse,
            VerifyDomainRequest,
            VerifyDomainResponse,
            DomainStatus,
        )
    ),
    tags(
        (name = "subscription", description = "Subscription and trial management")
    )
)]
struct ApiDoc;

pub fn openapi() -> utoipa::openapi::OpenApi {
    ApiDoc::openapi()
}

use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{Error, Result};
use crate::validation::secure_or_local_url;

const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(11 * 60);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReserveAttachmentBackupRequest {
    pub attachment_ref: String,
    pub version_ref: String,
    pub ciphertext_size_bytes: u64,
    pub format_version: i16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReservedAttachmentBackup {
    pub object_id: String,
    pub object_key: String,
    pub object_state: String,
    pub ciphertext_size_bytes: u64,
    pub format_version: i16,
    pub ciphertext_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GrantAttachmentBackupUploadRequest {
    pub object_key: String,
    pub ciphertext_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentBackupUploadGrant {
    pub object_id: String,
    pub object_key: String,
    pub object_state: String,
    pub ciphertext_size_bytes: u64,
    pub ciphertext_sha256: String,
    pub format_version: i16,
    pub upload_expires_at: Option<String>,
    pub upload_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FinalizedAttachmentBackup {
    pub object_key: String,
    pub object_state: String,
    pub was_finalized: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PromoteAttachmentBackupRequest {
    pub object_key: String,
    pub expected_current_object_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PromotedAttachmentBackup {
    pub current_object_key: String,
    pub current_version_ref: String,
    pub current_ciphertext_sha256: String,
    pub displaced_object_key: Option<String>,
    pub was_promoted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CurrentAttachmentBackup {
    pub version_ref: String,
    pub object_key: String,
    pub ciphertext_sha256: String,
    pub ciphertext_size_bytes: u64,
    pub format_version: i16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentBackupDownload {
    pub object_id: String,
    pub object_key: String,
    pub ciphertext_size_bytes: u64,
    pub ciphertext_sha256: String,
    pub format_version: i16,
    pub signed_url: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentBackupDeleteRequest {
    pub object_key: String,
    pub attachment_ref: String,
    pub version_ref: String,
    pub delete_request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledAttachmentBackupDelete {
    pub object_key: String,
    pub attachment_ref: String,
    pub version_ref: String,
    pub delete_request_id: String,
    pub delete_fence_id: String,
    pub delete_generation: i64,
    pub delete_not_before: String,
}

pub fn is_dependency_appeared(error: &Error) -> bool {
    matches!(
        error,
        Error::Gateway { status: 409, code } if code == "attachment_backup_dependency_appeared"
    )
}

pub fn is_delete_cancelled(error: &Error) -> bool {
    matches!(
        error,
        Error::Gateway { status: 409, code } if code == "attachment_backup_delete_cancelled"
    )
}

pub fn is_delete_too_late(error: &Error) -> bool {
    matches!(
        error,
        Error::Gateway { status: 409, code } if code == "attachment_backup_delete_too_late"
    )
}

pub fn is_backup_not_found(error: &Error) -> bool {
    matches!(
        error,
        Error::Gateway { status: 404, code } if code == "attachment_backup_not_found"
    )
}

#[derive(Clone)]
pub struct AttachmentBackupClient {
    base_url: Url,
    access_token: String,
    client: reqwest::Client,
}

impl AttachmentBackupClient {
    pub fn new(api_base_url: &str, access_token: impl Into<String>) -> Result<Self> {
        let normalized = if api_base_url.ends_with('/') {
            api_base_url.to_string()
        } else {
            format!("{api_base_url}/")
        };
        let base_url = Url::parse(&normalized).map_err(|_| Error::InvalidDownloadUrl)?;
        if !secure_or_local_url(&base_url) {
            return Err(Error::InvalidDownloadUrl);
        }
        let client = anlg_http::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(Error::Download)?;
        Ok(Self {
            base_url,
            access_token: access_token.into(),
            client,
        })
    }

    pub async fn reserve(
        &self,
        body: &ReserveAttachmentBackupRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReservedAttachmentBackup> {
        self.request_json(
            reqwest::Method::POST,
            "sync/attachment-backups/reserve",
            Some(body),
            REQUEST_TIMEOUT,
            cancellation,
        )
        .await
    }

    pub async fn grant_upload(
        &self,
        body: &GrantAttachmentBackupUploadRequest,
        cancellation: &CancellationToken,
    ) -> Result<AttachmentBackupUploadGrant> {
        self.request_json(
            reqwest::Method::POST,
            "sync/attachment-backups/upload-grant",
            Some(body),
            REQUEST_TIMEOUT,
            cancellation,
        )
        .await
    }

    pub async fn finalize(
        &self,
        object_key: &str,
        cancellation: &CancellationToken,
    ) -> Result<FinalizedAttachmentBackup> {
        self.request_json(
            reqwest::Method::POST,
            "sync/attachment-backups/finalize",
            Some(&serde_json::json!({ "objectKey": object_key })),
            FINALIZE_TIMEOUT,
            cancellation,
        )
        .await
    }

    pub async fn promote(
        &self,
        body: &PromoteAttachmentBackupRequest,
        cancellation: &CancellationToken,
    ) -> Result<PromotedAttachmentBackup> {
        self.request_json(
            reqwest::Method::PUT,
            "sync/attachment-backups/head",
            Some(body),
            REQUEST_TIMEOUT,
            cancellation,
        )
        .await
    }

    pub async fn head(
        &self,
        attachment_ref: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<CurrentAttachmentBackup>> {
        let mut url = self
            .base_url
            .join("sync/attachment-backups/head/")
            .map_err(|_| Error::InvalidDownloadUrl)?;
        url.path_segments_mut()
            .map_err(|_| Error::InvalidDownloadUrl)?
            .pop_if_empty()
            .push(attachment_ref);
        match self
            .send_json::<(), CurrentAttachmentBackup>(
                reqwest::Method::GET,
                url,
                None,
                REQUEST_TIMEOUT,
                cancellation,
            )
            .await
        {
            Ok(current) => Ok(Some(current)),
            Err(Error::Gateway { status: 404, .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn download(
        &self,
        object_key: &str,
        cancellation: &CancellationToken,
    ) -> Result<AttachmentBackupDownload> {
        self.request_json(
            reqwest::Method::POST,
            "sync/attachment-backups/download",
            Some(&serde_json::json!({ "objectKey": object_key })),
            REQUEST_TIMEOUT,
            cancellation,
        )
        .await
    }

    pub async fn schedule_delete(
        &self,
        body: &AttachmentBackupDeleteRequest,
        cancellation: &CancellationToken,
    ) -> Result<Option<ScheduledAttachmentBackupDelete>> {
        match self
            .request_json::<_, ScheduledAttachmentBackupDelete>(
                reqwest::Method::POST,
                "sync/attachment-backups/delete",
                Some(body),
                REQUEST_TIMEOUT,
                cancellation,
            )
            .await
        {
            Ok(scheduled) => Ok(Some(scheduled)),
            Err(Error::Gateway { status: 404, .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn cancel_delete(
        &self,
        body: &AttachmentBackupDeleteRequest,
        cancellation: &CancellationToken,
    ) -> Result<AttachmentBackupDeleteRequest> {
        match self
            .request_json::<_, AttachmentBackupDeleteRequest>(
                reqwest::Method::POST,
                "sync/attachment-backups/delete/cancel",
                Some(body),
                REQUEST_TIMEOUT,
                cancellation,
            )
            .await
        {
            Ok(cancelled) => Ok(cancelled),
            Err(Error::Gateway { status: 404, code }) if code == "attachment_backup_not_found" => {
                Err(Error::Gateway { status: 404, code })
            }
            Err(Error::Gateway { status: 404, .. }) => Err(Error::Gateway {
                status: 503,
                code: "attachment_backup_cancel_unavailable".to_string(),
            }),
            Err(error) => Err(error),
        }
    }

    async fn request_json<B: Serialize, T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<T> {
        let url = self
            .base_url
            .join(path)
            .map_err(|_| Error::InvalidDownloadUrl)?;
        self.send_json(method, url, body, timeout, cancellation)
            .await
    }

    async fn send_json<B: Serialize, T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        url: Url,
        body: Option<&B>,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<T> {
        let mut builder = self
            .client
            .request(method, url)
            .timeout(timeout)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", self.access_token),
            );
        if let Some(body) = body {
            let serialized = serde_json::to_vec(body).map_err(|_| Error::InvalidMetadata)?;
            builder = builder
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(serialized);
        }

        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(Error::Cancelled),
            response = builder.send() => response.map_err(Error::Download)?,
        };
        let status = response.status();
        let bytes = read_bounded_body(response, cancellation).await?;
        if !status.is_success() {
            return Err(Error::Gateway {
                status: status.as_u16(),
                code: parse_error_code(&bytes),
            });
        }
        if bytes.is_empty() {
            return Err(Error::Gateway {
                status: 502,
                code: "empty_response".to_string(),
            });
        }
        serde_json::from_slice(&bytes).map_err(|_| Error::Gateway {
            status: 502,
            code: "invalid_json".to_string(),
        })
    }
}

async fn read_bounded_body(
    response: reqwest::Response,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        return Err(Error::Gateway {
            status: 502,
            code: "response_too_large".to_string(),
        });
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(next) = tokio::select! {
        _ = cancellation.cancelled() => return Err(Error::Cancelled),
        next = stream.next() => next,
    } {
        let chunk = next.map_err(Error::Download)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(Error::Gateway {
                status: 502,
                code: "response_too_large".to_string(),
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parse_error_code(bytes: &[u8]) -> String {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return "request_failed".to_string();
    };
    value
        .get("error")
        .and_then(|err| err.get("code"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("code").and_then(serde_json::Value::as_str))
        .unwrap_or("request_failed")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_gateway_delete_conflict_codes() {
        assert!(is_dependency_appeared(&Error::Gateway {
            status: 409,
            code: "attachment_backup_dependency_appeared".to_string(),
        }));
        assert!(is_delete_cancelled(&Error::Gateway {
            status: 409,
            code: "attachment_backup_delete_cancelled".to_string(),
        }));
        assert!(is_delete_too_late(&Error::Gateway {
            status: 409,
            code: "attachment_backup_delete_too_late".to_string(),
        }));
        assert!(is_backup_not_found(&Error::Gateway {
            status: 404,
            code: "attachment_backup_not_found".to_string(),
        }));
        assert!(!is_backup_not_found(&Error::Gateway {
            status: 404,
            code: "request_failed".to_string(),
        }));
        assert!(!is_dependency_appeared(&Error::Gateway {
            status: 500,
            code: "attachment_backup_dependency_appeared".to_string(),
        }));
    }
}

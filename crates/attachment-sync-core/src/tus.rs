use std::future::Future;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::cache::{MAX_RANGE_BYTES, read_range, valid_sha256};
use crate::error::{Error, Result};
use crate::validation::{
    FORMAT_VERSION, MAX_CIPHERTEXT_BYTES, MAX_PLAINTEXT_BYTES, private_object_id,
    secure_or_local_url, validate_uuid_v4,
};

pub const TUS_RESUMABLE_VERSION: &str = "1.0.0";
pub const TUS_CHUNK_SIZE: u64 = MAX_RANGE_BYTES;
pub const PRIVATE_ATTACHMENT_BUCKET: &str = "attachment-backups";
pub const PRIVATE_ATTACHMENT_CONTENT_TYPE: &str = "application/octet-stream";
pub const SHARED_ATTACHMENT_BUCKET: &str = "shared-note-attachments";
pub const TUS_RETRY_DELAYS_MS: &[u64] = &[0, 3_000, 5_000, 10_000, 20_000];
const UPLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone)]
pub struct TusUploadConfig {
    pub chunk_size: u64,
    pub retry_delays: Vec<Duration>,
}

impl Default for TusUploadConfig {
    fn default() -> Self {
        Self {
            chunk_size: TUS_CHUNK_SIZE,
            retry_delays: TUS_RETRY_DELAYS_MS
                .iter()
                .copied()
                .map(Duration::from_millis)
                .collect(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PrivateAttachmentUpload<'a> {
    pub object_key: &'a str,
    pub signed_upload_token: &'a str,
    pub ciphertext_sha256: &'a str,
    pub ciphertext_size_bytes: u64,
    pub supabase_url: &'a str,
}

#[derive(Debug, Clone)]
pub struct SharedAttachmentUpload<'a> {
    pub object_key: &'a str,
    pub signed_upload_token: &'a str,
    pub content_type: &'a str,
    pub sha256: &'a str,
    pub size_bytes: u64,
    pub supabase_url: &'a str,
}

pub fn tus_endpoint(supabase_url: &str) -> Result<Url> {
    let parsed = Url::parse(supabase_url).map_err(|_| Error::InvalidUploadUrl)?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
        || !secure_or_local_url(&parsed)
    {
        return Err(Error::InvalidUploadUrl);
    }

    if let Some(host) = parsed.host_str()
        && let Some(project_id) = host.strip_suffix(".supabase.co")
        && !project_id.is_empty()
        && !project_id.contains('.')
    {
        return Url::parse(&format!(
            "https://{project_id}.storage.supabase.co/storage/v1/upload/resumable"
        ))
        .map_err(|_| Error::InvalidUploadUrl);
    }

    parsed
        .join("/storage/v1/upload/resumable")
        .map_err(|_| Error::InvalidUploadUrl)
}

pub fn signed_tus_endpoint(supabase_url: &str) -> Result<Url> {
    let mut url = tus_endpoint(supabase_url)?;
    let path = format!("{}/sign", url.path().trim_end_matches('/'));
    url.set_path(&path);
    Ok(url)
}

pub fn validate_signed_upload_token(token: &str) -> Result<()> {
    if token.is_empty() || token.len() > 8192 || token.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(Error::InvalidUploadGrant);
    }
    Ok(())
}

pub fn validate_private_object_key(object_key: &str) -> Result<()> {
    private_object_id(object_key).map(|_| ())
}

pub fn validate_shared_object_key(object_key: &str) -> Result<()> {
    let mut parts = object_key.split('/');
    let owner = parts.next().ok_or(Error::InvalidMetadata)?;
    let share = parts.next().ok_or(Error::InvalidMetadata)?;
    let filename = parts.next().ok_or(Error::InvalidMetadata)?;
    if parts.next().is_some() {
        return Err(Error::InvalidMetadata);
    }
    validate_uuid_v4(owner)?;
    validate_uuid_v4(share)?;
    let attachment_id = filename
        .strip_suffix(".sna1")
        .ok_or(Error::InvalidMetadata)?;
    validate_uuid_v4(attachment_id)?;
    Ok(())
}

pub fn is_safe_shared_content_type(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 255
        || value != value.to_ascii_lowercase().trim()
        || matches!(
            value,
            "text/html"
                | "image/svg+xml"
                | "application/xhtml+xml"
                | "application/xml"
                | "text/xml"
                | "application/javascript"
                | "text/javascript"
        )
    {
        return false;
    }
    let Some((kind, subtype)) = value.split_once('/') else {
        return false;
    };
    if subtype.contains('/') || kind.is_empty() || subtype.is_empty() {
        return false;
    }
    let valid_part = |part: &str| {
        part.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                )
        })
    };
    valid_part(kind) && valid_part(subtype)
}

pub fn encode_tus_metadata(entries: &[(&str, &str)]) -> String {
    entries
        .iter()
        .map(|(key, value)| format!("{key} {}", STANDARD.encode(value.as_bytes())))
        .collect::<Vec<_>>()
        .join(",")
}

pub async fn upload_private_attachment_from_path(
    request: &PrivateAttachmentUpload<'_>,
    source_path: &Path,
    cancellation: &CancellationToken,
    on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
) -> Result<String> {
    upload_private_attachment_with_config(
        request,
        &TusUploadConfig::default(),
        cancellation,
        on_progress,
        |start, end| {
            read_range(
                source_path.to_path_buf(),
                start,
                end,
                request.ciphertext_size_bytes,
            )
        },
    )
    .await
}

pub async fn upload_private_attachment_with_config<F, Fut>(
    request: &PrivateAttachmentUpload<'_>,
    config: &TusUploadConfig,
    cancellation: &CancellationToken,
    on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    read_chunk: F,
) -> Result<String>
where
    F: Fn(u64, u64) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    validate_private_object_key(request.object_key)?;
    validate_signed_upload_token(request.signed_upload_token)?;
    if !valid_sha256(request.ciphertext_sha256) {
        return Err(Error::InvalidMetadata);
    }
    if request.ciphertext_size_bytes == 0 {
        return Err(Error::InvalidMetadata);
    }
    if request.ciphertext_size_bytes > MAX_CIPHERTEXT_BYTES {
        return Err(Error::AttachmentTooLarge {
            size_bytes: request.ciphertext_size_bytes,
            max_bytes: MAX_CIPHERTEXT_BYTES,
        });
    }
    let endpoint = signed_tus_endpoint(request.supabase_url)?;
    let custom_metadata = serde_json::json!({
        "formatVersion": FORMAT_VERSION,
        "ciphertextSha256": request.ciphertext_sha256,
    })
    .to_string();
    let upload_metadata = encode_tus_metadata(&[
        ("bucketName", PRIVATE_ATTACHMENT_BUCKET),
        ("objectName", request.object_key),
        ("contentType", PRIVATE_ATTACHMENT_CONTENT_TYPE),
        ("cacheControl", "0"),
        ("metadata", &custom_metadata),
    ]);
    upload_signed_tus(
        &endpoint,
        request.signed_upload_token,
        request.ciphertext_size_bytes,
        &upload_metadata,
        config,
        cancellation,
        on_progress,
        read_chunk,
    )
    .await?;
    Ok(request.object_key.to_string())
}

pub async fn upload_shared_attachment_from_path(
    request: &SharedAttachmentUpload<'_>,
    source_path: &Path,
    cancellation: &CancellationToken,
    on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
) -> Result<String> {
    upload_shared_attachment_with_config(
        request,
        &TusUploadConfig::default(),
        cancellation,
        on_progress,
        |start, end| read_range(source_path.to_path_buf(), start, end, request.size_bytes),
    )
    .await
}

pub async fn upload_shared_attachment_with_config<F, Fut>(
    request: &SharedAttachmentUpload<'_>,
    config: &TusUploadConfig,
    cancellation: &CancellationToken,
    on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    read_chunk: F,
) -> Result<String>
where
    F: Fn(u64, u64) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    validate_shared_object_key(request.object_key)?;
    validate_signed_upload_token(request.signed_upload_token)?;
    if !valid_sha256(request.sha256) || !is_safe_shared_content_type(request.content_type) {
        return Err(Error::InvalidMetadata);
    }
    if request.size_bytes == 0 {
        return Err(Error::InvalidMetadata);
    }
    if request.size_bytes > MAX_PLAINTEXT_BYTES {
        return Err(Error::AttachmentTooLarge {
            size_bytes: request.size_bytes,
            max_bytes: MAX_PLAINTEXT_BYTES,
        });
    }
    let endpoint = signed_tus_endpoint(request.supabase_url)?;
    let custom_metadata = serde_json::json!({
        "plaintextSha256": request.sha256,
    })
    .to_string();
    let upload_metadata = encode_tus_metadata(&[
        ("bucketName", SHARED_ATTACHMENT_BUCKET),
        ("objectName", request.object_key),
        ("contentType", request.content_type),
        ("cacheControl", "0"),
        ("metadata", &custom_metadata),
    ]);
    upload_signed_tus(
        &endpoint,
        request.signed_upload_token,
        request.size_bytes,
        &upload_metadata,
        config,
        cancellation,
        on_progress,
        read_chunk,
    )
    .await?;
    Ok(request.object_key.to_string())
}

#[allow(clippy::too_many_arguments)]
async fn upload_signed_tus<F, Fut>(
    endpoint: &Url,
    signed_upload_token: &str,
    total_size: u64,
    upload_metadata: &str,
    config: &TusUploadConfig,
    cancellation: &CancellationToken,
    on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    read_chunk: F,
) -> Result<()>
where
    F: Fn(u64, u64) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    let chunk_size = config.chunk_size.clamp(1, MAX_RANGE_BYTES);
    let client = reqwest::Client::builder()
        .timeout(UPLOAD_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(Error::Upload)?;

    let mut upload_url: Option<Url> = None;
    let mut offset = 0_u64;
    let mut attempt = 0_usize;

    loop {
        if cancellation.is_cancelled() {
            return Err(Error::Cancelled);
        }

        let step = if let Some(ref target_url) = upload_url {
            patch_next_chunk(
                &client,
                target_url,
                signed_upload_token,
                offset,
                total_size,
                chunk_size,
                cancellation,
                &read_chunk,
            )
            .await
            .map(|new_offset| (None, new_offset))
        } else {
            create_upload(
                &client,
                endpoint,
                signed_upload_token,
                total_size,
                chunk_size,
                upload_metadata,
                cancellation,
                &read_chunk,
            )
            .await
            .map(|(location, new_offset)| (Some(location), new_offset))
        };

        match step {
            Ok((created_url, new_offset)) => {
                attempt = 0;
                if let Some(url) = created_url {
                    upload_url = Some(url);
                }
                if new_offset > total_size || (new_offset < offset) {
                    return Err(Error::UploadFailed {
                        status: 502,
                        message: "server returned invalid Upload-Offset".to_string(),
                    });
                }
                offset = new_offset;
                if let Some(callback) = on_progress {
                    callback(offset, total_size);
                }
                if offset == total_size {
                    return Ok(());
                }
            }
            Err(error) if is_retryable_tus_error(&error) && attempt < config.retry_delays.len() => {
                let delay = config.retry_delays[attempt];
                attempt += 1;
                if !delay.is_zero() {
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = cancellation.cancelled() => return Err(Error::Cancelled),
                    }
                }
                if let Some(ref target_url) = upload_url
                    && let Ok(remote_offset) =
                        probe_upload_offset(&client, target_url, signed_upload_token, cancellation)
                            .await
                    && remote_offset <= total_size
                {
                    offset = remote_offset;
                    if offset == total_size {
                        if let Some(callback) = on_progress {
                            callback(offset, total_size);
                        }
                        return Ok(());
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn create_upload<F, Fut>(
    client: &reqwest::Client,
    endpoint: &Url,
    signed_upload_token: &str,
    total_size: u64,
    chunk_size: u64,
    upload_metadata: &str,
    cancellation: &CancellationToken,
    read_chunk: &F,
) -> Result<(Url, u64)>
where
    F: Fn(u64, u64) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    let first_end = total_size.min(chunk_size);
    let first_chunk = tokio::select! {
        _ = cancellation.cancelled() => return Err(Error::Cancelled),
        chunk = read_chunk(0, first_end) => chunk?,
    };
    if first_chunk.len() as u64 != first_end {
        return Err(Error::InvalidRange);
    }

    let response = tokio::select! {
        _ = cancellation.cancelled() => return Err(Error::Cancelled),
        response = client
            .post(endpoint.clone())
            .header("Tus-Resumable", TUS_RESUMABLE_VERSION)
            .header("x-signature", signed_upload_token)
            .header("Upload-Length", total_size.to_string())
            .header("Upload-Metadata", upload_metadata)
            .header("Content-Type", "application/offset+octet-stream")
            .body(first_chunk)
            .send() => response.map_err(Error::Upload)?,
    };

    let status = response.status();
    if !status.is_success() {
        return Err(Error::UploadFailed {
            status: status.as_u16(),
            message: status
                .canonical_reason()
                .unwrap_or("upload creation failed")
                .to_string(),
        });
    }

    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(Error::InvalidUploadUrl)?;
    let upload_url = resolve_same_origin(endpoint, location)?;
    let offset = parse_upload_offset(response.headers())?.unwrap_or(0);
    Ok((upload_url, offset))
}

#[allow(clippy::too_many_arguments)]
async fn patch_next_chunk<F, Fut>(
    client: &reqwest::Client,
    upload_url: &Url,
    signed_upload_token: &str,
    offset: u64,
    total_size: u64,
    chunk_size: u64,
    cancellation: &CancellationToken,
    read_chunk: &F,
) -> Result<u64>
where
    F: Fn(u64, u64) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    let end = (offset + chunk_size).min(total_size);
    let expected_len = end - offset;
    let chunk = tokio::select! {
        _ = cancellation.cancelled() => return Err(Error::Cancelled),
        chunk = read_chunk(offset, end) => chunk?,
    };
    if chunk.len() as u64 != expected_len {
        return Err(Error::InvalidRange);
    }

    let response = tokio::select! {
        _ = cancellation.cancelled() => return Err(Error::Cancelled),
        response = client
            .patch(upload_url.clone())
            .header("Tus-Resumable", TUS_RESUMABLE_VERSION)
            .header("x-signature", signed_upload_token)
            .header("Upload-Offset", offset.to_string())
            .header("Content-Type", "application/offset+octet-stream")
            .body(chunk)
            .send() => response.map_err(Error::Upload)?,
    };

    let status = response.status();
    if !status.is_success() {
        return Err(Error::UploadFailed {
            status: status.as_u16(),
            message: status
                .canonical_reason()
                .unwrap_or("upload patch failed")
                .to_string(),
        });
    }

    let new_offset =
        parse_upload_offset(response.headers())?.ok_or_else(|| Error::UploadFailed {
            status: 502,
            message: "missing Upload-Offset header".to_string(),
        })?;
    if new_offset <= offset {
        return Err(Error::UploadFailed {
            status: 502,
            message: "Upload-Offset did not advance".to_string(),
        });
    }
    Ok(new_offset)
}

async fn probe_upload_offset(
    client: &reqwest::Client,
    upload_url: &Url,
    signed_upload_token: &str,
    cancellation: &CancellationToken,
) -> Result<u64> {
    let response = tokio::select! {
        _ = cancellation.cancelled() => return Err(Error::Cancelled),
        response = client
            .head(upload_url.clone())
            .header("Tus-Resumable", TUS_RESUMABLE_VERSION)
            .header("x-signature", signed_upload_token)
            .send() => response.map_err(Error::Upload)?,
    };
    if !response.status().is_success() {
        return Err(Error::UploadFailed {
            status: response.status().as_u16(),
            message: "failed to probe TUS offset".to_string(),
        });
    }
    parse_upload_offset(response.headers())?.ok_or_else(|| Error::UploadFailed {
        status: 502,
        message: "missing Upload-Offset header on HEAD".to_string(),
    })
}

fn resolve_same_origin(base: &Url, location: &str) -> Result<Url> {
    let resolved = base.join(location).map_err(|_| Error::InvalidUploadUrl)?;
    if !resolved.username().is_empty()
        || resolved.password().is_some()
        || resolved.scheme() != base.scheme()
        || resolved.host_str() != base.host_str()
        || resolved.port_or_known_default() != base.port_or_known_default()
    {
        return Err(Error::InvalidUploadUrl);
    }
    Ok(resolved)
}

fn parse_upload_offset(headers: &reqwest::header::HeaderMap) -> Result<Option<u64>> {
    let Some(value) = headers.get("upload-offset") else {
        return Ok(None);
    };
    let text = value.to_str().map_err(|_| Error::UploadFailed {
        status: 502,
        message: "invalid Upload-Offset header".to_string(),
    })?;
    let parsed = text
        .trim()
        .parse::<u64>()
        .map_err(|_| Error::UploadFailed {
            status: 502,
            message: "invalid Upload-Offset integer".to_string(),
        })?;
    Ok(Some(parsed))
}

fn is_retryable_tus_error(error: &Error) -> bool {
    match error {
        Error::Upload(_) => true,
        Error::UploadFailed { status, .. } => matches!(*status, 408 | 409 | 423 | 429 | 500..=599),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    const USER_ID: &str = "11111111-1111-4111-8111-111111111111";
    const OBJECT_ID: &str = "22222222-2222-4222-8222-222222222222";
    const SHARE_ID: &str = "33333333-3333-4333-8333-333333333333";

    #[test]
    fn derives_hosted_and_local_signed_tus_endpoints() {
        assert_eq!(
            signed_tus_endpoint("https://projref.supabase.co")
                .unwrap()
                .as_str(),
            "https://projref.storage.supabase.co/storage/v1/upload/resumable/sign"
        );
        assert_eq!(
            signed_tus_endpoint("http://127.0.0.1:54321")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:54321/storage/v1/upload/resumable/sign"
        );
        assert!(signed_tus_endpoint("http://insecure.example.com").is_err());
    }

    #[test]
    fn rejects_unsafe_shared_content_types_and_invalid_tokens() {
        assert!(is_safe_shared_content_type("image/png"));
        assert!(is_safe_shared_content_type("application/pdf"));
        assert!(!is_safe_shared_content_type("text/html"));
        assert!(!is_safe_shared_content_type("image/svg+xml"));
        assert!(!is_safe_shared_content_type("Image/PNG"));
        assert!(validate_signed_upload_token("").is_err());
        assert!(validate_signed_upload_token("bad\ntoken").is_err());
        assert!(validate_signed_upload_token("signed-token-123").is_ok());
    }

    #[derive(Default)]
    struct MockTusState {
        received: Vec<u8>,
        headers_seen: Vec<(String, HashMap<String, String>)>,
        fail_first_patch: bool,
        fail_after_storing_patch_at: Option<usize>,
    }

    async fn spawn_mock_tus_server(state: Arc<Mutex<MockTusState>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let state = state.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = socket.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head.lines();
                    let req_line = lines.next().unwrap_or("");
                    let mut req_parts = req_line.split_whitespace();
                    let method = req_parts.next().unwrap_or("").to_string();
                    let mut headers = HashMap::new();
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                    let content_len = headers
                        .get("content-length")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    let mut body = buf[header_end + 4..].to_vec();
                    while body.len() < content_len {
                        let n = socket.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&tmp[..n]);
                    }
                    body.truncate(content_len);

                    let response = {
                        let mut guard = state.lock().unwrap();
                        guard.headers_seen.push((method.clone(), headers.clone()));
                        match method.as_str() {
                            "POST" => {
                                guard.received.extend_from_slice(&body);
                                let offset = guard.received.len();
                                format!(
                                    "HTTP/1.1 201 Created\r\nLocation: /storage/v1/upload/resumable/session-1\r\nUpload-Offset: {offset}\r\nTus-Resumable: 1.0.0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                )
                            }
                            "PATCH" => {
                                if guard.fail_first_patch {
                                    guard.fail_first_patch = false;
                                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                                } else {
                                    let expected_offset = headers
                                        .get("upload-offset")
                                        .and_then(|v| v.parse::<usize>().ok())
                                        .unwrap_or(usize::MAX);
                                    if expected_offset == guard.received.len() {
                                        guard.received.extend_from_slice(&body);
                                        let offset = guard.received.len();
                                        if guard.fail_after_storing_patch_at == Some(offset) {
                                            guard.fail_after_storing_patch_at = None;
                                            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                                        } else {
                                            format!(
                                                "HTTP/1.1 204 No Content\r\nUpload-Offset: {offset}\r\nTus-Resumable: 1.0.0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                            )
                                        }
                                    } else {
                                        "HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                                    }
                                }
                            }
                            "HEAD" => {
                                let offset = guard.received.len();
                                format!(
                                    "HTTP/1.1 200 OK\r\nUpload-Offset: {offset}\r\nTus-Resumable: 1.0.0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                )
                            }
                            _ => "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        }
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn uploads_chunked_private_attachment_with_tus_resume_after_transient_error() {
        let state = Arc::new(Mutex::new(MockTusState {
            fail_first_patch: true,
            ..Default::default()
        }));
        let base_url = spawn_mock_tus_server(state.clone()).await;
        let payload = b"0123456789abcdefghij".to_vec();
        let object_key = format!("{USER_ID}/{OBJECT_ID}.anb1");
        let progress = Arc::new(Mutex::new(Vec::new()));
        let progress_sink = progress.clone();
        let callback = move |sent: u64, total: u64| {
            progress_sink.lock().unwrap().push((sent, total));
        };

        let uploaded = upload_private_attachment_with_config(
            &PrivateAttachmentUpload {
                object_key: &object_key,
                signed_upload_token: "signed-token",
                ciphertext_sha256: &"a".repeat(64),
                ciphertext_size_bytes: payload.len() as u64,
                supabase_url: &base_url,
            },
            &TusUploadConfig {
                chunk_size: 8,
                retry_delays: vec![Duration::ZERO, Duration::from_millis(1)],
            },
            &CancellationToken::new(),
            Some(&callback),
            |start, end| {
                let slice = payload[start as usize..end as usize].to_vec();
                async move { Ok(slice) }
            },
        )
        .await
        .unwrap();

        assert_eq!(uploaded, object_key);
        let guard = state.lock().unwrap();
        assert_eq!(guard.received, payload);
        assert_eq!(guard.headers_seen[0].0, "POST");
        assert_eq!(
            guard.headers_seen[0]
                .1
                .get("x-signature")
                .map(String::as_str),
            Some("signed-token")
        );
        assert!(!guard.headers_seen[0].1.contains_key("authorization"));
        assert!(guard.headers_seen.iter().any(|(m, _)| m == "HEAD"));
        assert_eq!(*progress.lock().unwrap(), vec![(8, 20), (16, 20), (20, 20)]);
    }

    #[tokio::test]
    async fn uploads_shared_attachment_and_enforces_512_mib_ceiling() {
        let state = Arc::new(Mutex::new(MockTusState::default()));
        let base_url = spawn_mock_tus_server(state.clone()).await;
        let object_key = format!("{USER_ID}/{SHARE_ID}/{OBJECT_ID}.sna1");

        let oversized = upload_shared_attachment_with_config(
            &SharedAttachmentUpload {
                object_key: &object_key,
                signed_upload_token: "signed-token",
                content_type: "image/png",
                sha256: &"b".repeat(64),
                size_bytes: MAX_PLAINTEXT_BYTES + 1,
                supabase_url: &base_url,
            },
            &TusUploadConfig::default(),
            &CancellationToken::new(),
            None,
            |_, _| async { Ok(Vec::new()) },
        )
        .await;
        assert!(matches!(oversized, Err(Error::AttachmentTooLarge { .. })));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        let bytes = b"png-bytes".to_vec();
        std::fs::write(&path, &bytes).unwrap();
        let uploaded = upload_shared_attachment_from_path(
            &SharedAttachmentUpload {
                object_key: &object_key,
                signed_upload_token: "signed-token",
                content_type: "image/png",
                sha256: &"b".repeat(64),
                size_bytes: bytes.len() as u64,
                supabase_url: &base_url,
            },
            &path,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(uploaded, object_key);
        assert_eq!(state.lock().unwrap().received, bytes);
    }

    #[tokio::test]
    async fn completes_tus_upload_when_recovery_head_reports_full_length() {
        let payload = b"0123456789abcdefghij".to_vec();
        let state = Arc::new(Mutex::new(MockTusState {
            fail_after_storing_patch_at: Some(payload.len()),
            ..Default::default()
        }));
        let base_url = spawn_mock_tus_server(state.clone()).await;
        let object_key = format!("{USER_ID}/{OBJECT_ID}.anb1");
        let progress = Arc::new(Mutex::new(Vec::new()));
        let progress_sink = progress.clone();
        let callback = move |sent: u64, total: u64| {
            progress_sink.lock().unwrap().push((sent, total));
        };

        let uploaded = upload_private_attachment_with_config(
            &PrivateAttachmentUpload {
                object_key: &object_key,
                signed_upload_token: "signed-token",
                ciphertext_sha256: &"a".repeat(64),
                ciphertext_size_bytes: payload.len() as u64,
                supabase_url: &base_url,
            },
            &TusUploadConfig {
                chunk_size: 8,
                retry_delays: vec![Duration::ZERO, Duration::from_millis(1)],
            },
            &CancellationToken::new(),
            Some(&callback),
            |start, end| {
                let slice = payload[start as usize..end as usize].to_vec();
                async move { Ok(slice) }
            },
        )
        .await
        .unwrap();

        assert_eq!(uploaded, object_key);
        let guard = state.lock().unwrap();
        assert_eq!(guard.received, payload);
        let methods: Vec<&str> = guard
            .headers_seen
            .iter()
            .map(|(method, _)| method.as_str())
            .collect();
        assert_eq!(methods, vec!["POST", "PATCH", "PATCH", "HEAD"]);
        assert_eq!(*progress.lock().unwrap(), vec![(8, 20), (16, 20), (20, 20)]);
    }

    #[tokio::test]
    async fn cancels_tus_upload_while_waiting_on_read_chunk() {
        let state = Arc::new(Mutex::new(MockTusState::default()));
        let base_url = spawn_mock_tus_server(state.clone()).await;
        let object_key = format!("{USER_ID}/{OBJECT_ID}.anb1");

        // Cancel during initial chunk read in create_upload.
        let initial_cancel = CancellationToken::new();
        let cancel_trigger = initial_cancel.clone();
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel();
        let first_started = Arc::new(Mutex::new(Some(first_started_tx)));
        let canceller = tokio::spawn(async move {
            let _ = first_started_rx.await;
            cancel_trigger.cancel();
        });
        let first_result = upload_private_attachment_with_config(
            &PrivateAttachmentUpload {
                object_key: &object_key,
                signed_upload_token: "signed-token",
                ciphertext_sha256: &"a".repeat(64),
                ciphertext_size_bytes: 16,
                supabase_url: &base_url,
            },
            &TusUploadConfig {
                chunk_size: 8,
                retry_delays: vec![],
            },
            &initial_cancel,
            None,
            move |_start, _end| {
                if let Some(tx) = first_started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                std::future::pending::<Result<Vec<u8>>>()
            },
        )
        .await;
        canceller.await.unwrap();
        assert!(matches!(first_result, Err(Error::Cancelled)));

        // Cancel during subsequent chunk read in patch_next_chunk.
        let patch_cancel = CancellationToken::new();
        let cancel_trigger = patch_cancel.clone();
        let (patch_started_tx, patch_started_rx) = tokio::sync::oneshot::channel();
        let patch_started = Arc::new(Mutex::new(Some(patch_started_tx)));
        let canceller = tokio::spawn(async move {
            let _ = patch_started_rx.await;
            cancel_trigger.cancel();
        });
        let patch_result = upload_private_attachment_with_config(
            &PrivateAttachmentUpload {
                object_key: &object_key,
                signed_upload_token: "signed-token",
                ciphertext_sha256: &"a".repeat(64),
                ciphertext_size_bytes: 16,
                supabase_url: &base_url,
            },
            &TusUploadConfig {
                chunk_size: 8,
                retry_delays: vec![],
            },
            &patch_cancel,
            None,
            move |start, end| {
                let patch_started = patch_started.clone();
                async move {
                    if start == 0 {
                        Ok(vec![b'x'; (end - start) as usize])
                    } else {
                        if let Some(tx) = patch_started.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        std::future::pending::<Result<Vec<u8>>>().await
                    }
                }
            },
        )
        .await;
        canceller.await.unwrap();
        assert!(matches!(patch_result, Err(Error::Cancelled)));
    }
}

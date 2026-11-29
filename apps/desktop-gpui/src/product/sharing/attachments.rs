//! Shared-note attachment metadata matching, blind reference derivation, TipTap JSON
//! attachment ID rewriting (`add_shared_attachment_ids` / `restore_local_attachment_ids`), and
//! viewer attribute hydration (`apps/desktop/src/session-sharing/attachments.ts`).

use std::collections::{HashMap, VecDeque};

use anlg_attachment_sync_core::valid_sha256;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::product::cloud::shared_view::SharedNoteAttachment;

const MAX_SHARED_ATTACHMENT_BYTES: u64 = anlg_e2ee::ATTACHMENT_BLOB_MAX_PLAINTEXT_BYTES;

/// Local session attachment metadata evaluated for owner share publishing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionShareAttachment {
    pub id: String,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub source_type: String,
    pub source_id: String,
    pub cloud_sync_enabled: bool,
    pub cloud_object_key: String,
    pub local_present: bool,
}

pub fn normalize_shared_content_type(value: &str) -> String {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        normalized
    }
}

pub fn meets_attachment_backup_requirement(attachment: &SessionShareAttachment) -> bool {
    attachment.source_type == "session_audio"
        || (attachment.cloud_sync_enabled && !attachment.cloud_object_key.is_empty())
}

pub fn is_attachment_shareable(attachment: &SessionShareAttachment) -> bool {
    attachment.local_present
        && meets_attachment_backup_requirement(attachment)
        && attachment.size_bytes > 0
        && attachment.size_bytes <= MAX_SHARED_ATTACHMENT_BYTES
        && valid_sha256(&attachment.sha256)
}

pub fn attachment_metadata_matches(
    local: &SessionShareAttachment,
    shared: &SharedNoteAttachment,
) -> bool {
    local.filename == shared.filename
        && normalize_shared_content_type(&local.content_type) == shared.content_type
        && local.size_bytes == shared.size_bytes
        && local.sha256 == shared.sha256
}

/// Maps local attachment IDs to published shared attachment IDs by metadata, consuming each
/// local attachment at most once so duplicate files map 1-to-1.
pub fn match_shared_attachments_to_local(
    local_attachments: &[SessionShareAttachment],
    shared_attachments: &[SharedNoteAttachment],
) -> HashMap<String, String> {
    let mut remaining: Vec<&SessionShareAttachment> = local_attachments.iter().collect();
    let mut local_to_shared = HashMap::new();
    for shared in shared_attachments {
        if let Some(index) = remaining
            .iter()
            .position(|local| attachment_metadata_matches(local, shared))
        {
            let local = remaining.remove(index);
            local_to_shared.insert(local.id.clone(), shared.id.clone());
        }
    }
    local_to_shared
}

/// Derives the server blind `attachmentRef` and `versionRef` for a shared attachment upload.
pub fn derive_shared_attachment_refs(
    share_id: &str,
    attachment: &SessionShareAttachment,
) -> (String, String) {
    let content_type = normalize_shared_content_type(&attachment.content_type);
    let attachment_ref = derive_blind_ref(&format!(
        "anarlog-shared-attachment-v1\0{share_id}\0{}",
        attachment.id
    ));
    let version_ref = derive_blind_ref(&format!(
        "anarlog-shared-attachment-version-v1\0{share_id}\0{}\0{}\0{}\0{}\0{content_type}",
        attachment.id, attachment.sha256, attachment.size_bytes, attachment.filename
    ));
    (attachment_ref, version_ref)
}

fn derive_blind_ref(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Rewrites `image` and `fileAttachment` nodes in a local TipTap document so published snapshots
/// carry only `sharedAttachmentId` (or `{}` when unshared) instead of local file identifiers.
pub fn add_shared_attachment_ids(
    document: &Value,
    local_attachments: &[SessionShareAttachment],
    local_to_shared: &HashMap<String, String>,
) -> Value {
    let source_to_shared = map_local_sources_to_shared(local_attachments, local_to_shared);
    map_document_node(document, &source_to_shared)
}

/// Restores local `attachmentId` and preserved local node attrs from a shared TipTap document
/// (e.g. when merging web edits back into the owner's local note).
pub fn restore_local_attachment_ids(
    document: &Value,
    local_document: &Value,
    local_attachments: &[SessionShareAttachment],
    local_to_shared: &HashMap<String, String>,
) -> Result<Value, String> {
    let source_to_shared = map_local_sources_to_shared(local_attachments, local_to_shared);
    let mut shared_to_source = HashMap::with_capacity(source_to_shared.len());
    for (source_id, shared_id) in &source_to_shared {
        shared_to_source.insert(shared_id.clone(), source_id.clone());
    }
    let mut local_attrs = HashMap::new();
    collect_local_attachment_attrs(local_document, &source_to_shared, &mut local_attrs);
    restore_document_node(document, &shared_to_source, &mut local_attrs)
}

/// Hydrates `{name, mimeType, size}` on `fileAttachment` nodes and `alt` on `image` nodes from
/// the shared note's `attachments_json` manifest for read-only shared views.
pub fn hydrate_shared_attachment_attrs(
    body: &Value,
    attachments: &[SharedNoteAttachment],
) -> Value {
    let manifest: HashMap<&str, &SharedNoteAttachment> = attachments
        .iter()
        .map(|attachment| (attachment.id.as_str(), attachment))
        .collect();
    hydrate_node(body, &manifest)
}

fn hydrate_node(value: &Value, manifest: &HashMap<&str, &SharedNoteAttachment>) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| hydrate_node(item, manifest))
                .collect(),
        ),
        Value::Object(node) => {
            let mut out = Map::with_capacity(node.len());
            for (key, child) in node {
                if key == "content" {
                    out.insert(key.clone(), hydrate_node(child, manifest));
                } else {
                    out.insert(key.clone(), child.clone());
                }
            }
            if let Some(shared_id) = node
                .get("attrs")
                .and_then(|attrs| attrs.get("sharedAttachmentId"))
                .and_then(Value::as_str)
                && let Some(attachment) = manifest.get(shared_id)
                && let Some(attrs) = out.get_mut("attrs").and_then(Value::as_object_mut)
            {
                match node.get("type").and_then(Value::as_str) {
                    Some("image") => {
                        attrs.insert("alt".into(), json!(attachment.filename));
                    }
                    Some("fileAttachment") => {
                        attrs.insert("name".into(), json!(attachment.filename));
                        attrs.insert("mimeType".into(), json!(attachment.content_type));
                        attrs.insert("size".into(), json!(attachment.size_bytes));
                    }
                    _ => {}
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn map_local_sources_to_shared(
    local_attachments: &[SessionShareAttachment],
    local_to_shared: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut source_to_shared = HashMap::new();
    for attachment in local_attachments {
        if attachment.source_type == "session_audio" {
            continue;
        }
        if let Some(shared_id) = local_to_shared.get(&attachment.id) {
            let local_ref = if attachment.source_id.is_empty() {
                &attachment.id
            } else {
                &attachment.source_id
            };
            source_to_shared.insert(local_ref.clone(), shared_id.clone());
        }
    }
    source_to_shared
}

fn map_document_node(value: &Value, source_to_shared: &HashMap<String, String>) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| map_document_node(item, source_to_shared))
                .collect(),
        ),
        Value::Object(node) => {
            let mut mapped = Map::with_capacity(node.len());
            for (key, child) in node {
                if key == "attrs" {
                    mapped.insert(key.clone(), child.clone());
                } else {
                    mapped.insert(key.clone(), map_document_node(child, source_to_shared));
                }
            }
            let node_type = node.get("type").and_then(Value::as_str);
            if matches!(node_type, Some("image" | "fileAttachment"))
                && let Some(attrs) = node.get("attrs").and_then(Value::as_object)
            {
                let next_attrs =
                    if let Some(local_id) = attrs.get("attachmentId").and_then(Value::as_str) {
                        match source_to_shared.get(local_id) {
                            Some(shared_id) => json!({ "sharedAttachmentId": shared_id }),
                            None => json!({}),
                        }
                    } else if let Some(shared_id) =
                        attrs.get("sharedAttachmentId").and_then(Value::as_str)
                    {
                        json!({ "sharedAttachmentId": shared_id })
                    } else {
                        json!({})
                    };
                mapped.insert("attrs".into(), next_attrs);
            }
            Value::Object(mapped)
        }
        other => other.clone(),
    }
}

fn collect_local_attachment_attrs(
    value: &Value,
    source_to_shared: &HashMap<String, String>,
    attrs_out: &mut HashMap<(String, String), VecDeque<Map<String, Value>>>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_local_attachment_attrs(item, source_to_shared, attrs_out);
            }
        }
        Value::Object(node) => {
            if let Some(node_type) = node.get("type").and_then(Value::as_str)
                && matches!(node_type, "image" | "fileAttachment")
                && let Some(attrs) = node.get("attrs").and_then(Value::as_object)
                && let Some(attachment_id) = attrs.get("attachmentId").and_then(Value::as_str)
                && let Some(shared_id) = source_to_shared.get(attachment_id)
            {
                attrs_out
                    .entry((node_type.to_owned(), shared_id.clone()))
                    .or_default()
                    .push_back(attrs.clone());
            }
            for (key, child) in node {
                if key != "attrs" {
                    collect_local_attachment_attrs(child, source_to_shared, attrs_out);
                }
            }
        }
        _ => {}
    }
}

fn restore_document_node(
    value: &Value,
    shared_to_source: &HashMap<String, String>,
    local_attrs: &mut HashMap<(String, String), VecDeque<Map<String, Value>>>,
) -> Result<Value, String> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| restore_document_node(item, shared_to_source, local_attrs))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(node) => {
            let mut mapped = Map::with_capacity(node.len());
            for (key, child) in node {
                if key == "attrs" {
                    mapped.insert(key.clone(), child.clone());
                } else {
                    mapped.insert(
                        key.clone(),
                        restore_document_node(child, shared_to_source, local_attrs)?,
                    );
                }
            }
            if let Some(node_type) = node.get("type").and_then(Value::as_str)
                && matches!(node_type, "image" | "fileAttachment" | "clip")
                && let Some(attrs) = node.get("attrs").and_then(Value::as_object)
                && let Some(shared_id) = attrs.get("sharedAttachmentId").and_then(Value::as_str)
            {
                let local_id = shared_to_source
                    .get(shared_id)
                    .ok_or_else(|| "Shared attachment is unavailable locally".to_owned())?;
                let mut next_attrs = local_attrs
                    .get_mut(&(node_type.to_owned(), shared_id.to_owned()))
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_default();
                next_attrs.remove("sharedAttachmentId");
                next_attrs.insert("attachmentId".into(), json!(local_id));
                mapped.insert("attrs".into(), Value::Object(next_attrs));
            }
            Ok(Value::Object(mapped))
        }
        other => Ok(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_attachment(
        id: &str,
        source_type: &str,
        source_id: &str,
        filename: &str,
        content_type: &str,
        sha256: &str,
    ) -> SessionShareAttachment {
        SessionShareAttachment {
            id: id.into(),
            filename: filename.into(),
            content_type: content_type.into(),
            size_bytes: 2048,
            sha256: sha256.into(),
            source_type: source_type.into(),
            source_id: source_id.into(),
            cloud_sync_enabled: true,
            cloud_object_key: "owner/obj.anb1".into(),
            local_present: true,
        }
    }

    #[test]
    fn add_and_restore_shared_attachment_ids_round_trip_and_preserve_local_attrs() {
        let sha_img = "a".repeat(64);
        let sha_pdf = "b".repeat(64);
        let sha_aud = "c".repeat(64);
        let locals = vec![
            local_attachment(
                "att-img",
                "note_upload",
                "photo.png",
                "photo.png",
                "image/png",
                &sha_img,
            ),
            local_attachment(
                "att-pdf",
                "note_upload",
                "deck.pdf",
                "deck.pdf",
                "application/pdf",
                &sha_pdf,
            ),
            local_attachment(
                "att-aud",
                "session_audio",
                "primary",
                "audio.ogg",
                "audio/ogg",
                &sha_aud,
            ),
        ];
        let shared = vec![
            SharedNoteAttachment {
                id: "11111111-1111-4111-8111-111111111111".into(),
                filename: "photo.png".into(),
                content_type: "image/png".into(),
                size_bytes: 2048,
                sha256: sha_img.clone(),
            },
            SharedNoteAttachment {
                id: "22222222-2222-4222-8222-222222222222".into(),
                filename: "audio.ogg".into(),
                content_type: "audio/ogg".into(),
                size_bytes: 2048,
                sha256: sha_aud.clone(),
            },
        ];
        let local_to_shared = match_shared_attachments_to_local(&locals, &shared);
        assert_eq!(
            local_to_shared.get("att-img").map(String::as_str),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(
            local_to_shared.get("att-aud").map(String::as_str),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert!(!local_to_shared.contains_key("att-pdf"));

        let local_doc = json!({
            "type": "doc",
            "content": [
                {
                    "type": "image",
                    "attrs": { "attachmentId": "photo.png", "alt": "Whiteboard", "width": 640 }
                },
                {
                    "type": "fileAttachment",
                    "attrs": { "attachmentId": "deck.pdf", "name": "deck.pdf", "size": 2048 }
                }
            ]
        });

        let published = add_shared_attachment_ids(&local_doc, &locals, &local_to_shared);
        assert_eq!(
            published["content"][0]["attrs"],
            json!({ "sharedAttachmentId": "11111111-1111-4111-8111-111111111111" })
        );
        assert_eq!(published["content"][1]["attrs"], json!({}));

        // Hydrate viewer attrs from the shared manifest.
        let hydrated = hydrate_shared_attachment_attrs(
            &json!({
                "type": "doc",
                "content": [
                    {
                        "type": "image",
                        "attrs": { "sharedAttachmentId": "11111111-1111-4111-8111-111111111111" }
                    },
                    {
                        "type": "fileAttachment",
                        "attrs": { "sharedAttachmentId": "22222222-2222-4222-8222-222222222222" }
                    }
                ]
            }),
            &shared,
        );
        assert_eq!(hydrated["content"][0]["attrs"]["alt"], "photo.png");
        assert_eq!(hydrated["content"][1]["attrs"]["name"], "audio.ogg");
        assert_eq!(hydrated["content"][1]["attrs"]["mimeType"], "audio/ogg");
        assert_eq!(hydrated["content"][1]["attrs"]["size"], 2048);

        // Restore local IDs preserving original attrs (`alt`, `width`).
        let restored =
            restore_local_attachment_ids(&published, &local_doc, &locals, &local_to_shared)
                .unwrap();
        assert_eq!(
            restored["content"][0]["attrs"],
            json!({ "attachmentId": "photo.png", "alt": "Whiteboard", "width": 640 })
        );

        // Unknown sharedAttachmentId fails closed.
        let unknown = json!({
            "type": "doc",
            "content": [{
                "type": "image",
                "attrs": { "sharedAttachmentId": "99999999-9999-4999-8999-999999999999" }
            }]
        });
        assert!(
            restore_local_attachment_ids(&unknown, &local_doc, &locals, &local_to_shared).is_err()
        );
    }
}

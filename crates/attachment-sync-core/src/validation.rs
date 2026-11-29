use std::path::{Component, Path};

use anlg_e2ee::{AttachmentBlobPlaintextMetadata, WorkspaceKey};
use uuid::{Uuid, Version};

use crate::cache::valid_sha256;
use crate::error::{Error, Result};

pub const FORMAT_VERSION: i16 = 1;
pub const MAX_PLAINTEXT_BYTES: u64 = anlg_e2ee::ATTACHMENT_BLOB_MAX_PLAINTEXT_BYTES;
pub const MAX_ATTACHMENT_BYTES: u64 = MAX_PLAINTEXT_BYTES;
pub const MAX_CIPHERTEXT_BYTES: u64 = 545_259_520;

pub fn validate_attachment_size(size_bytes: u64) -> Result<()> {
    if size_bytes == 0 {
        return Err(Error::InvalidMetadata);
    }
    if size_bytes > MAX_ATTACHMENT_BYTES {
        return Err(Error::AttachmentTooLarge {
            size_bytes,
            max_bytes: MAX_ATTACHMENT_BYTES,
        });
    }
    Ok(())
}

pub fn validate_plaintext_size(value: i64) -> Result<u64> {
    let value = u64::try_from(value).map_err(|_| Error::InvalidMetadata)?;
    if value > MAX_PLAINTEXT_BYTES {
        return Err(Error::AttachmentTooLarge {
            size_bytes: value,
            max_bytes: MAX_PLAINTEXT_BYTES,
        });
    }
    Ok(value)
}

pub fn validate_ciphertext_size(size_bytes: u64) -> Result<()> {
    if size_bytes == 0 {
        return Err(Error::InvalidMetadata);
    }
    if size_bytes > MAX_CIPHERTEXT_BYTES {
        return Err(Error::AttachmentTooLarge {
            size_bytes,
            max_bytes: MAX_CIPHERTEXT_BYTES,
        });
    }
    Ok(())
}

pub fn plaintext_metadata(
    sha256: &str,
    size_bytes: i64,
) -> Result<AttachmentBlobPlaintextMetadata> {
    let size_bytes = validate_plaintext_size(size_bytes)?;
    if !valid_sha256(sha256) {
        return Err(Error::InvalidMetadata);
    }
    AttachmentBlobPlaintextMetadata::from_hex(size_bytes, sha256).map_err(Into::into)
}

pub fn attachment_backup_refs(
    key: &WorkspaceKey,
    workspace_id: &str,
    attachment_id: &str,
    plaintext: &AttachmentBlobPlaintextMetadata,
) -> Result<(String, String)> {
    Ok((
        key.blind_attachment_backup_ref(workspace_id, attachment_id)?,
        key.blind_attachment_backup_version_ref(workspace_id, attachment_id, plaintext)?,
    ))
}

pub fn validate_attachment_relative_path(source_type: &str, relative_path: &str) -> Result<()> {
    let components = Path::new(relative_path).components().collect::<Vec<_>>();
    let valid = if source_type == "session_audio" {
        matches!(
            components.as_slice(),
            [Component::Normal(name)]
                if matches!(name.to_str(), Some("audio.mp3" | "audio.wav" | "audio.ogg"))
        )
    } else {
        matches!(
            components.as_slice(),
            [Component::Normal(directory), Component::Normal(filename)]
                if directory == &std::ffi::OsStr::new("attachments")
                    && !filename.is_empty()
        )
    };
    if !valid {
        return Err(Error::InvalidMetadata);
    }
    Ok(())
}

pub fn validate_object_identity(object_id: &str, object_key: &str) -> Result<()> {
    validate_uuid_v4_or_v7(object_id)?;
    let (owner, filename) = object_key.split_once('/').ok_or(Error::InvalidMetadata)?;
    let owner_uuid = Uuid::parse_str(owner).map_err(|_| Error::InvalidMetadata)?;
    if owner_uuid.to_string() != owner
        || filename != format!("{object_id}.anb1")
        || filename.contains('/')
    {
        return Err(Error::InvalidMetadata);
    }
    Ok(())
}

pub fn private_object_id(object_key: &str) -> Result<String> {
    let (_, filename) = object_key.split_once('/').ok_or(Error::InvalidMetadata)?;
    let object_id = filename
        .strip_suffix(".anb1")
        .ok_or(Error::InvalidMetadata)?;
    validate_object_identity(object_id, object_key)?;
    Ok(object_id.to_string())
}

pub fn validate_uuid_v4(value: &str) -> Result<()> {
    let uuid = Uuid::parse_str(value).map_err(|_| Error::InvalidMetadata)?;
    if uuid.to_string() != value || uuid.get_version() != Some(Version::Random) {
        return Err(Error::InvalidMetadata);
    }
    Ok(())
}

pub fn validate_uuid_v4_or_v7(value: &str) -> Result<()> {
    let uuid = Uuid::parse_str(value).map_err(|_| Error::InvalidMetadata)?;
    if uuid.to_string() != value
        || !matches!(
            uuid.get_version(),
            Some(Version::Random | Version::SortRand)
        )
    {
        return Err(Error::InvalidMetadata);
    }
    Ok(())
}

pub fn validate_opaque_id(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 512
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(Error::InvalidMetadata);
    }
    Ok(())
}

pub(crate) fn secure_or_local_url(url: &url::Url) -> bool {
    if url.scheme() == "https" {
        return true;
    }
    if url.scheme() != "http" {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_512_mib_attachment_ceiling() {
        assert_eq!(MAX_ATTACHMENT_BYTES, 512 * 1024 * 1024);
        assert_eq!(MAX_PLAINTEXT_BYTES, 512 * 1024 * 1024);
        assert!(validate_attachment_size(1).is_ok());
        assert!(validate_attachment_size(MAX_ATTACHMENT_BYTES).is_ok());
        assert!(matches!(
            validate_attachment_size(0),
            Err(Error::InvalidMetadata)
        ));
        assert!(matches!(
            validate_attachment_size(MAX_ATTACHMENT_BYTES + 1),
            Err(Error::AttachmentTooLarge {
                size_bytes,
                max_bytes
            }) if size_bytes == MAX_ATTACHMENT_BYTES + 1 && max_bytes == MAX_ATTACHMENT_BYTES
        ));
        assert!(matches!(
            validate_ciphertext_size(MAX_CIPHERTEXT_BYTES + 1),
            Err(Error::AttachmentTooLarge { .. })
        ));
    }

    #[test]
    fn validates_relative_paths_and_object_keys() {
        assert!(validate_attachment_relative_path("note_upload", "attachments/doc.pdf").is_ok());
        assert!(validate_attachment_relative_path("session_audio", "audio.wav").is_ok());
        assert!(
            validate_attachment_relative_path("session_audio", "attachments/audio.wav").is_err()
        );
        assert!(validate_attachment_relative_path("note_upload", "../secret.txt").is_err());

        let owner = "11111111-1111-4111-8111-111111111111";
        let obj_v4 = "22222222-2222-4222-8222-222222222222";
        let obj_v7 = "22222222-2222-7222-8222-222222222222";
        assert_eq!(
            private_object_id(&format!("{owner}/{obj_v4}.anb1")).unwrap(),
            obj_v4
        );
        assert_eq!(
            private_object_id(&format!("{owner}/{obj_v7}.anb1")).unwrap(),
            obj_v7
        );
        assert!(private_object_id("../evil.anb1").is_err());
    }
}

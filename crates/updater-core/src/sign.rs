use std::io::Cursor;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;

use crate::{Error, Result, base64_to_utf8};

const MINISIGN_COMMENT_PREFIX: &str = "untrusted comment:";

/// Signs raw artifact bytes with a minisign private key and returns the single-line
/// base64-encoded minisign signature block expected by [`crate::verify_signature`]
/// and Tauri's updater.
///
/// Accepts either raw multiline minisign secret key text or a base64-encoded copy of
/// that text (as stored in `TAURI_SIGNING_PRIVATE_KEY`). Supports both unencrypted
/// secret keys and password-encrypted secret keys (defaulting to an empty password
/// when `password` is `None` or empty, without ever prompting interactively).
pub fn sign_artifact(data: &[u8], private_key: &str, password: Option<&str>) -> Result<String> {
    sign_artifact_with_filename(data, None, private_key, password)
}

/// Signs raw artifact bytes like [`sign_artifact`], optionally recording `filename`
/// in the minisign trusted comment (`timestamp:<unix>\tfile:<filename>`).
pub fn sign_artifact_with_filename(
    data: &[u8],
    filename: Option<&str>,
    private_key: &str,
    password: Option<&str>,
) -> Result<String> {
    let secret_key = unlock_secret_key(private_key, password)?;
    let trusted_comment = filename
        .filter(|name| !name.is_empty() && !name.contains(['\r', '\n']))
        .map(|name| {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            format!("timestamp:{timestamp}\tfile:{name}")
        });

    let signature_box = minisign::sign(
        None,
        &secret_key,
        Cursor::new(data),
        trusted_comment.as_deref(),
        None,
    )?;

    Ok(base64::engine::general_purpose::STANDARD.encode(signature_box.to_string()))
}

fn unlock_secret_key(private_key: &str, password: Option<&str>) -> Result<minisign::SecretKey> {
    let trimmed = private_key.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidPrivateKey("private key is empty".to_string()));
    }

    let key_box_text = if trimmed.starts_with(MINISIGN_COMMENT_PREFIX) {
        trimmed.to_string()
    } else {
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        let decoded = base64_to_utf8(&compact)?;
        if !decoded.trim_start().starts_with(MINISIGN_COMMENT_PREFIX) {
            return Err(Error::InvalidPrivateKey(
                "decoded private key is missing minisign header".to_string(),
            ));
        }
        decoded
    };

    let sk_box = minisign::SecretKeyBox::from_string(&key_box_text)?;
    match password {
        Some(password) if !password.is_empty() => {
            Ok(sk_box.into_secret_key(Some(password.to_string()))?)
        }
        // Try unencrypted first so passwordless keys succeed without running scrypt,
        // then fall back to an explicit empty password so encrypted keys never trigger
        // minisign's interactive TTY prompt.
        _ => match sk_box.clone().into_unencrypted_secret_key() {
            Ok(secret_key) => Ok(secret_key),
            Err(err) if matches!(err.kind(), minisign::ErrorKind::Verify) => Err(err.into()),
            Err(_) => Ok(sk_box.into_secret_key(Some(String::new()))?),
        },
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use minisign::KeyPair;

    use super::*;
    use crate::verify_signature;

    fn encoded_pubkey(pk: &minisign::PublicKey) -> String {
        STANDARD.encode(pk.to_box().unwrap().to_string())
    }

    #[test]
    fn signs_and_verifies_password_protected_keys_raw_and_base64() {
        let password = "correct-horse-battery-staple";
        let KeyPair { pk, sk } =
            KeyPair::generate_encrypted_keypair(Some(password.to_string())).unwrap();
        let pubkey = encoded_pubkey(&pk);
        let raw_secret = sk.to_box(None).unwrap().to_string();
        let b64_secret = STANDARD.encode(&raw_secret);
        let artifact = b"anarlog-release-artifact-bytes";

        for secret in [&raw_secret, &b64_secret] {
            let signature = sign_artifact(artifact, secret, Some(password)).unwrap();
            assert!(!signature.contains('\n'));
            verify_signature(artifact, &signature, &pubkey).unwrap();

            let mut tampered = artifact.to_vec();
            tampered[0] ^= 0xFF;
            assert!(verify_signature(&tampered, &signature, &pubkey).is_err());
        }

        assert!(sign_artifact(artifact, &b64_secret, Some("wrong-password")).is_err());
        assert!(sign_artifact(artifact, &b64_secret, None).is_err());
    }

    #[test]
    fn signs_and_verifies_unencrypted_and_empty_password_keys() {
        let artifact = b"updater-payload";

        let unencrypted = KeyPair::generate_unencrypted_keypair().unwrap();
        let unencrypted_pub = encoded_pubkey(&unencrypted.pk);
        let raw_unencrypted = unencrypted.sk.to_box(None).unwrap().to_string();
        let b64_unencrypted = STANDARD.encode(&raw_unencrypted);

        for secret in [&raw_unencrypted, &b64_unencrypted] {
            for password in [None, Some("")] {
                let signature = sign_artifact_with_filename(
                    artifact,
                    Some("Anarlog.app.tar.gz"),
                    secret,
                    password,
                )
                .unwrap();
                verify_signature(artifact, &signature, &unencrypted_pub).unwrap();
                let decoded_sig = base64_to_utf8(&signature).unwrap();
                assert!(decoded_sig.contains("\tfile:Anarlog.app.tar.gz\n"));
            }
        }

        let empty_pw = KeyPair::generate_encrypted_keypair(Some(String::new())).unwrap();
        let empty_pw_pub = encoded_pubkey(&empty_pw.pk);
        let b64_empty_pw = STANDARD.encode(empty_pw.sk.to_box(None).unwrap().to_string());

        for password in [None, Some("")] {
            let signature = sign_artifact(artifact, &b64_empty_pw, password).unwrap();
            verify_signature(artifact, &signature, &empty_pw_pub).unwrap();
        }
    }

    #[test]
    fn rejects_empty_or_non_minisign_private_keys() {
        assert!(sign_artifact(b"payload", "", None).is_err());
        assert!(sign_artifact(b"payload", &STANDARD.encode("not a minisign key"), None).is_err());
    }
}

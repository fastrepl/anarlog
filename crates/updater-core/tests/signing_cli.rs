use std::fs;
use std::process::Command;

use base64::{Engine, engine::general_purpose::STANDARD};
use minisign::KeyPair;

const SIGN_BIN: &str = env!("CARGO_BIN_EXE_sign-updater-artifact");
const VERIFY_BIN: &str = env!("CARGO_BIN_EXE_verify-updater-signature");

#[test]
fn cli_signs_artifact_and_verifies_against_tauri_and_standalone_configs() {
    let dir = tempfile::tempdir().unwrap();
    let artifact_path = dir.path().join("Anarlog_1.0.0_x64-setup.exe");
    let sig_path = dir.path().join("Anarlog_1.0.0_x64-setup.exe.sig");
    fs::write(&artifact_path, b"signed-installer-payload").unwrap();

    let password = "ci-secret-password";
    let KeyPair { pk, sk } =
        KeyPair::generate_encrypted_keypair(Some(password.to_string())).unwrap();
    let pubkey_b64 = STANDARD.encode(pk.to_box().unwrap().to_string());
    let secret_b64 = STANDARD.encode(sk.to_box(None).unwrap().to_string());

    let sign_output = Command::new(SIGN_BIN)
        .arg(&artifact_path)
        .env_remove("UPDATER_SIGNING_PRIVATE_KEY")
        .env_remove("UPDATER_SIGNING_PRIVATE_KEY_PATH")
        .env_remove("UPDATER_SIGNING_PRIVATE_KEY_PASSWORD")
        .env("TAURI_SIGNING_PRIVATE_KEY", &secret_b64)
        .env("TAURI_SIGNING_PRIVATE_KEY_PASSWORD", password)
        .output()
        .unwrap();
    assert!(
        sign_output.status.success(),
        "sign-updater-artifact failed: {}",
        String::from_utf8_lossy(&sign_output.stderr)
    );
    assert!(sig_path.is_file());

    let tauri_config = dir.path().join("tauri.conf.json");
    fs::write(
        &tauri_config,
        serde_json::json!({
            "plugins": {
                "updater": {
                    "pubkey": pubkey_b64
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let standalone_config = dir.path().join("updater.conf.json");
    fs::write(
        &standalone_config,
        serde_json::json!({
            "updater": {
                "pubkey": pubkey_b64
            }
        })
        .to_string(),
    )
    .unwrap();

    for config in [&tauri_config, &standalone_config] {
        let verify_output = Command::new(VERIFY_BIN)
            .args([&artifact_path, &sig_path, config])
            .output()
            .unwrap();
        assert!(
            verify_output.status.success(),
            "verify-updater-signature failed for {}: {}",
            config.display(),
            String::from_utf8_lossy(&verify_output.stderr)
        );
    }

    fs::write(&artifact_path, b"tampered-installer-payload").unwrap();
    let tampered_verify = Command::new(VERIFY_BIN)
        .args([&artifact_path, &sig_path, &standalone_config])
        .output()
        .unwrap();
    assert!(!tampered_verify.status.success());
}

#[test]
fn cli_supports_private_key_path_output_flag_and_updater_env_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let artifact_path = dir.path().join("Anarlog.app.tar.gz");
    let custom_sig_path = dir.path().join("custom.sig");
    let key_file_path = dir.path().join("signing.key");
    fs::write(&artifact_path, b"macos-tarball-payload").unwrap();

    let KeyPair { pk, sk } = KeyPair::generate_unencrypted_keypair().unwrap();
    let pubkey_b64 = STANDARD.encode(pk.to_box().unwrap().to_string());
    let raw_secret = sk.to_box(None).unwrap().to_string();
    fs::write(&key_file_path, &raw_secret).unwrap();

    let config_path = dir.path().join("updater.json");
    fs::write(
        &config_path,
        serde_json::json!({ "updater": { "pubkey": pubkey_b64 } }).to_string(),
    )
    .unwrap();

    let flag_sign = Command::new(SIGN_BIN)
        .arg("--private-key-path")
        .arg(&key_file_path)
        .arg("--output")
        .arg(&custom_sig_path)
        .arg(&artifact_path)
        .env_remove("UPDATER_SIGNING_PRIVATE_KEY")
        .env_remove("UPDATER_SIGNING_PRIVATE_KEY_PATH")
        .env_remove("UPDATER_SIGNING_PRIVATE_KEY_PASSWORD")
        .env_remove("TAURI_SIGNING_PRIVATE_KEY")
        .env_remove("TAURI_SIGNING_PRIVATE_KEY_PATH")
        .env_remove("TAURI_SIGNING_PRIVATE_KEY_PASSWORD")
        .output()
        .unwrap();
    assert!(
        flag_sign.status.success(),
        "flag sign failed: {}",
        String::from_utf8_lossy(&flag_sign.stderr)
    );

    let verify_custom = Command::new(VERIFY_BIN)
        .args([&artifact_path, &custom_sig_path, &config_path])
        .output()
        .unwrap();
    assert!(
        verify_custom.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify_custom.stderr)
    );

    // Preferred UPDATER_SIGNING_PRIVATE_KEY alias overrides an invalid TAURI_SIGNING_PRIVATE_KEY.
    let alias_sign = Command::new(SIGN_BIN)
        .arg(&artifact_path)
        .env("UPDATER_SIGNING_PRIVATE_KEY", &raw_secret)
        .env("TAURI_SIGNING_PRIVATE_KEY", "not-a-valid-key")
        .output()
        .unwrap();
    assert!(
        alias_sign.status.success(),
        "alias sign failed: {}",
        String::from_utf8_lossy(&alias_sign.stderr)
    );

    let default_sig_path = dir.path().join("Anarlog.app.tar.gz.sig");
    let verify_default = Command::new(VERIFY_BIN)
        .args([&artifact_path, &default_sig_path, &config_path])
        .output()
        .unwrap();
    assert!(
        verify_default.status.success(),
        "verify default sig failed: {}",
        String::from_utf8_lossy(&verify_default.stderr)
    );
}

#[test]
fn cli_signs_with_tauri_generated_key_fixture() {
    // Throwaway test-only keypair generated by `tauri signer generate --ci`
    // (`untrusted comment: rsign encrypted secret key`, empty password).
    const TAURI_TEST_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEZFREI5MjgyOTgxREM0M0YKUldRL3hCMllncExiL3A5dGZPaUVoUS9PYXJWb21FSGp5aHdwTUNxdTQ5UmlOYStjUmU5R21aMi8K";
    const TAURI_TEST_SECRET: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHJzaWduIGVuY3J5cHRlZCBzZWNyZXQga2V5ClJXUlRZMEl5clRKK0IvMmhCeEsvR3R6U1NjQlMya0RTQUhZejhtYklLUElERXBZYUVma0FBQkFBQUFBQUFBQUFBQUlBQUFBQTMrZWt5Rno3alJCSjZESGMvQlRhWHY2YnhFMktiSnF6VUxQaUE1ZzVnQ0JjY0ozeDYxRWZ1SGNNMnB4bGFiRWVBb0IzcGs5aTFrbGVoYy94SW9NUkZaMHZpdXB6eGhUNjVwN3Z3aUdhVExDOU5Zc2R3dUtlT1B4cC9FT3AvczgzQ010blRqSjdOQVk9Cg==";

    let dir = tempfile::tempdir().unwrap();
    let artifact_path = dir.path().join("Anarlog.AppImage");
    let sig_path = dir.path().join("Anarlog.AppImage.sig");
    let config_path = dir.path().join("tauri.conf.json");
    fs::write(&artifact_path, b"tauri-generated-key-fixture-payload").unwrap();
    fs::write(
        &config_path,
        serde_json::json!({
            "plugins": {
                "updater": {
                    "pubkey": TAURI_TEST_PUBKEY
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let sign_output = Command::new(SIGN_BIN)
        .arg(&artifact_path)
        .env_remove("UPDATER_SIGNING_PRIVATE_KEY")
        .env_remove("UPDATER_SIGNING_PRIVATE_KEY_PATH")
        .env_remove("UPDATER_SIGNING_PRIVATE_KEY_PASSWORD")
        .env_remove("TAURI_SIGNING_PRIVATE_KEY_PATH")
        .env_remove("TAURI_SIGNING_PRIVATE_KEY_PASSWORD")
        .env("TAURI_SIGNING_PRIVATE_KEY", TAURI_TEST_SECRET)
        .output()
        .unwrap();
    assert!(
        sign_output.status.success(),
        "sign with Tauri fixture failed: {}",
        String::from_utf8_lossy(&sign_output.stderr)
    );

    let verify_output = Command::new(VERIFY_BIN)
        .args([&artifact_path, &sig_path, &config_path])
        .output()
        .unwrap();
    assert!(
        verify_output.status.success(),
        "verify with Tauri fixture failed: {}",
        String::from_utf8_lossy(&verify_output.stderr)
    );
}

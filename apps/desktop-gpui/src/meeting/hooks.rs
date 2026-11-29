//! User-configured capture lifecycle hooks (`anlg-hooks`).
//!
//! Reads `"hooks"` from `<vault_base>/settings.json` on each trigger so edits take effect without
//! restarting, matching `plugins/hooks` and `general-live.ts`. App Store builds skip hooks
//! entirely because the sandbox forbids launching arbitrary user commands.

use std::path::{Path, PathBuf};

use anlg_desktop_identity::Channel;
use anlg_hooks::{
    AfterListeningStoppedArgs, BeforeListeningStartedArgs, HookEvent, HookResult, HooksConfig,
};

const APP_STORE_IDENTIFIER: &str = "com.hyprnote.desktop";
const DEV_IDENTIFIER: &str = "com.hyprnote.dev";

pub fn is_app_store_build() -> bool {
    let env_flag = option_env!("ANARLOG_APP_STORE")
        .is_some_and(|value| !value.is_empty() && value != "0" && value != "false");
    let sandboxed =
        cfg!(target_os = "macos") && std::env::var_os("APP_SANDBOX_CONTAINER_ID").is_some();
    let identifier = crate::platform::package::channel().map(Channel::identifier);
    env_flag || sandboxed || identifier == Some(APP_STORE_IDENTIFIER)
}

pub fn enabled() -> bool {
    enabled_for(
        is_app_store_build(),
        crate::platform::package::channel().map(Channel::identifier),
    )
}

fn enabled_for(app_store_build: bool, identifier: Option<&str>) -> bool {
    !app_store_build && identifier != Some(APP_STORE_IDENTIFIER)
}

fn app_identifier() -> String {
    crate::platform::package::channel()
        .map(Channel::identifier)
        .unwrap_or(DEV_IDENTIFIER)
        .to_owned()
}

pub fn load_config(vault_base: &Path) -> Result<HooksConfig, String> {
    let path = anlg_storage::vault::compute_settings_path(vault_base);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(HooksConfig::empty());
        }
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    let settings: serde_json::Value = serde_json::from_str(&content)
        .map_err(|error| format!("invalid settings JSON at {}: {error}", path.display()))?;
    let Some(hooks_value) = settings.get("hooks").cloned() else {
        return Ok(HooksConfig::empty());
    };
    HooksConfig::from_value(hooks_value).map_err(|error| error.to_string())
}

async fn active_meeting_app() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        anlg_detect::list_mic_using_apps()
            .ok()?
            .into_iter()
            .map(|app| app.id.trim().to_owned())
            .find(|id| !id.is_empty())
    })
    .await
    .ok()
    .flatten()
}

fn log_results(event: &'static str, results: &[HookResult]) {
    for result in results {
        if !result.success {
            tracing::warn!(
                event,
                command = %result.command,
                exit_code = ?result.exit_code,
                stderr = %result.stderr.trim(),
                "lifecycle hook failed"
            );
        }
    }
}

/// Runs `beforeListeningStarted` hooks before capture starts. Errors are logged and never block
/// recording.
pub async fn before_listening_started(vault_base: &Path, resource_dir: &Path) {
    if !enabled() {
        return;
    }
    let vault = vault_base.to_path_buf();
    let config = match tokio::task::spawn_blocking(move || load_config(&vault)).await {
        Ok(Ok(config)) => config,
        Ok(Err(error)) => {
            tracing::warn!(%error, "failed to load hooks config");
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "hooks config task failed");
            return;
        }
    };
    if !config.on.contains_key("beforeListeningStarted") {
        return;
    }
    let event = HookEvent::BeforeListeningStarted {
        args: BeforeListeningStartedArgs {
            resource_dir: resource_dir.to_string_lossy().into_owned(),
            app_hyprnote: app_identifier(),
            app_meeting: active_meeting_app().await,
        },
    };
    let results = anlg_hooks::run_hooks_for_event(&config, event).await;
    log_results("beforeListeningStarted", &results);
}

/// Runs `afterListeningStopped` hooks asynchronously after capture ends.
pub fn spawn_after_listening_stopped(vault_base: PathBuf, resource_dir: PathBuf) {
    if !enabled() {
        return;
    }
    tokio::spawn(async move {
        let vault = vault_base.clone();
        let config = match tokio::task::spawn_blocking(move || load_config(&vault)).await {
            Ok(Ok(config)) => config,
            Ok(Err(error)) => {
                tracing::warn!(%error, "failed to load hooks config");
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "hooks config task failed");
                return;
            }
        };
        if !config.on.contains_key("afterListeningStopped") {
            return;
        }
        let event = HookEvent::AfterListeningStopped {
            args: AfterListeningStoppedArgs {
                resource_dir: resource_dir.to_string_lossy().into_owned(),
                app_hyprnote: app_identifier(),
                app_meeting: None,
            },
        };
        let results = anlg_hooks::run_hooks_for_event(&config, event).await;
        log_results("afterListeningStopped", &results);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_store_builds_disable_hooks() {
        assert!(!enabled_for(true, Some("com.hyprnote.stable")));
        assert!(!enabled_for(false, Some("com.hyprnote.desktop")));
        assert!(enabled_for(false, Some("com.hyprnote.stable")));
        assert!(enabled_for(false, None));
    }

    #[test]
    fn loads_hooks_from_settings_json_and_defaults_empty_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_config(dir.path()).unwrap().on.is_empty());

        let settings = anlg_storage::vault::compute_settings_path(dir.path());
        std::fs::write(&settings, r#"{"general":{"language":"en"}}"#).unwrap();
        assert!(load_config(dir.path()).unwrap().on.is_empty());

        std::fs::write(
            &settings,
            r#"{"hooks":{"version":0,"on":{"beforeListeningStarted":[{"command":"echo hi"}]}}}"#,
        )
        .unwrap();
        let config = load_config(dir.path()).unwrap();
        assert_eq!(config.on["beforeListeningStarted"][0].command, "echo hi");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn before_listening_started_runs_configured_hook_with_cli_args() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("hook-args.txt");
        let script = dir.path().join("record-hook.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
                marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let settings = anlg_storage::vault::compute_settings_path(dir.path());
        std::fs::write(
            &settings,
            serde_json::json!({
                "hooks": {
                    "version": 0,
                    "on": {
                        "beforeListeningStarted": [{"command": script.to_string_lossy()}]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let resource_dir = dir.path().join("sessions/session-1");
        before_listening_started(dir.path(), &resource_dir).await;

        let args = std::fs::read_to_string(&marker).unwrap();
        assert!(args.contains("--resource-dir"));
        assert!(args.contains(&resource_dir.to_string_lossy().into_owned()));
        assert!(args.contains("--app-hyprnote"));
    }
}

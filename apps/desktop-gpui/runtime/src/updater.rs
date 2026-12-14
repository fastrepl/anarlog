use std::sync::Arc;

use updater_core::UpdateChecker;
pub use updater_core::UpdateConfig;

use crate::{CancellationToken, Reply, Result, RuntimeHandle, ServiceError, types::failure};

pub use updater_core::{ResolvedRelease, Version};

pub struct NativeUpdater {
    checker: Arc<UpdateChecker>,
    pubkey: String,
}

#[derive(Clone)]
pub struct VerifiedUpdate {
    pub release: ResolvedRelease,
    bytes: Arc<Vec<u8>>,
}

impl VerifiedUpdate {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct InstallConditions {
    pub meeting_active: bool,
    pub onboarding: bool,
    pub automatic: bool,
}

impl NativeUpdater {
    pub fn new(config: UpdateConfig) -> Result<Self> {
        if config.pubkey.is_empty() || config.endpoints.iter().any(|url| url.scheme() != "https") {
            return Err(ServiceError::Unsupported(
                "Native updates require HTTPS endpoints and a signing public key".into(),
            ));
        }
        Ok(Self {
            pubkey: config.pubkey.clone(),
            checker: Arc::new(UpdateChecker::new(config).map_err(failure)?),
        })
    }

    /// `check` on the caller's Tokio runtime, for a launch that hasn't started the app's runtime.
    pub async fn check_now(&self) -> Result<Option<ResolvedRelease>> {
        self.checker.check().await.map_err(failure)
    }

    /// Bytes an earlier run downloaded, verified again against `release`'s signature.
    pub fn verify(&self, release: ResolvedRelease, bytes: Vec<u8>) -> Result<VerifiedUpdate> {
        updater_core::verify_signature(&bytes, &release.signature, &self.pubkey)
            .map_err(failure)?;
        Ok(VerifiedUpdate {
            release,
            bytes: Arc::new(bytes),
        })
    }

    pub fn check(
        &self,
        runtime: &RuntimeHandle,
        cancel: CancellationToken,
    ) -> Result<Reply<Option<ResolvedRelease>>> {
        let checker = self.checker.clone();
        runtime.service(move |services| async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(ServiceError::Cancelled),
                _ = services.shutdown_requested.cancelled() => Err(ServiceError::Cancelled),
                result = checker.check() => result.map_err(failure),
            }
        })
    }

    pub fn download(
        &self,
        runtime: &RuntimeHandle,
        release: ResolvedRelease,
        cancel: CancellationToken,
    ) -> Result<Reply<VerifiedUpdate>> {
        self.download_with_progress(runtime, release, cancel, |_, _| {})
    }

    /// `download`, reporting each chunk's length and the content length when known.
    pub fn download_with_progress(
        &self,
        runtime: &RuntimeHandle,
        release: ResolvedRelease,
        cancel: CancellationToken,
        mut progress: impl FnMut(usize, Option<u64>) + Send + 'static,
    ) -> Result<Reply<VerifiedUpdate>> {
        let checker = self.checker.clone();
        runtime.service(move |services| async move {
            if release.download_url.scheme() != "https" {
                return Err(ServiceError::Unsupported(
                    "Native update download requires HTTPS".into(),
                ));
            }
            let bytes = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ServiceError::Cancelled),
                _ = services.shutdown_requested.cancelled() => return Err(ServiceError::Cancelled),
                result = checker.download(&release, &mut progress) => result.map_err(failure)?,
            };
            Ok(VerifiedUpdate {
                release,
                bytes: Arc::new(bytes),
            })
        })
    }

    pub fn permit_install(conditions: InstallConditions) -> Result<()> {
        if conditions.meeting_active {
            return Err(ServiceError::Unsupported(
                "Update deferred until the meeting ends".into(),
            ));
        }
        if conditions.automatic && conditions.onboarding {
            return Err(ServiceError::Unsupported(
                "Automatic relaunch deferred until onboarding completes".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_defer_during_meetings_and_automatic_onboarding_relaunch() {
        assert!(
            NativeUpdater::permit_install(InstallConditions {
                meeting_active: true,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            NativeUpdater::permit_install(InstallConditions {
                automatic: true,
                onboarding: true,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            NativeUpdater::permit_install(InstallConditions {
                onboarding: true,
                ..Default::default()
            })
            .is_ok()
        );
        assert!(updater_core::verify_signature(b"untrusted", "invalid", "invalid").is_err());
    }
}

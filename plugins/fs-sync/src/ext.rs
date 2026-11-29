use tauri_plugin_settings::SettingsPluginExt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAudioDiskState {
    pub primary_sha256s: Vec<String>,
    pub has_artifacts: bool,
}

pub struct FsSync<'a, R: tauri::Runtime, M: tauri::Manager<R>> {
    manager: &'a M,
    _runtime: std::marker::PhantomData<fn() -> R>,
}

impl<'a, R: tauri::Runtime, M: tauri::Manager<R>> FsSync<'a, R, M> {
    fn core(&self) -> Result<anlg_fs_sync_core::FsSyncCore, crate::Error> {
        let base_dir = self
            .manager
            .app_handle()
            .settings()
            .vault_base()
            .map(|p| p.into_std_path_buf())
            .map_err(|e| crate::Error::Path(e.to_string()))?;

        Ok(anlg_fs_sync_core::FsSyncCore::new(base_dir))
    }

    pub async fn lock_session_audio(&self, session_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.manager
            .state::<crate::SessionAudioLocks>()
            .lock(session_id)
            .await
    }

    pub async fn try_lock_session_audio(
        &self,
        session_id: &str,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let locks = self.manager.try_state::<crate::SessionAudioLocks>()?;
        Some(locks.lock(session_id).await)
    }

    /// Inspects the session's local audio files and version hashes. Callers must hold `lock_session_audio`.
    pub fn inspect_session_audio_locked(
        &self,
        session_id: &str,
    ) -> Result<SessionAudioDiskState, String> {
        let app = self.manager.app_handle();
        let session_dir = crate::commands::resolve_session_dir(app, session_id)?;
        let primary_sha256s: Vec<String> = crate::audio::primary_files_metadata(&session_dir)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|meta| meta.sha256)
            .collect();
        let has_artifacts = if !primary_sha256s.is_empty() {
            true
        } else {
            crate::audio::has_artifacts(&session_dir).map_err(|e| e.to_string())?
        };
        Ok(SessionAudioDiskState {
            primary_sha256s,
            has_artifacts,
        })
    }

    /// Removes every local recording format and capture auxiliary artifact for the session,
    /// refusing symlink traversal. Callers must hold `lock_session_audio`.
    pub fn delete_session_audio_locked(&self, session_id: &str) -> Result<bool, String> {
        let app = self.manager.app_handle();
        let session_dir = crate::commands::resolve_session_dir(app, session_id)?;
        let deleted = crate::audio::delete_all(&session_dir).map_err(|e| e.to_string())?;
        crate::commands::remove_audio_peaks_cache(app, session_id);
        Ok(deleted)
    }

    /// Revalidates and deletes only the session's local audio artifacts belonging to
    /// `expected_sha256`. Callers must hold `lock_session_audio`.
    pub fn delete_session_audio_version_locked(
        &self,
        session_id: &str,
        expected_sha256: Option<&str>,
    ) -> Result<bool, String> {
        let app = self.manager.app_handle();
        let session_dir = crate::commands::resolve_session_dir(app, session_id)?;
        let deleted = crate::audio::delete_version(&session_dir, expected_sha256)
            .map_err(|e| e.to_string())?;
        if deleted {
            crate::commands::remove_audio_peaks_cache(app, session_id);
        }
        Ok(deleted)
    }

    pub fn list_folders(&self) -> Result<crate::ListFoldersResult, crate::Error> {
        self.core()?.list_folders()
    }

    pub fn move_session(
        &self,
        session_id: &str,
        from_folder_path: &str,
        target_folder_path: &str,
    ) -> Result<crate::MoveSessionResult, crate::Error> {
        self.core()?
            .move_session(session_id, from_folder_path, target_folder_path)
    }

    pub fn create_folder(&self, folder_path: &str) -> Result<(), crate::Error> {
        self.core()?.create_folder(folder_path)
    }

    pub fn rename_folder(
        &self,
        old_path: &str,
        new_path: &str,
    ) -> Result<crate::RenameFolderResult, crate::Error> {
        self.core()?.rename_folder(old_path, new_path)
    }

    pub fn delete_folder(&self, folder_path: &str) -> Result<(), crate::Error> {
        self.core()?.delete_folder(folder_path)
    }

    pub fn attachment_save(
        &self,
        session_id: &str,
        data: &[u8],
        filename: &str,
    ) -> Result<crate::AttachmentSaveResult, crate::Error> {
        self.core()?.attachment_save(session_id, data, filename)
    }

    pub fn attachment_list(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::AttachmentInfo>, crate::Error> {
        self.core()?.attachment_list(session_id)
    }

    pub fn attachment_read(
        &self,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<Vec<u8>, crate::Error> {
        self.core()?.attachment_read(session_id, attachment_id)
    }

    pub fn attachment_remove(
        &self,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<(), crate::Error> {
        self.core()?.attachment_remove(session_id, attachment_id)
    }

    pub fn folder_attachment_save(
        &self,
        folder_path: &str,
        data: &[u8],
        filename: &str,
    ) -> Result<crate::AttachmentSaveResult, crate::Error> {
        self.core()?
            .folder_attachment_save(folder_path, data, filename)
    }

    pub fn folder_attachment_list(
        &self,
        folder_path: &str,
    ) -> Result<Vec<crate::AttachmentInfo>, crate::Error> {
        self.core()?.folder_attachment_list(folder_path)
    }

    pub fn folder_attachment_read(
        &self,
        folder_path: &str,
        attachment_id: &str,
    ) -> Result<Vec<u8>, crate::Error> {
        self.core()?
            .folder_attachment_read(folder_path, attachment_id)
    }

    pub fn folder_attachment_remove(
        &self,
        folder_path: &str,
        attachment_id: &str,
    ) -> Result<(), crate::Error> {
        self.core()?
            .folder_attachment_remove(folder_path, attachment_id)
    }
}

pub trait FsSyncPluginExt<R: tauri::Runtime> {
    fn fs_sync(&self) -> FsSync<'_, R, Self>
    where
        Self: tauri::Manager<R> + Sized;
}

impl<R: tauri::Runtime, T: tauri::Manager<R>> FsSyncPluginExt<R> for T {
    fn fs_sync(&self) -> FsSync<'_, R, Self>
    where
        Self: Sized,
    {
        FsSync {
            manager: self,
            _runtime: std::marker::PhantomData,
        }
    }
}

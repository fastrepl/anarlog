use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use anlg_db_execute::{DbExecutor, TransactionStatement};
use anlg_fs_sync_core::{FsSyncCore, normalize_folder_path};
use desktop_runtime::{CancellationToken, Reply, Result, RuntimeHandle, ServiceError, SessionId};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    calendar_rules,
    mutations::{NOW, cas, failure, statement, transaction},
};
use crate::meeting::capture::CaptureService;

pub const MAX_FOLDER_PATH_LENGTH: usize = 200;
pub const MAX_FOLDER_SEGMENT_LENGTH: usize = 80;

/// Normalizes a stored folder path without trimming segment whitespace or applying new-path
/// length limits.
pub fn normalize_stored_folder_path(path: &str) -> Option<String> {
    normalize_folder_path(path).ok()
}

/// Normalizes a folder path and enforces shipping's length bounds while preserving meaningful
/// segment whitespace (e.g. a nested subfolder starting with a space).
pub fn validate_folder_path(path: &str) -> Option<String> {
    let normalized = normalize_folder_path(path).ok()?;
    if normalized.chars().count() > MAX_FOLDER_PATH_LENGTH
        || normalized
            .split('/')
            .any(|segment| segment.chars().count() > MAX_FOLDER_SEGMENT_LENGTH)
    {
        return None;
    }
    Some(normalized)
}

/// Literal containment without length-validating `folder_path`: a parent rename can make a stored
/// descendant path longer than new paths may be, and it must still count as inside.
pub fn is_in_folder(folder_path: &str, folder: &str) -> bool {
    folder_path == folder
        || folder_path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
}

/// Validates only the subfolder part below `root` so a note whose full path grew past the length
/// limit after a parent rename still keeps its relative subfolder when shared.
pub fn relative_folder_path(root: &str, child: &str) -> Result<String> {
    if child == root {
        return Ok(String::new());
    }
    let Some(rest) = child
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/').or_else(|| rest.strip_prefix('\\')))
    else {
        return Err(failure(
            "A note in this folder has a path that can't be shared",
        ));
    };
    validate_folder_path(rest)
        .ok_or_else(|| failure("A note in this folder has a path that can't be shared"))
}

#[derive(Clone)]
pub struct Material {
    pub id: Arc<str>,
    pub name: Arc<str>,
}

pub enum MaterialCommand {
    Import(PathBuf),
    Remove(Arc<str>),
}

pub fn materials(runtime: &RuntimeHandle, folder: Arc<str>) -> Result<Reply<Vec<Material>>> {
    runtime.read(CancellationToken::new(),move |services| async move {
        let rows=services.executor.execute("SELECT id,filename FROM folder_attachments WHERE folder_path=? AND deleted_at IS NULL ORDER BY filename,id LIMIT 100".into(),vec![json!(folder)]).await.map_err(failure)?;
        Ok(rows.iter().filter_map(|row| Some(Material{id:row["id"].as_str()?.into(),name:row["filename"].as_str()?.into()})).collect())
    })
}

pub fn material_command(
    runtime: &RuntimeHandle,
    folder: Arc<str>,
    command: MaterialCommand,
) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let executor=&services.executor;
        let exists=executor.execute("SELECT id FROM folders WHERE path=? AND deleted_at IS NULL".into(),vec![json!(folder)]).await.map_err(failure)?;
        if exists.is_empty() {return Err(ServiceError::Conflict);}
        match command {
            MaterialCommand::Remove(id)=>transaction(executor,vec![statement(format!("UPDATE folder_attachments SET deleted_at={NOW},updated_at={NOW} WHERE id=? AND folder_path=? AND deleted_at IS NULL"),vec![json!(id),json!(folder)],Some(1))]).await,
            MaterialCommand::Import(path)=>{
                let name=path.file_name().and_then(|name| name.to_str()).ok_or_else(|| failure("Invalid material filename"))?;
                let mut bytes=Vec::new();
                std::fs::File::open(&path).map_err(failure)?.take(32*1024*1024+1).read_to_end(&mut bytes).map_err(failure)?;
                if bytes.len()>32*1024*1024 {return Err(failure("Materials are limited to 32 MiB"));}
                let content_type=match path.extension().and_then(|ext| ext.to_str()) {Some("pdf")=>"application/pdf",Some("md")=>"text/markdown",Some("txt")=>"text/plain",_=>"application/octet-stream"};
                let fs=filesystem(&services.vault);
                let saved=fs.folder_attachment_save(&folder,&bytes,name).map_err(failure)?;
                let checksum=Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
                let result=transaction(executor,vec![statement("INSERT INTO folder_attachments(id,folder_path,filename,relative_path,content_type,size_bytes,sha256,source_id) VALUES (?,?,?,?,?,?,?,?)".into(),vec![json!(Uuid::new_v4().to_string()),json!(folder),json!(name),json!(format!("materials/{}",saved.attachment_id)),json!(content_type),json!(bytes.len()),json!(checksum),json!(saved.attachment_id)],Some(1))]).await;
                if result.is_err() {fs.folder_attachment_remove(&folder,&saved.attachment_id).map_err(failure)?;}
                result
            }
        }
    })
}

pub(super) fn filesystem(vault: &Path) -> FsSyncCore {
    FsSyncCore::new(vault.to_path_buf())
}

/// Renames the folder row `base` to `path` on disk and in the catalog, moving nested
/// folders, notes and materials.
async fn rename_row(executor: &DbExecutor, vault: &Path, base: Value, path: &str) -> Result<()> {
    let path = normalize_folder_path(path.trim()).map_err(failure)?;
    if path.is_empty() {
        return Err(failure("A folder name is required"));
    }
    let fs = filesystem(vault);
    let old = base["path"].as_str();
    // Read before the files move: a failed read after the rename would skip its rollback.
    let rules = match old.filter(|old| *old != path) {
        Some(old) => series_rules(executor, old, Some(&path)).await?,
        None => None,
    };
    if old != Some(&path) {
        let collision = executor
            .execute(
                "SELECT 1 FROM (
                    SELECT path FROM folders WHERE deleted_at IS NULL AND path = ?1
                    UNION ALL
                    SELECT folder_path FROM folder_attachments WHERE deleted_at IS NULL AND folder_path = ?1
                    UNION ALL
                    SELECT folder_path FROM sessions WHERE deleted_at IS NULL
                      AND (folder_path = ?1 OR substr(folder_path, 1, length(?1) + 1) IN (?1 || '/', ?1 || '\\'))
                ) LIMIT 1"
                    .into(),
                vec![json!(path)],
            )
            .await
            .map_err(failure)?;
        if !collision.is_empty() {
            return Err(failure("A folder with that name already exists"));
        }
        if let Some(old) = old {
            if is_in_folder(&path, old) {
                return Err(failure("Cannot move a folder into itself"));
            }
            match fs.rename_folder(old, &path) {
                Ok(_) => {}
                Err(anlg_fs_sync_core::Error::Path(message))
                    if message == "folder_source_missing" =>
                {
                    fs.create_folder(&path).map_err(failure)?
                }
                Err(error) => return Err(failure(error)),
            }
        } else {
            fs.create_folder(&path).map_err(failure)?;
        }
    }
    let (predicate, mut params) = cas(&base)?;
    let mut values = vec![json!(path)];
    values.append(&mut params);
    let mut statements = vec![statement(
        format!("UPDATE folders SET path=?,updated_at={NOW} WHERE {predicate}"),
        values,
        Some(1),
    )];
    if let Some(old) = old.filter(|old| *old != path) {
        for (table, column) in [
            ("folders", "path"),
            ("sessions", "folder_path"),
            ("folder_attachments", "folder_path"),
        ] {
            statements.push(statement(
                format!(
                    "UPDATE {table} SET {column}=CASE WHEN {column}=?2 THEN ?1 ELSE ?1 || '/' || substr({column},length(?2)+2) END,updated_at={NOW} WHERE deleted_at IS NULL AND ({column}=?2 OR substr({column},1,length(?2)+1) IN (?2 || '/', ?2 || '\\'))"
                ),
                vec![json!(path), json!(old)],
                None,
            ));
        }
        statements.extend(rules);
    }
    let segments = path.split('/').collect::<Vec<_>>();
    for count in 1..segments.len() {
        statements.push(statement(format!("INSERT INTO folders(id,path,created_at,updated_at) SELECT ?,?,{NOW},{NOW} WHERE NOT EXISTS(SELECT 1 FROM folders WHERE path=? AND deleted_at IS NULL)"),vec![json!(Uuid::new_v4().to_string()),json!(segments[..count].join("/")),json!(segments[..count].join("/"))],None));
    }
    if let Err(error) = transaction(executor, statements).await {
        if let Some(old) = old.filter(|old| *old != path)
            && let Err(rollback) = fs.rename_folder(&path, old)
        {
            return Err(failure(format!(
                "{error}; filesystem rollback failed: {rollback}. Files remain at {path}."
            )));
        }
        return Err(error);
    }
    Ok(())
}

async fn remove(executor: &DbExecutor, vault: &Path, base: Value) -> Result<()> {
    let path = base["path"].as_str().ok_or(ServiceError::Conflict)?;
    let fs = filesystem(vault);
    let rows = executor
        .execute(
            "SELECT id,folder_path FROM sessions WHERE deleted_at IS NULL AND (folder_path=?1 OR substr(folder_path,1,length(?1)+1) IN (?1 || '/', ?1 || '\\'))".into(),
            vec![json!(path)],
        )
        .await
        .map_err(failure)?;
    let rows: Vec<Value> = rows
        .into_iter()
        .filter(|row| is_in_folder(row["folder_path"].as_str().unwrap_or(""), path))
        .collect();
    let rules = series_rules(executor, path, None).await?;
    let mut moved = Vec::new();
    for row in &rows {
        let id = row["id"].as_str().unwrap_or("");
        let folder = row["folder_path"].as_str().unwrap_or("");
        match fs.move_session(id, folder, "") {
            Ok(_) => moved.push((id, folder)),
            Err(anlg_fs_sync_core::Error::Path(message)) if message == "session_source_missing" => {
            }
            Err(error) => {
                rollback_moves(&fs, &moved)?;
                return Err(failure(error));
            }
        }
    }
    let (predicate, params) = cas(&base)?;
    let mut statements = vec![statement(
        format!("UPDATE folders SET updated_at={NOW} WHERE {predicate}"),
        params,
        Some(1),
    )];
    for (table, column) in [("folders", "path"), ("folder_attachments", "folder_path")] {
        statements.push(statement(
            format!(
                "UPDATE {table} SET deleted_at={NOW},updated_at={NOW} WHERE deleted_at IS NULL AND ({column}=?1 OR substr({column},1,length(?1)+1) IN (?1 || '/', ?1 || '\\'))"
            ),
            vec![json!(path)],
            None,
        ));
    }
    for row in &rows {
        statements.push(statement(format!("UPDATE sessions SET folder_path='',updated_at={NOW} WHERE id=? AND folder_path=? AND deleted_at IS NULL"),vec![row["id"].clone(),row["folder_path"].clone()],Some(1)));
    }
    statements.extend(rules);
    if let Err(error) = transaction(executor, statements).await {
        rollback_moves(&fs, &moved)?;
        return Err(error);
    }
    // Keep material files for recovery of the soft-deleted catalog rows.
    Ok(())
}

/// Keeps recurring-meeting filing rules on a renamed folder, or drops them with a deleted one,
/// in the same transaction as the folder change.
async fn series_rules(
    executor: &DbExecutor,
    from: &str,
    to: Option<&str>,
) -> Result<Option<TransactionStatement>> {
    let rows = executor
        .execute(
            "SELECT value_json FROM app_settings WHERE id=?".into(),
            vec![json!(calendar_rules::RULES_ID)],
        )
        .await
        .map_err(failure)?;
    let stored = rows.first().and_then(|row| row["value_json"].as_str());
    Ok(calendar_rules::folder_moved(stored, from, to).map(|rules| {
        statement(
            format!(
                "UPDATE app_settings SET value_json=?,updated_at={NOW} WHERE id=? AND value_json=?"
            ),
            vec![json!(rules), json!(calendar_rules::RULES_ID), json!(stored)],
            Some(1),
        )
    }))
}

fn rollback_moves(fs: &FsSyncCore, moved: &[(&str, &str)]) -> Result<()> {
    for (id, folder) in moved.iter().rev() {
        fs.move_session(id, "", folder).map_err(|error| {
            failure(format!(
                "Folder operation failed and restoring {id} failed: {error}"
            ))
        })?;
    }
    Ok(())
}

pub(super) async fn move_notes(
    executor: &DbExecutor,
    vault: &Path,
    ids: &[Value],
    destination: &str,
) -> Result<()> {
    let path = normalize_folder_path(destination).map_err(failure)?;
    if !path.is_empty()
        && executor
            .execute(
                "SELECT id FROM folders WHERE path=? AND deleted_at IS NULL".into(),
                vec![json!(path)],
            )
            .await
            .map_err(failure)?
            .is_empty()
    {
        return Err(failure("Choose an existing folder"));
    }
    let fs = filesystem(vault);
    let rows = executor.execute("SELECT id,folder_path,updated_at FROM sessions WHERE id IN(SELECT value FROM json_each(?)) AND deleted_at IS NULL".into(),vec![json!(ids).to_string().into()]).await.map_err(failure)?;
    if rows.len() != ids.len() {
        return Err(ServiceError::Conflict);
    }
    let mut moved = Vec::new();
    let mut statements = Vec::new();
    for row in &rows {
        let id = row["id"].as_str().unwrap_or("");
        let old = row["folder_path"].as_str().unwrap_or("");
        if old == path {
            continue;
        }
        match fs.move_session(id, old, &path) {
            Ok(_) => moved.push((id, old)),
            Err(anlg_fs_sync_core::Error::Path(message)) if message == "session_source_missing" => {
            }
            Err(error) => {
                for (id, old) in moved.iter().rev() {
                    fs.move_session(id, &path, old).map_err(failure)?;
                }
                return Err(failure(error));
            }
        }
        statements.push(statement(format!("UPDATE sessions SET folder_path=?,updated_at={NOW} WHERE id=? AND folder_path=? AND updated_at=? AND deleted_at IS NULL"),vec![json!(path),json!(id),json!(old),row["updated_at"].clone()],Some(1)));
    }
    if let Err(error) = transaction(executor, statements).await {
        for (id, old) in moved.iter().rev() {
            fs.move_session(id, &path, old).map_err(failure)?;
        }
        return Err(error);
    }
    Ok(())
}

/// Every folder the library knows about: catalog rows, plus paths that only notes or
/// materials still reference (shipping's `FOLDER_PATHS_SQL`). Only catalog rows have an id.
pub const LIBRARY_SQL: &str = "SELECT id, path AS folder_path, icon_json FROM folders
        WHERE deleted_at IS NULL AND path != ''
    UNION ALL SELECT DISTINCT NULL, folder_path, NULL FROM sessions
        WHERE deleted_at IS NULL AND folder_path != ''
    UNION ALL SELECT DISTINCT NULL, folder_path, NULL FROM folder_attachments
        WHERE deleted_at IS NULL AND folder_path != ''
    LIMIT 5000";

/// Uncapped catalog of every known folder path across folders, sessions, and materials for
/// collision checks.
pub const ALL_PATHS_SQL: &str = "SELECT path AS folder_path FROM folders
        WHERE deleted_at IS NULL AND path != ''
    UNION SELECT folder_path FROM sessions
        WHERE deleted_at IS NULL AND folder_path != ''
    UNION SELECT folder_path FROM folder_attachments
        WHERE deleted_at IS NULL AND folder_path != ''";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Library {
    /// Normalized paths and all their ancestors, in `localeCompare` order.
    pub paths: Vec<Arc<str>>,
    pub icons: std::collections::HashMap<Arc<str>, super::resource_list::Glyph>,
    /// Catalog row ids by path, for `Route::Folder`; paths only notes or materials reference
    /// have none.
    pub ids: std::collections::HashMap<Arc<str>, Arc<str>>,
}

impl Library {
    pub fn icon(&self, path: &str) -> super::resource_list::Glyph {
        self.icons
            .get(path)
            .cloned()
            .unwrap_or_else(super::resource_list::Glyph::folder_default)
    }
}

pub fn decode_library(rows: &[Value]) -> Library {
    let mut paths = std::collections::BTreeSet::new();
    let mut icons = std::collections::HashMap::new();
    let mut ids = std::collections::HashMap::new();
    for row in rows {
        let Some(path) = row["folder_path"]
            .as_str()
            .and_then(|path| normalize_folder_path(path).ok())
            .filter(|path| !path.is_empty())
        else {
            continue;
        };
        if let Some(raw) = row["icon_json"].as_str() {
            icons.insert(
                Arc::from(path.as_str()),
                super::resource_list::Glyph::folder(raw),
            );
        }
        if let Some(id) = row["id"].as_str() {
            ids.entry(Arc::from(path.as_str()))
                .or_insert_with(|| Arc::from(id));
        }
        let mut ancestor = String::new();
        for segment in path.split('/') {
            if !ancestor.is_empty() {
                ancestor.push('/');
            }
            ancestor.push_str(segment);
            paths.insert(ancestor.clone());
        }
    }
    let mut paths = paths.into_iter().map(Arc::from).collect::<Vec<Arc<str>>>();
    paths.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| b.cmp(a))
    });
    Library { paths, icons, ids }
}

pub fn display_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A folder in the sidebar's tree.
#[derive(Clone, Debug, PartialEq)]
pub struct FolderNode {
    pub path: Arc<str>,
    pub depth: usize,
    pub has_children: bool,
}

/// `paths` (with their ancestors, as `decode_library` lists them) as a tree: each folder
/// followed by its subfolders, siblings in the folder list's order, without the subfolders of
/// a `collapsed` folder.
pub fn folder_tree(
    paths: &[Arc<str>],
    collapsed: &std::collections::HashSet<Arc<str>>,
) -> Vec<FolderNode> {
    let mut paths = paths.to_vec();
    paths.sort_by(|a, b| {
        let (mut left, mut right) = (a.split('/'), b.split('/'));
        loop {
            match (left.next(), right.next()) {
                (Some(left), Some(right)) => {
                    let order = left
                        .to_lowercase()
                        .cmp(&right.to_lowercase())
                        .then_with(|| right.cmp(left));
                    if order.is_ne() {
                        return order;
                    }
                }
                (left, right) => return left.is_some().cmp(&right.is_some()),
            }
        }
    });
    let mut nodes = Vec::new();
    let mut hidden: Option<&Arc<str>> = None;
    for (index, path) in paths.iter().enumerate() {
        if hidden.is_some_and(|folder| is_in_folder(path, folder)) {
            continue;
        }
        let has_children = paths
            .get(index + 1)
            .is_some_and(|next| next != path && is_in_folder(next, path));
        hidden = (has_children && collapsed.contains(path)).then_some(path);
        nodes.push(FolderNode {
            path: path.clone(),
            depth: path.matches('/').count(),
            has_children,
        });
    }
    nodes
}

/// Creates catalog rows for `path` and its ancestors when missing, then returns its row.
async fn ensure(executor: &DbExecutor, path: &str) -> Result<Value> {
    let mut statements = Vec::new();
    let mut ancestor = String::new();
    for segment in path.split('/') {
        if !ancestor.is_empty() {
            ancestor.push('/');
        }
        ancestor.push_str(segment);
        statements.push(statement(format!("INSERT INTO folders(id,path,created_at,updated_at) SELECT ?,?,{NOW},{NOW} WHERE NOT EXISTS(SELECT 1 FROM folders WHERE path=? AND deleted_at IS NULL)"),vec![json!(Uuid::new_v4().to_string()),json!(ancestor),json!(ancestor)],None));
    }
    transaction(executor, statements).await?;
    let rows = executor
        .execute(
            "SELECT * FROM folders WHERE path=? AND deleted_at IS NULL".into(),
            vec![json!(path)],
        )
        .await
        .map_err(failure)?;
    rows.into_iter().next().ok_or(ServiceError::Conflict)
}

fn named(path: &str) -> Result<String> {
    let path = normalize_folder_path(path.trim()).map_err(failure)?;
    if path.is_empty() {
        return Err(failure("A folder name is required"));
    }
    Ok(path)
}

/// `createNamedFolder`: idempotent catalog rows plus the vault directory.
pub fn create(runtime: &RuntimeHandle, path: Arc<str>) -> Result<Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let path = named(&path)?;
        ensure(&services.executor, &path).await?;
        filesystem(&services.vault)
            .create_folder(&path)
            .map_err(failure)?;
        Ok(path.into())
    })
}

/// Creates a folder at an already-validated path without trimming meaningful segment whitespace
/// (used by shared-folder imports so catalog rows, disk paths, and session references stay exact).
pub fn create_exact(runtime: &RuntimeHandle, path: Arc<str>) -> Result<Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let path = validate_folder_path(&path)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| failure("A folder name is required"))?;
        ensure(&services.executor, &path).await?;
        filesystem(&services.vault)
            .create_folder(&path)
            .map_err(failure)?;
        Ok(path.into())
    })
}

/// Refuses when a note in the folder or its nested folders is recording or still saving, since
/// renaming or deleting the folder moves that note's files under the save.
async fn refuse_recording(
    executor: &DbExecutor,
    path: &str,
    capture: Option<&CaptureService>,
    message: &str,
) -> Result<()> {
    let Some(capture) = capture else {
        return Ok(());
    };
    let rows = executor
        .execute(
            "SELECT id,folder_path FROM sessions WHERE deleted_at IS NULL AND (folder_path=?1 OR substr(folder_path,1,length(?1)+1) IN (?1 || '/', ?1 || '\\'))".into(),
            vec![json!(path)],
        )
        .await
        .map_err(failure)?;
    let recording = rows.iter().any(|row| {
        is_in_folder(row["folder_path"].as_str().unwrap_or(""), path)
            && capture.is_active(&SessionId(row["id"].as_str().unwrap_or("").into()))
    });
    if recording {
        return Err(failure(message));
    }
    Ok(())
}

/// Renames the folder at `old` to `new`, moving nested folders, notes and materials.
pub fn rename(
    runtime: &RuntimeHandle,
    old: Arc<str>,
    new: Arc<str>,
    capture: Option<CaptureService>,
) -> Result<Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let new = named(&new)?;
        refuse_recording(
            &services.executor,
            &old,
            capture.as_ref(),
            "Stop the recording and wait for it to finish saving before renaming this folder.",
        )
        .await?;
        let base = ensure(&services.executor, &old).await?;
        rename_row(&services.executor, &services.vault, base, &new).await?;
        Ok(new.into())
    })
}

/// Deletes the folder and its nested folders; their notes move to the library root.
pub fn delete(
    runtime: &RuntimeHandle,
    path: Arc<str>,
    capture: Option<CaptureService>,
) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        refuse_recording(
            &services.executor,
            &path,
            capture.as_ref(),
            "Stop the recording and wait for it to finish saving before deleting this folder.",
        )
        .await?;
        let base = ensure(&services.executor, &path).await?;
        remove(&services.executor, &services.vault, base).await?;
        Ok(())
    })
}

pub enum Update {
    Instructions(Arc<str>),
    Icon(super::resource_list::Glyph),
}

pub fn update(runtime: &RuntimeHandle, path: Arc<str>, update: Update) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        ensure(&services.executor, &path).await?;
        let (column, value) = match update {
            Update::Instructions(text) => ("instructions", text.to_string()),
            Update::Icon(icon) => ("icon_json", icon.to_json()),
        };
        transaction(&services.executor, vec![statement(format!("UPDATE folders SET {column}=?,updated_at={NOW} WHERE path=? AND deleted_at IS NULL"),vec![json!(value),json!(path)],Some(1))]).await
    })
}

/// Saves the instructions of catalog row `id` only while it is live, so text written for a folder
/// that was since deleted or replaced at its path lands nowhere.
pub fn save_instructions(
    runtime: &RuntimeHandle,
    id: Arc<str>,
    text: Arc<str>,
) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        transaction(
            &services.executor,
            vec![statement(
                format!("UPDATE folders SET instructions=?,updated_at={NOW} WHERE id=? AND deleted_at IS NULL"),
                vec![json!(text.as_ref()), json!(id.as_ref())],
                None,
            )],
        )
        .await
    })
}

pub fn instructions(runtime: &RuntimeHandle, path: Arc<str>) -> Result<Reply<Arc<str>>> {
    runtime.read(CancellationToken::new(), move |services| async move {
        let rows = services
            .executor
            .execute(
                "SELECT instructions FROM folders WHERE path=? AND deleted_at IS NULL LIMIT 1"
                    .into(),
                vec![json!(path)],
            )
            .await
            .map_err(failure)?;
        Ok(rows
            .first()
            .and_then(|row| row["instructions"].as_str())
            .unwrap_or_default()
            .into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_list_adds_ancestors_and_sorts_like_shipping() {
        let library = decode_library(&[
            json!({"folder_path": "work/Projects", "icon_json": null}),
            json!({"folder_path": "Archive", "icon_json": r#"{"type":"emoji","value":"📦"}"#}),
            json!({"folder_path": "../escape", "icon_json": null}),
            json!({"folder_path": "", "icon_json": null}),
        ]);
        assert_eq!(
            library.paths.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            ["Archive", "work", "work/Projects"]
        );
        assert_eq!(
            library.icon("Archive"),
            super::super::resource_list::Glyph::Emoji("📦".into())
        );
        assert_eq!(
            library.icon("work"),
            super::super::resource_list::Glyph::folder_default()
        );
        assert_eq!(display_name("work/Projects"), "Projects");
    }

    #[test]
    fn folder_tree_keeps_subfolders_under_their_parent_and_hides_collapsed_ones() {
        let library = decode_library(&[
            json!({"id": "f-work", "folder_path": "work", "icon_json": null}),
            json!({"id": null, "folder_path": "work/Projects/2026", "icon_json": null}),
            json!({"id": null, "folder_path": "work notes", "icon_json": null}),
            json!({"id": "f-archive", "folder_path": "Archive", "icon_json": null}),
        ]);
        let tree = |collapsed: &[&str]| {
            let collapsed = collapsed.iter().map(|path| Arc::from(*path)).collect();
            folder_tree(&library.paths, &collapsed)
                .into_iter()
                .map(|node| format!("{}{}", "  ".repeat(node.depth), node.path))
                .collect::<Vec<_>>()
        };
        // The folder list's path order puts "work notes" between "work" and its subfolders.
        assert_eq!(
            tree(&[]),
            [
                "Archive",
                "work",
                "  work/Projects",
                "    work/Projects/2026",
                "work notes"
            ]
        );
        assert_eq!(
            tree(&["work/Projects"]),
            ["Archive", "work", "  work/Projects", "work notes"]
        );
        assert_eq!(tree(&["work"]), ["Archive", "work", "work notes"]);
        assert_eq!(
            folder_tree(&library.paths, &Default::default())
                .iter()
                .map(|node| node.has_children)
                .collect::<Vec<_>>(),
            [false, true, true, false, false]
        );
        assert_eq!(library.ids.get("work").map(AsRef::as_ref), Some("f-work"));
        assert_eq!(library.ids.get("work/Projects"), None);
    }
}

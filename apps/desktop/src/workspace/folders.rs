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

pub const NAME_TAKEN: &str = "A folder with this name already exists.";
pub const RECORDING: &str = "A recording is in progress";
pub const FILE_TOO_LARGE: &str = "Files must be 32 MB or smaller.";

pub fn normalize_stored_folder_path(path: &str) -> Option<String> {
    normalize_folder_path(path).ok()
}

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

pub fn is_in_folder(folder_path: &str, folder: &str) -> bool {
    folder_path == folder
        || folder_path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
}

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

pub fn live_materials(runtime: &RuntimeHandle, ids: Vec<Arc<str>>) -> Result<Reply<Vec<Arc<str>>>> {
    runtime.read(CancellationToken::new(), move |services| async move {
        let rows = services
            .executor
            .execute(
                "SELECT id FROM folder_attachments
                 WHERE deleted_at IS NULL AND id IN (SELECT value FROM json_each(?))"
                    .into(),
                vec![json!(json!(ids).to_string())],
            )
            .await
            .map_err(failure)?;
        Ok(rows
            .iter()
            .filter_map(|row| row["id"].as_str().map(Arc::from))
            .collect())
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
                if bytes.len()>32*1024*1024 {return Err(failure(FILE_TOO_LARGE));}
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

async fn rename_row(executor: &DbExecutor, vault: &Path, base: Value, path: &str) -> Result<()> {
    let path = normalize_folder_path(path.trim()).map_err(failure)?;
    if path.is_empty() {
        return Err(failure("A folder name is required"));
    }
    let fs = filesystem(vault);
    let old = base["path"].as_str();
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
            return Err(failure(NAME_TAKEN));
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
                Err(anlg_fs_sync_core::Error::Path(message))
                    if message == "folder_target_exists" =>
                {
                    return Err(failure(NAME_TAKEN));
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
    Ok(())
}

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

pub const LIBRARY_SQL: &str = "SELECT id, path AS folder_path, icon_json FROM folders
        WHERE deleted_at IS NULL AND path != ''
    UNION ALL SELECT DISTINCT NULL, folder_path, NULL FROM sessions
        WHERE deleted_at IS NULL AND folder_path != ''
    UNION ALL SELECT DISTINCT NULL, folder_path, NULL FROM folder_attachments
        WHERE deleted_at IS NULL AND folder_path != ''
    LIMIT 5000";

pub fn library(runtime: &RuntimeHandle) -> Result<Reply<Library>> {
    runtime.read(CancellationToken::new(), |services| async move {
        let rows = services
            .executor
            .execute(LIBRARY_SQL.into(), vec![])
            .await
            .map_err(failure)?;
        Ok(decode_library(&rows))
    })
}

pub const ALL_PATHS_SQL: &str = "SELECT path AS folder_path FROM folders
        WHERE deleted_at IS NULL AND path != ''
    UNION SELECT folder_path FROM sessions
        WHERE deleted_at IS NULL AND folder_path != ''
    UNION SELECT folder_path FROM folder_attachments
        WHERE deleted_at IS NULL AND folder_path != ''";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Library {
    pub paths: Vec<Arc<str>>,
    pub icons: std::collections::HashMap<Arc<str>, super::resource_list::Glyph>,
    pub ids: std::collections::HashMap<Arc<str>, Arc<str>>,
}

impl Library {
    pub fn path(&self, id: &Arc<str>) -> Option<Arc<str>> {
        let (path, _) = self.ids.iter().find(|(_, other)| *other == id)?;
        Some(path.clone())
    }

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

#[derive(Clone, Debug, PartialEq)]
pub struct FolderNode {
    pub path: Arc<str>,
    pub depth: usize,
    pub has_children: bool,
}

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

pub const NOTE_PAGE: usize = 50;

pub const FOLDER_NOTES_SQL: &str = "SELECT id, title FROM sessions
    WHERE deleted_at IS NULL AND folder_path = ?1
    ORDER BY created_at DESC, id DESC LIMIT ?2";

pub const NOTES_CHANGES_SQL: &str = "SELECT EXISTS(SELECT 1 FROM sessions) AS sessions";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FolderNotes {
    pub notes: Vec<(SessionId, Arc<str>)>,
    pub more: bool,
}

pub fn decode_notes(rows: &[Value], limit: usize) -> FolderNotes {
    let mut notes = rows
        .iter()
        .filter_map(|row| {
            Some((
                SessionId(row["id"].as_str()?.into()),
                row["title"].as_str().unwrap_or_default().into(),
            ))
        })
        .collect::<Vec<_>>();
    let more = notes.len() > limit;
    notes.truncate(limit);
    FolderNotes { notes, more }
}

#[derive(Clone, Debug, PartialEq)]
pub enum OutlineRow {
    Folder {
        path: Arc<str>,
        depth: usize,
        expanded: bool,
    },
    Note {
        id: SessionId,
        title: Arc<str>,
        depth: usize,
    },
    More {
        folder: Arc<str>,
        depth: usize,
    },
    Empty {
        folder: Arc<str>,
        depth: usize,
    },
}

pub fn outline(
    paths: &[Arc<str>],
    expanded: &std::collections::HashSet<Arc<str>>,
    notes: &std::collections::HashMap<Arc<str>, FolderNotes>,
    flat: bool,
) -> Vec<OutlineRow> {
    let nodes = if flat {
        paths
            .iter()
            .map(|path| FolderNode {
                path: path.clone(),
                depth: 0,
                has_children: false,
            })
            .collect()
    } else {
        let collapsed = paths
            .iter()
            .filter(|path| !expanded.contains(*path))
            .cloned()
            .collect();
        folder_tree(paths, &collapsed)
    };
    let close = |rows: &mut Vec<OutlineRow>, node: FolderNode| {
        let depth = node.depth + 1;
        let Some(page) = notes.get(&node.path) else {
            return;
        };
        rows.extend(page.notes.iter().map(|(id, title)| OutlineRow::Note {
            id: id.clone(),
            title: title.clone(),
            depth,
        }));
        if page.more {
            rows.push(OutlineRow::More {
                folder: node.path,
                depth,
            });
        } else if page.notes.is_empty() && !node.has_children {
            rows.push(OutlineRow::Empty {
                folder: node.path,
                depth,
            });
        }
    };
    let mut rows = Vec::new();
    let mut open: Vec<FolderNode> = Vec::new();
    for node in nodes {
        while let Some(parent) = open.pop() {
            if !flat && is_in_folder(&node.path, &parent.path) {
                open.push(parent);
                break;
            }
            close(&mut rows, parent);
        }
        let is_expanded = expanded.contains(&node.path);
        rows.push(OutlineRow::Folder {
            path: node.path.clone(),
            depth: node.depth,
            expanded: is_expanded,
        });
        if is_expanded {
            open.push(node);
        }
    }
    while let Some(parent) = open.pop() {
        close(&mut rows, parent);
    }
    rows
}

pub type Claims = std::collections::HashMap<Arc<str>, Arc<str>>;

pub struct Target {
    pub path: Arc<str>,
    pub claim: Option<Arc<str>>,
    pub claims: Claims,
}

impl From<Arc<str>> for Target {
    fn from(path: Arc<str>) -> Self {
        Self {
            path,
            claim: None,
            claims: Claims::new(),
        }
    }
}

impl From<&str> for Target {
    fn from(path: &str) -> Self {
        Arc::<str>::from(path).into()
    }
}

fn insert_folder(path: &str, id: Option<&str>, expected: Option<u64>) -> TransactionStatement {
    let id = id.map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
    statement(
        format!(
            "INSERT INTO folders(id,path,created_at,updated_at) SELECT ?1,?2,{NOW},{NOW} WHERE NOT EXISTS(SELECT 1 FROM folders WHERE path=?2 AND deleted_at IS NULL)"
        ),
        vec![json!(id), json!(path)],
        expected,
    )
}

pub(super) fn insert_missing(folder: &Target) -> Vec<TransactionStatement> {
    let path = &*folder.path;
    let mut statements = Vec::new();
    let mut ancestor = String::new();
    for segment in path.split('/') {
        if !ancestor.is_empty() {
            ancestor.push('/');
        }
        ancestor.push_str(segment);
        let claim = match &folder.claim {
            Some(claim) if ancestor == path => Some(claim),
            _ => folder.claims.get(ancestor.as_str()),
        };
        statements.push(insert_folder(&ancestor, claim.map(|id| &**id), None));
    }
    statements
}

async fn ensure(executor: &DbExecutor, folder: &Target) -> Result<Value> {
    if let Some(claim) = &folder.claim {
        let rows = executor
            .execute(
                "SELECT * FROM folders WHERE id=?".into(),
                vec![json!(claim)],
            )
            .await
            .map_err(failure)?;
        if let Some(row) = rows.into_iter().next() {
            return if row["deleted_at"].is_null() {
                Ok(row)
            } else {
                Err(ServiceError::Conflict)
            };
        }
    }
    transaction(executor, insert_missing(folder)).await?;
    let rows = executor
        .execute(
            "SELECT * FROM folders WHERE path=? AND deleted_at IS NULL".into(),
            vec![json!(folder.path)],
        )
        .await
        .map_err(failure)?;
    rows.into_iter()
        .next()
        .filter(|row| {
            folder
                .claim
                .as_ref()
                .is_none_or(|claim| row["id"] == **claim)
        })
        .ok_or(ServiceError::Conflict)
}

pub(super) fn named(path: &str) -> Result<String> {
    let path = normalize_folder_path(path.trim()).map_err(failure)?;
    if path.is_empty() {
        return Err(failure("A folder name is required"));
    }
    Ok(path)
}

pub fn create(runtime: &RuntimeHandle, path: Arc<str>) -> Result<Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let path = named(&path)?;
        ensure(&services.executor, &path.as_str().into()).await?;
        filesystem(&services.vault)
            .create_folder(&path)
            .map_err(failure)?;
        Ok(path.into())
    })
}

pub fn create_exact(runtime: &RuntimeHandle, path: Arc<str>) -> Result<Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let path = validate_folder_path(&path)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| failure("A folder name is required"))?;
        ensure(&services.executor, &path.as_str().into()).await?;
        filesystem(&services.vault)
            .create_folder(&path)
            .map_err(failure)?;
        Ok(path.into())
    })
}

pub(super) fn valid_root_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['/', '\\', '\0', '\r', '\n'])
        && Path::new(name).file_name() == Some(name.as_ref())
        && validate_folder_path(name).is_some()
}

fn has_live_alias(
    dir: &Path,
    root: &Path,
    names: &std::collections::HashSet<&str>,
) -> Result<bool> {
    let existing = same_file::Handle::from_path(dir).map_err(failure)?;
    for name in names {
        let live = root.join(name);
        if live.is_dir() && same_file::Handle::from_path(live).map_err(failure)? == existing {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn create_root(
    runtime: &RuntimeHandle,
    name: Arc<str>,
    suggested_base: Option<&'static str>,
) -> Result<Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let rows = services
            .executor
            .execute(ALL_PATHS_SQL.into(), vec![])
            .await
            .map_err(failure)?;
        let names = rows
            .iter()
            .filter_map(|row| row["folder_path"].as_str()?.split(['/', '\\']).next())
            .filter(|name| Path::new(name).file_name() == Some(name.as_ref()))
            .collect::<std::collections::HashSet<_>>();
        let used = names
            .iter()
            .map(|name| name.to_lowercase())
            .collect::<std::collections::HashSet<_>>();
        let root = services.vault.join("sessions");
        std::fs::create_dir_all(&root).map_err(failure)?;
        let alternatives =
            (2..).map_while(|n| suggested_base.map(|base| Arc::<str>::from(format!("{base} {n}"))));
        for path in std::iter::once(name).chain(alternatives) {
            if !valid_root_name(&path) {
                return Err(failure("Enter a valid folder name."));
            }
            if used.contains(&path.to_lowercase()) {
                continue;
            }
            let dir = root.join(path.as_ref());
            let created = match std::fs::create_dir(&dir) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let deleted = services
                        .executor
                        .execute(
                            "SELECT 1 FROM folders WHERE path=? AND deleted_at IS NOT NULL LIMIT 1"
                                .into(),
                            vec![json!(path)],
                        )
                        .await
                        .map_err(failure)?;
                    if deleted.is_empty()
                        || !dir.symlink_metadata().map_err(failure)?.is_dir()
                        || std::fs::read_dir(&dir).map_err(failure)?.next().is_some()
                        || has_live_alias(&dir, &root, &names)?
                    {
                        continue;
                    }
                    false
                }
                Err(error) => return Err(failure(error)),
            };
            if let Err(error) = transaction(
                &services.executor,
                vec![insert_folder(&path, None, Some(1))],
            )
            .await
            {
                if created {
                    crate::log_err!(std::fs::remove_dir(dir));
                }
                return Err(error);
            }
            return Ok(path);
        }
        Err(ServiceError::Conflict)
    })
}

async fn refuse_recording(
    executor: &DbExecutor,
    path: &str,
    capture: Option<&CaptureService>,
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
        return Err(failure(RECORDING));
    }
    Ok(())
}

async fn unrecorded(
    executor: &DbExecutor,
    folder: &Target,
    capture: Option<&CaptureService>,
) -> Result<Value> {
    refuse_recording(executor, &folder.path, capture).await?;
    let row = ensure(executor, folder).await?;
    if let Some(path) = row["path"].as_str().filter(|path| *path != &*folder.path) {
        refuse_recording(executor, path, capture).await?;
    }
    Ok(row)
}

pub fn rename(
    runtime: &RuntimeHandle,
    old: Target,
    new: Arc<str>,
    capture: Option<CaptureService>,
) -> Result<Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let new = named(&new)?;
        let base = unrecorded(&services.executor, &old, capture.as_ref()).await?;
        rename_row(&services.executor, &services.vault, base, &new).await?;
        Ok(new.into())
    })
}

pub fn delete(
    runtime: &RuntimeHandle,
    folder: Target,
    capture: Option<CaptureService>,
) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let base = unrecorded(&services.executor, &folder, capture.as_ref()).await?;
        remove(&services.executor, &services.vault, base).await?;
        Ok(())
    })
}

pub enum Update {
    Instructions(Arc<str>),
    Icon(super::resource_list::Glyph),
}

pub fn update(runtime: &RuntimeHandle, folder: Target, update: Update) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let row = ensure(&services.executor, &folder).await?;
        let (column, value) = match update {
            Update::Instructions(text) => ("instructions", text.to_string()),
            Update::Icon(icon) => ("icon_json", icon.to_json()),
        };
        transaction(&services.executor, vec![statement(format!("UPDATE folders SET {column}=?,updated_at={NOW} WHERE id=? AND deleted_at IS NULL"),vec![json!(value),row["id"].clone()],Some(1))]).await
    })
}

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

pub struct StoredContext {
    pub id: Option<Arc<str>>,
    pub text: Arc<str>,
}

async fn stored_context(executor: &DbExecutor, path: &str) -> Result<StoredContext> {
    let rows = executor
        .execute(
            "SELECT id,instructions FROM folders WHERE path=? AND deleted_at IS NULL LIMIT 1"
                .into(),
            vec![json!(path)],
        )
        .await
        .map_err(failure)?;
    let column = |name: &str| rows.first().and_then(|row| row[name].as_str());
    Ok(StoredContext {
        id: column("id").map(Arc::from),
        text: column("instructions").unwrap_or_default().into(),
    })
}

pub fn context(runtime: &RuntimeHandle, path: Arc<str>) -> Result<Reply<StoredContext>> {
    runtime.read(CancellationToken::new(), move |services| async move {
        stored_context(&services.executor, &path).await
    })
}

#[cfg(test)]
pub fn instructions(runtime: &RuntimeHandle, path: Arc<str>) -> Result<Reply<Arc<str>>> {
    runtime.read(CancellationToken::new(), move |services| async move {
        Ok(stored_context(&services.executor, &path).await?.text)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deleted_spelling_cannot_reclaim_another_live_folders_directory() {
        futures::executor::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let original = "Café";
            let alias = "Cafe\u{301}";
            create(&runtime, original.into())
                .unwrap()
                .receive()
                .await
                .unwrap();
            delete(&runtime, original.into(), None)
                .unwrap()
                .receive()
                .await
                .unwrap();
            let shared = directory.path().join("vault/sessions").join(alias).exists();
            create(&runtime, alias.into())
                .unwrap()
                .receive()
                .await
                .unwrap();
            let result = create_root(&runtime, original.into(), None)
                .unwrap()
                .receive()
                .await;
            if shared {
                assert!(matches!(result, Err(ServiceError::Conflict)));
            } else {
                assert_eq!(&*result.unwrap(), original);
            }
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_folder_lists_its_notes_even_behind_thousands_of_newer_notes_elsewhere() {
        futures::executor::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let query = |sql: &'static str, params: Vec<Value>| {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
            };
            query(
                "INSERT INTO sessions (id, title, folder_path, created_at, deleted_at) VALUES
                    ('old-a', 'Kickoff', 'Archive', '2020-01-01T00:00:00Z', NULL),
                    ('old-b', 'Retro', 'Archive', '2020-01-02T00:00:00Z', NULL),
                    ('old-gone', 'Deleted', 'Archive', '2020-01-03T00:00:00Z', '2020-01-04T00:00:00Z')",
                vec![],
            )
            .await
            .unwrap();
            query(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5001)
                 INSERT INTO sessions (id, title, folder_path, created_at)
                 SELECT 'busy-' || i, 'Busy', 'Busy', '2026-01-01T00:00:00Z' FROM n",
                vec![],
            )
            .await
            .unwrap();
            let page = |folder: &str, limit: usize| {
                let rows = query(FOLDER_NOTES_SQL, vec![json!(folder), json!(limit + 1)]);
                async move { decode_notes(&rows.await.unwrap(), limit) }
            };
            let archive = page("Archive", NOTE_PAGE).await;
            assert_eq!(
                archive
                    .notes
                    .iter()
                    .map(|(id, _)| id.0.as_ref())
                    .collect::<Vec<_>>(),
                ["old-b", "old-a"]
            );
            assert!(!archive.more);
            let busy = page("Busy", NOTE_PAGE).await;
            assert_eq!((busy.notes.len(), busy.more), (NOTE_PAGE, true));
            let busy = page("Busy", 5001).await;
            assert_eq!((busy.notes.len(), busy.more), (5001, false));
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn a_deleted_empty_folder_can_be_created_again_without_reusing_its_record() {
        futures::executor::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let create = || create_root(&runtime, "Research".into(), None).unwrap();
            create().receive().await.unwrap();
            delete(&runtime, "Research".into(), None)
                .unwrap()
                .receive()
                .await
                .unwrap();
            create().receive().await.unwrap();
            let rows = runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT deleted_at FROM folders WHERE path='Research'".into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(
                rows.iter()
                    .filter(|row| row["deleted_at"].is_null())
                    .count(),
                1
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn sidebar_creation_reserves_distinct_names_before_the_tree_refreshes() {
        futures::executor::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let create = || create_root(&runtime, "New folder".into(), Some("New folder")).unwrap();
            let first = create();
            let second = create();
            assert_eq!(&*first.receive().await.unwrap(), "New folder");
            assert_eq!(&*second.receive().await.unwrap(), "New folder 2");
            let sessions = directory.path().join("vault/sessions");
            assert!(sessions.join("New folder 2").is_dir());
            std::fs::write(sessions.join("Blocked"), b"existing file").unwrap();
            for name in ["new folder", "Blocked"] {
                let reply = create_root(&runtime, name.into(), None).unwrap();
                assert!(matches!(reply.receive().await, Err(ServiceError::Conflict)));
            }
            let list = crate::workspace::folder_picker::load(&runtime)
                .unwrap()
                .receive()
                .await
                .unwrap();
            assert!(!list.known("Blocked"));
            assert_eq!(
                std::fs::read(sessions.join("Blocked")).unwrap(),
                b"existing file"
            );
            runtime.shutdown().await.unwrap();
        });
    }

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

    #[test]
    fn outline_lists_notes_after_subfolders_only_inside_expanded_folders() {
        let library = decode_library(&[
            json!({"folder_path": "work/Projects", "icon_json": null}),
            json!({"folder_path": "Empty", "icon_json": null}),
        ]);
        let mut notes = std::collections::HashMap::from([
            (
                Arc::from("work"),
                decode_notes(&[json!({"id": "plan", "title": "Planning"})], 1),
            ),
            (
                Arc::from("work/Projects"),
                decode_notes(
                    &[
                        json!({"id": "kickoff", "title": ""}),
                        json!({"id": "older", "title": "Older"}),
                    ],
                    1,
                ),
            ),
        ]);
        let outline = |notes: &std::collections::HashMap<Arc<str>, FolderNotes>,
                       expanded: &[&str],
                       flat: bool| {
            let expanded = expanded.iter().map(|path| Arc::from(*path)).collect();
            outline(&library.paths, &expanded, notes, flat)
                .into_iter()
                .map(|row| match row {
                    OutlineRow::Folder { path, depth, .. } => {
                        format!("{}{path}", "  ".repeat(depth))
                    }
                    OutlineRow::Note { id, depth, .. } => {
                        format!("{}- {}", "  ".repeat(depth), id.0)
                    }
                    OutlineRow::More { depth, .. } => format!("{}(more)", "  ".repeat(depth)),
                    OutlineRow::Empty { depth, .. } => format!("{}(empty)", "  ".repeat(depth)),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(outline(&notes, &[], false), ["Empty", "work"]);
        assert_eq!(
            outline(&notes, &["Empty", "work"], false),
            ["Empty", "work", "  work/Projects", "  - plan"]
        );
        notes.insert("Empty".into(), decode_notes(&[], 1));
        assert_eq!(
            outline(&notes, &["Empty", "work"], false),
            ["Empty", "  (empty)", "work", "  work/Projects", "  - plan"]
        );
        assert_eq!(
            outline(&notes, &["work", "work/Projects"], false),
            [
                "Empty",
                "work",
                "  work/Projects",
                "    - kickoff",
                "    (more)",
                "  - plan"
            ]
        );
        assert_eq!(
            outline(&notes, &["work"], true),
            ["Empty", "work", "  - plan", "work/Projects"]
        );
    }
}

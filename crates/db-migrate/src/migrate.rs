use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use anlg_db_core::Db;
use sqlx::migrate::{
    AppliedMigration, Migrate, MigrateError as SqlxMigrateError, Migration, MigrationType,
};
use sqlx::pool::PoolConnection;
use sqlx::{Connection, Executor, SqlSafeStr, Sqlite, SqliteConnection};

use crate::error::MigrateError;
use crate::schema::{DbSchema, MigrationScope, MigrationStep};

const MIGRATIONS_TABLE: &str = "_sqlx_migrations";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TransactionMode {
    Transactional,
    NoTransaction,
}

struct ResolvedMigration {
    migration: Migration,
    scope: MigrationScope,
    breaking: bool,
    transaction_mode: TransactionMode,
}

struct ResolvedManifest {
    migrations: Vec<ResolvedMigration>,
    known_versions: HashSet<i64>,
    max_known_version: i64,
}

struct MigrationLock<'conn> {
    tx: sqlx::Transaction<'conn, Sqlite>,
}

impl<'conn> MigrationLock<'conn> {
    async fn acquire(conn: &'conn mut PoolConnection<Sqlite>) -> Result<Self, MigrateError> {
        let tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        Ok(Self { tx })
    }

    fn conn(&mut self) -> &mut SqliteConnection {
        &mut self.tx
    }

    async fn commit(self) -> Result<(), sqlx::Error> {
        self.tx.commit().await
    }

    async fn rollback(self) -> Result<(), sqlx::Error> {
        self.tx.rollback().await
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AlterWindowState {
    Inactive,
    Open { table_name: &'static str },
    Committed { table_name: &'static str },
    Aborted { table_name: &'static str },
    AbortFailed { table_name: &'static str },
}

struct AlterWindow {
    state: AlterWindowState,
}

impl AlterWindow {
    fn inactive() -> Self {
        Self {
            state: AlterWindowState::Inactive,
        }
    }

    fn state(&self) -> AlterWindowState {
        self.state
    }

    async fn enter(
        &mut self,
        conn: &mut SqliteConnection,
        table_name: &'static str,
    ) -> Result<(), SqlxMigrateError> {
        debug_assert_eq!(self.state, AlterWindowState::Inactive);
        anlg_db_core::cloudsync_begin_alter_on(&mut *conn, table_name)
            .await
            .map_err(cloudsync_error)?;
        self.state = AlterWindowState::Open { table_name };
        Ok(())
    }

    async fn commit(&mut self, conn: &mut SqliteConnection) -> Result<(), SqlxMigrateError> {
        match self.state {
            AlterWindowState::Inactive => Ok(()),
            AlterWindowState::Open { table_name } => {
                anlg_db_core::cloudsync_commit_alter_on(&mut *conn, table_name)
                    .await
                    .map_err(cloudsync_error)?;
                self.state = AlterWindowState::Committed { table_name };
                Ok(())
            }
            other => unreachable!("cannot commit cloudsync alter window from state {other:?}"),
        }
    }

    fn mark_aborted_by_rollback(&mut self) {
        if let AlterWindowState::Open { table_name } = self.state {
            self.state = AlterWindowState::Aborted { table_name };
        }
    }

    fn mark_abort_failed(&mut self) {
        if let AlterWindowState::Open { table_name } = self.state {
            self.state = AlterWindowState::AbortFailed { table_name };
        }
    }

    // `cloudsync_begin_alter` opens `SAVEPOINT cloudsync_alter`; in `-- no-transaction`
    // mode there is no enclosing migration transaction, so aborting rolls back and releases
    // that savepoint explicitly to restore triggers and return the connection to autocommit.
    async fn abort_standalone(
        &mut self,
        conn: &mut SqliteConnection,
    ) -> Result<(), (&'static str, sqlx::Error)> {
        let AlterWindowState::Open { table_name } = self.state else {
            return Ok(());
        };

        let result = match sqlx::query("ROLLBACK TO SAVEPOINT cloudsync_alter")
            .execute(&mut *conn)
            .await
        {
            Ok(_) => sqlx::query("RELEASE SAVEPOINT cloudsync_alter")
                .execute(&mut *conn)
                .await
                .map(|_| ()),
            Err(err) => Err(err),
        };

        match result {
            Ok(()) => {
                self.state = AlterWindowState::Aborted { table_name };
                Ok(())
            }
            Err(err) => {
                self.state = AlterWindowState::AbortFailed { table_name };
                Err((table_name, err))
            }
        }
    }

    fn assert_settled(&self) {
        debug_assert!(
            !matches!(self.state, AlterWindowState::Open { .. }),
            "cloudsync alter window left open: {:?}",
            self.state
        );
    }
}

struct ProgressTracker<F> {
    on_progress: F,
    total: Option<usize>,
    completed: usize,
}

impl<F: FnMut(crate::MigrationProgress)> ProgressTracker<F> {
    fn new(on_progress: F) -> Self {
        Self {
            on_progress,
            total: None,
            completed: 0,
        }
    }

    fn init_total(&mut self, pending_count: usize) {
        if self.total.is_none() && pending_count > 0 {
            self.total = Some(pending_count);
        }
    }

    fn before_step(&mut self) {
        if self.completed == 0
            && let Some(total) = self.total
        {
            (self.on_progress)(crate::MigrationProgress {
                completed: 0,
                total,
            });
        }
    }

    fn after_step(&mut self) {
        self.completed += 1;
        if let Some(total) = self.total {
            (self.on_progress)(crate::MigrationProgress {
                completed: self.completed,
                total,
            });
        }
    }
}

enum StepOutcome {
    Done,
    Continue,
}

enum LockedStepAction<'m> {
    CommittedTransactional {
        remaining: VecDeque<&'m ResolvedMigration>,
        data_version: i64,
    },
    ClaimedNoTransaction {
        step: &'m ResolvedMigration,
        alter_target: Option<&'static str>,
        has_more: bool,
    },
}

struct ValidatedPlan<'m> {
    pending: VecDeque<&'m ResolvedMigration>,
    data_version: i64,
}

struct MigrationSession<'db, 'm, F> {
    db: &'db Db,
    conn: PoolConnection<Sqlite>,
    progress: ProgressTracker<F>,
    plan: Option<ValidatedPlan<'m>>,
}

impl<'db, 'm, F: FnMut(crate::MigrationProgress) + Send> MigrationSession<'db, 'm, F> {
    fn new(db: &'db Db, conn: PoolConnection<Sqlite>, on_progress: F) -> Self {
        Self {
            db,
            conn,
            progress: ProgressTracker::new(on_progress),
            plan: None,
        }
    }

    async fn run(mut self, manifest: &'m ResolvedManifest) -> Result<(), MigrateError> {
        loop {
            match self.run_next_step(manifest).await? {
                StepOutcome::Done => return Ok(()),
                StepOutcome::Continue => {}
            }
        }
    }

    async fn run_next_step(
        &mut self,
        manifest: &'m ResolvedManifest,
    ) -> Result<StepOutcome, MigrateError> {
        let mut lock = MigrationLock::acquire(&mut self.conn).await?;

        let current_data_version = match read_data_version(lock.conn()).await {
            Ok(version) => version,
            Err(err) => return Err(rollback_lock(lock, err.into()).await),
        };

        // Reuse the validated pending queue across consecutive transactional
        // commits while `PRAGMA data_version` confirms no other connection has
        // modified the database since our last commit. Any external write or
        // `-- no-transaction` lock yield triggers a full history re-validation.
        let (mut pending, data_version) = match self.plan.take() {
            Some(plan) if plan.data_version == current_data_version => {
                (plan.pending, plan.data_version)
            }
            _ => match validate_and_collect_pending(lock.conn(), manifest).await {
                Ok(pending) => (pending, current_data_version),
                Err(validation_error) => {
                    return Err(rollback_lock(lock, validation_error).await);
                }
            },
        };

        let Some(step) = pending.pop_front() else {
            return match lock.commit().await {
                Ok(()) => Ok(StepOutcome::Done),
                Err(commit_err) => {
                    Err(finalize_commit_failure(&mut self.conn, commit_err.into()).await)
                }
            };
        };

        let has_more = !pending.is_empty();
        self.progress.init_total(pending.len() + 1);
        self.progress.before_step();

        let action = match step.transaction_mode {
            TransactionMode::Transactional => {
                let mut alter_window = AlterWindow::inactive();
                match execute_transactional_step_body(self.db, lock.conn(), step, &mut alter_window)
                    .await
                {
                    Ok(()) => {
                        alter_window.assert_settled();
                        match lock.commit().await {
                            Ok(()) => LockedStepAction::CommittedTransactional {
                                remaining: pending,
                                data_version,
                            },
                            Err(commit_err) => {
                                let migration_error = SqlxMigrateError::ExecuteMigration(
                                    commit_err,
                                    step.migration.version,
                                )
                                .into();
                                return Err(finalize_commit_failure(
                                    &mut self.conn,
                                    migration_error,
                                )
                                .await);
                            }
                        }
                    }
                    Err(migration_error) => {
                        return Err(rollback_transactional_step(
                            lock,
                            step.migration.version,
                            &mut alter_window,
                            migration_error,
                        )
                        .await);
                    }
                }
            }
            TransactionMode::NoTransaction => {
                debug_assert!(!step.breaking);
                let claim_result: Result<Option<&'static str>, SqlxMigrateError> = async {
                    let alter_target =
                        resolve_alter_target(self.db, lock.conn(), step.scope).await?;
                    // Claim the version atomically inside BEGIN IMMEDIATE before yielding to
                    // autocommit so a concurrent opener sees `Dirty(version)` and cannot run
                    // the same autocommit SQL a second time.
                    claim_no_transaction_migration(lock.conn(), &step.migration).await?;
                    Ok(alter_target)
                }
                .await;

                match claim_result {
                    Ok(alter_target) => match lock.commit().await {
                        Ok(()) => LockedStepAction::ClaimedNoTransaction {
                            step,
                            alter_target,
                            has_more,
                        },
                        Err(commit_err) => {
                            return Err(
                                finalize_commit_failure(&mut self.conn, commit_err.into()).await
                            );
                        }
                    },
                    Err(claim_error) => {
                        return Err(rollback_lock(lock, claim_error.into()).await);
                    }
                }
            }
        };

        match action {
            LockedStepAction::CommittedTransactional {
                remaining,
                data_version,
            } => {
                let has_more = !remaining.is_empty();
                if has_more {
                    self.plan = Some(ValidatedPlan {
                        pending: remaining,
                        data_version,
                    });
                }
                self.progress.after_step();
                Ok(if has_more {
                    StepOutcome::Continue
                } else {
                    StepOutcome::Done
                })
            }
            LockedStepAction::ClaimedNoTransaction {
                step,
                alter_target,
                has_more,
            } => {
                apply_claimed_no_transaction_step(&mut self.conn, step, alter_target).await?;
                self.progress.after_step();
                Ok(if has_more {
                    StepOutcome::Continue
                } else {
                    StepOutcome::Done
                })
            }
        }
    }
}

pub(crate) async fn run_migrations(
    db: &Db,
    schema: DbSchema,
    on_progress: impl FnMut(crate::MigrationProgress) + Send,
) -> Result<(), MigrateError> {
    let manifest = resolve_migrations(schema)?;
    let conn = db.pool().acquire().await?;
    let session = MigrationSession::new(db, conn, on_progress);
    session.run(&manifest).await
}

async fn read_data_version(conn: &mut SqliteConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(&mut *conn)
        .await
}

async fn validate_and_collect_pending<'m>(
    conn: &mut SqliteConnection,
    manifest: &'m ResolvedManifest,
) -> Result<VecDeque<&'m ResolvedMigration>, MigrateError> {
    <SqliteConnection as Migrate>::ensure_migrations_table(conn, MIGRATIONS_TABLE).await?;
    let min_supported_version = ensure_schema_compat_table(conn).await?;

    if let Some(version) =
        <SqliteConnection as Migrate>::dirty_version(conn, MIGRATIONS_TABLE).await?
    {
        return Err(SqlxMigrateError::Dirty(version).into());
    }

    let applied_migrations =
        <SqliteConnection as Migrate>::list_applied_migrations(conn, MIGRATIONS_TABLE).await?;
    let max_known_version = manifest.max_known_version;
    let max_applied_version = applied_migrations
        .iter()
        .map(|migration| migration.version)
        .max()
        .unwrap_or(0);
    validate_applied_migrations(
        &applied_migrations,
        &manifest.known_versions,
        max_known_version,
    )?;

    // A database written by a newer build is fine to keep using as long as
    // none of its extra migrations were marked "-- breaking"; the compat
    // floor records the newest breaking migration ever applied.
    if min_supported_version > max_known_version {
        return Err(MigrateError::SchemaFromNewerApp {
            min_supported_version,
            max_known_version,
        });
    }

    let applied_by_version: HashMap<_, _> = applied_migrations
        .into_iter()
        .map(|migration| (migration.version, migration))
        .collect();

    if max_applied_version > max_known_version
        && let Some(step) = manifest.migrations.iter().find(|step| {
            !step.migration.migration_type.is_down_migration()
                && !applied_by_version.contains_key(&step.migration.version)
        })
    {
        return Err(MigrateError::DatabaseAhead {
            missing_version: step.migration.version,
            max_applied_version,
        });
    }

    let mut pending = VecDeque::new();
    for step in &manifest.migrations {
        if step.migration.migration_type.is_down_migration() {
            continue;
        }
        match applied_by_version.get(&step.migration.version) {
            Some(applied) => {
                if step.migration.checksum != applied.checksum {
                    return Err(SqlxMigrateError::VersionMismatch(step.migration.version).into());
                }
            }
            None => pending.push_back(step),
        }
    }

    Ok(pending)
}

async fn execute_transactional_step_body(
    db: &Db,
    conn: &mut SqliteConnection,
    step: &ResolvedMigration,
    alter_window: &mut AlterWindow,
) -> Result<(), SqlxMigrateError> {
    let start = Instant::now();

    // Keep the compat-floor bump inside the migration's transaction so any
    // execution or deferred-FK commit failure restores the previous floor.
    if step.breaking {
        raise_min_supported_version(conn, step.migration.version)
            .await
            .map_err(SqlxMigrateError::from)?;
    }

    if let Some(cs_table) = resolve_alter_target(db, conn, step.scope).await? {
        alter_window.enter(conn, cs_table).await?;
    }

    execute_migration_sql(conn, &step.migration).await?;
    record_applied_migration(conn, &step.migration, start.elapsed()).await?;
    alter_window.commit(conn).await?;
    Ok(())
}

async fn rollback_lock(lock: MigrationLock<'_>, migration_error: MigrateError) -> MigrateError {
    match lock.rollback().await {
        Ok(()) => migration_error,
        Err(release_error) => MigrateError::LockReleaseFailed {
            migration_error: Box::new(migration_error),
            release_error,
        },
    }
}

async fn rollback_transactional_step(
    lock: MigrationLock<'_>,
    version: i64,
    alter_window: &mut AlterWindow,
    migration_error: SqlxMigrateError,
) -> MigrateError {
    match lock.rollback().await {
        Ok(()) => {
            alter_window.mark_aborted_by_rollback();
            alter_window.assert_settled();
            migration_error.into()
        }
        Err(release_error) => {
            let error = match alter_window.state() {
                AlterWindowState::Open { table_name } => {
                    alter_window.mark_abort_failed();
                    MigrateError::CloudsyncAlterAbortFailed {
                        version,
                        table_name,
                        migration_error: Box::new(migration_error),
                        abort_error: release_error,
                    }
                }
                _ => MigrateError::LockReleaseFailed {
                    migration_error: Box::new(migration_error.into()),
                    release_error,
                },
            };
            alter_window.assert_settled();
            error
        }
    }
}

// `sqlx::Transaction::commit()` consumes `self`, so a failed `COMMIT` (for example a
// deferred foreign-key violation) queues an async `ROLLBACK` on Drop. Flushing with
// `ping()` ensures SQLite finishes rolling back and releasing its lock before we return.
async fn finalize_commit_failure(
    conn: &mut PoolConnection<Sqlite>,
    migration_error: MigrateError,
) -> MigrateError {
    if let Err(release_error) = conn.ping().await {
        return MigrateError::LockReleaseFailed {
            migration_error: Box::new(migration_error),
            release_error,
        };
    }

    if conn.is_in_transaction() {
        return MigrateError::LockReleaseFailed {
            migration_error: Box::new(migration_error),
            release_error: sqlx::Error::Protocol(
                "SQLite connection remained in transaction after commit failure rollback".into(),
            ),
        };
    }

    migration_error
}

async fn apply_claimed_no_transaction_step(
    conn: &mut PoolConnection<Sqlite>,
    step: &ResolvedMigration,
    alter_target: Option<&'static str>,
) -> Result<(), MigrateError> {
    let start = Instant::now();

    match alter_target {
        None => {
            // In plain autocommit mode, an error may follow already-committed statements,
            // so leave the `success = FALSE` claim row in place for dirty-version detection.
            execute_migration_sql(conn, &step.migration).await?;

            let mut finish_lock = MigrationLock::acquire(conn).await?;
            if let Err(err) = complete_claimed_migration(
                finish_lock.conn(),
                step.migration.version,
                start.elapsed(),
            )
            .await
            {
                return Err(rollback_lock(finish_lock, err.into()).await);
            }

            if let Err(commit_err) = finish_lock.commit().await {
                return Err(finalize_commit_failure(conn, commit_err.into()).await);
            }

            Ok(())
        }
        Some(cs_table) => {
            let mut alter_window = AlterWindow::inactive();
            if let Err(enter_err) = alter_window.enter(conn, cs_table).await {
                return match clear_claimed_migration(conn, step.migration.version).await {
                    Ok(()) => Err(enter_err.into()),
                    Err(release_error) => Err(MigrateError::LockReleaseFailed {
                        migration_error: Box::new(enter_err.into()),
                        release_error,
                    }),
                };
            }

            let body_result: Result<(), SqlxMigrateError> = async {
                execute_migration_sql(conn, &step.migration).await?;
                complete_claimed_migration(conn, step.migration.version, start.elapsed()).await?;
                alter_window.commit(conn).await?;
                Ok(())
            }
            .await;

            match body_result {
                Ok(()) => {
                    alter_window.assert_settled();
                    Ok(())
                }
                Err(migration_error) => match alter_window.abort_standalone(conn).await {
                    Ok(()) => {
                        alter_window.assert_settled();
                        // `SAVEPOINT cloudsync_alter` rolled back the entire DDL body, so the
                        // claim row can be cleared safely for a clean retry.
                        match clear_claimed_migration(conn, step.migration.version).await {
                            Ok(()) => Err(migration_error.into()),
                            Err(release_error) => Err(MigrateError::LockReleaseFailed {
                                migration_error: Box::new(migration_error.into()),
                                release_error,
                            }),
                        }
                    }
                    Err((table_name, abort_error)) => {
                        alter_window.assert_settled();
                        // Keep the `success = FALSE` claim row because aborting the alter
                        // window failed and partial DDL may have already escaped.
                        Err(MigrateError::CloudsyncAlterAbortFailed {
                            version: step.migration.version,
                            table_name,
                            migration_error: Box::new(migration_error),
                            abort_error,
                        })
                    }
                },
            }
        }
    }
}

async fn resolve_alter_target(
    db: &Db,
    conn: &mut SqliteConnection,
    scope: MigrationScope,
) -> Result<Option<&'static str>, SqlxMigrateError> {
    let MigrationScope::CloudsyncAlter { table_name } = scope else {
        return Ok(None);
    };

    let enabled = db.cloudsync_enabled()
        && anlg_db_core::cloudsync_is_enabled_on(&mut *conn, table_name)
            .await
            .map_err(cloudsync_error)?;

    Ok(enabled.then_some(table_name))
}

async fn execute_migration_sql(
    conn: &mut SqliteConnection,
    migration: &Migration,
) -> Result<(), SqlxMigrateError> {
    conn.execute(migration.sql.clone())
        .await
        .map_err(|err| SqlxMigrateError::ExecuteMigration(err, migration.version))?;
    Ok(())
}

async fn record_applied_migration(
    conn: &mut SqliteConnection,
    migration: &Migration,
    elapsed: Duration,
) -> Result<(), SqlxMigrateError> {
    let elapsed_nanos = i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX);
    sqlx::query(
        r#"
INSERT INTO _sqlx_migrations ( version, description, success, checksum, execution_time )
VALUES ( ?1, ?2, TRUE, ?3, ?4 )
        "#,
    )
    .bind(migration.version)
    .bind(&*migration.description)
    .bind(&*migration.checksum)
    .bind(elapsed_nanos)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

async fn claim_no_transaction_migration(
    conn: &mut SqliteConnection,
    migration: &Migration,
) -> Result<(), SqlxMigrateError> {
    sqlx::query(
        r#"
INSERT INTO _sqlx_migrations ( version, description, success, checksum, execution_time )
VALUES ( ?1, ?2, FALSE, ?3, -1 )
        "#,
    )
    .bind(migration.version)
    .bind(&*migration.description)
    .bind(&*migration.checksum)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

async fn complete_claimed_migration(
    conn: &mut SqliteConnection,
    version: i64,
    elapsed: Duration,
) -> Result<(), SqlxMigrateError> {
    let elapsed_nanos = i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX);
    let result = sqlx::query(
        r#"
UPDATE _sqlx_migrations
SET success = TRUE, execution_time = ?1
WHERE version = ?2 AND success = FALSE
        "#,
    )
    .bind(elapsed_nanos)
    .bind(version)
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() != 1 {
        return Err(SqlxMigrateError::Dirty(version));
    }

    Ok(())
}

async fn clear_claimed_migration(
    conn: &mut PoolConnection<Sqlite>,
    version: i64,
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let delete_result = sqlx::query(
        r#"
DELETE FROM _sqlx_migrations
WHERE version = ?1 AND success = FALSE
        "#,
    )
    .bind(version)
    .execute(&mut *tx)
    .await;

    if let Err(err) = delete_result {
        let _ = tx.rollback().await;
        return Err(err);
    }

    if let Err(commit_err) = tx.commit().await {
        let _ = conn.ping().await;
        return Err(commit_err);
    }

    Ok(())
}

fn validate_applied_migrations(
    applied_migrations: &[AppliedMigration],
    known_versions: &HashSet<i64>,
    max_known_version: i64,
) -> Result<(), SqlxMigrateError> {
    for applied_migration in applied_migrations {
        if known_versions.contains(&applied_migration.version) {
            continue;
        }
        // Versions above everything this build knows come from a newer build
        // and are tolerated (subject to the compat floor); an unknown version
        // interleaved with known ones means a divergent history.
        if applied_migration.version <= max_known_version {
            return Err(SqlxMigrateError::VersionMissing(applied_migration.version));
        }
    }

    Ok(())
}

// A step whose leading comment block contains a "-- breaking" line makes the
// schema unreadable by builds that don't include it (e.g. dropped or renamed
// columns); applying it raises the compat floor so older builds refuse to
// open the database with a clear "update Anarlog" message instead of
// misbehaving on a schema they don't understand.
fn is_breaking_step(sql: &str) -> bool {
    sql.lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with("--"))
        .any(|line| line == "-- breaking")
}

// Match sqlx's `-- no-transaction` detection: only scripts that begin with
// `-- no-transaction` opt out of transactions, so descriptive leading comments
// never silently turn a transactional migration into autocommit.
fn is_no_transaction_step(sql: &str) -> bool {
    sql.starts_with("-- no-transaction")
}

async fn ensure_schema_compat_table(conn: &mut SqliteConnection) -> Result<i64, sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS _anlg_schema_compat ( \
             id INTEGER PRIMARY KEY CHECK (id = 0), \
             min_supported_version INTEGER NOT NULL \
         )",
    )
    .execute(&mut *conn)
    .await?;

    if let Some(min_supported_version) = sqlx::query_scalar::<_, i64>(
        "SELECT min_supported_version FROM _anlg_schema_compat WHERE id = 0",
    )
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(min_supported_version);
    }

    sqlx::query(
        "INSERT OR IGNORE INTO _anlg_schema_compat (id, min_supported_version) VALUES (0, 0)",
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query_scalar("SELECT min_supported_version FROM _anlg_schema_compat WHERE id = 0")
        .fetch_one(&mut *conn)
        .await
}

async fn raise_min_supported_version(
    conn: &mut SqliteConnection,
    version: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE _anlg_schema_compat \
         SET min_supported_version = MAX(min_supported_version, ?1) \
         WHERE id = 0",
    )
    .bind(version)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

fn resolve_migrations(schema: DbSchema) -> Result<ResolvedManifest, MigrateError> {
    let mut seen_versions = HashMap::with_capacity(schema.steps.len());
    let mut migrations = Vec::with_capacity(schema.steps.len());

    for step in schema.steps {
        validate_step(schema, step)?;

        let (version, description) = parse_step_id(step.id)?;

        if let Some(first_step_id) = seen_versions.insert(version, step.id) {
            return Err(MigrateError::DuplicateStepVersion {
                version,
                first_step_id,
                second_step_id: step.id,
            });
        }

        let no_tx = is_no_transaction_step(step.sql);
        let breaking = is_breaking_step(step.sql);
        if breaking && no_tx {
            return Err(MigrateError::BreakingNoTransactionStep { step_id: step.id });
        }

        migrations.push(ResolvedMigration {
            migration: Migration::new(
                version,
                Cow::Borrowed(description),
                MigrationType::Simple,
                step.sql.into_sql_str(),
                no_tx,
            ),
            scope: step.scope,
            breaking,
            transaction_mode: if no_tx {
                TransactionMode::NoTransaction
            } else {
                TransactionMode::Transactional
            },
        });
    }

    migrations.sort_by_key(|step| step.migration.version);
    let max_known_version = migrations
        .last()
        .map(|step| step.migration.version)
        .unwrap_or(0);
    let known_versions = seen_versions.into_keys().collect();
    Ok(ResolvedManifest {
        migrations,
        known_versions,
        max_known_version,
    })
}

fn validate_step(schema: DbSchema, step: &MigrationStep) -> Result<(), MigrateError> {
    let MigrationScope::CloudsyncAlter { table_name } = step.scope else {
        return Ok(());
    };

    if (schema.validate_cloudsync_table)(table_name) {
        return Ok(());
    }

    Err(MigrateError::InvalidCloudsyncStep {
        step_id: step.id,
        table_name,
    })
}

fn parse_step_id(step_id: &'static str) -> Result<(i64, &'static str), MigrateError> {
    let Some((version, description)) = step_id.split_once('_') else {
        return Err(MigrateError::InvalidStepId { step_id });
    };

    let version = version
        .parse::<i64>()
        .ok()
        .filter(|version| *version > 0)
        .ok_or(MigrateError::InvalidStepId { step_id })?;

    if description.is_empty() {
        return Err(MigrateError::InvalidStepId { step_id });
    }

    Ok((version, description))
}

fn cloudsync_error(err: impl std::error::Error + Send + Sync + 'static) -> SqlxMigrateError {
    SqlxMigrateError::Execute(sqlx::Error::config(err))
}

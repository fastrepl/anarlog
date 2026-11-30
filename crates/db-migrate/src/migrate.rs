use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LockReleasePolicy {
    Rollback,
    CommitCompletedSteps,
}

struct MigrationLock<'conn> {
    tx: sqlx::Transaction<'conn, Sqlite>,
    release_policy: LockReleasePolicy,
}

impl<'conn> MigrationLock<'conn> {
    async fn acquire(conn: &'conn mut PoolConnection<Sqlite>) -> Result<Self, MigrateError> {
        let tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        Ok(Self {
            tx,
            release_policy: LockReleasePolicy::Rollback,
        })
    }

    fn conn(&mut self) -> &mut SqliteConnection {
        &mut self.tx
    }

    fn mark_step_completed(&mut self) {
        self.release_policy = LockReleasePolicy::CommitCompletedSteps;
    }

    fn mark_rollback_required(&mut self) {
        self.release_policy = LockReleasePolicy::Rollback;
    }

    async fn release(self, commit: bool) -> Result<(), sqlx::Error> {
        if commit {
            self.tx.commit().await
        } else {
            self.tx.rollback().await
        }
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

    fn mark_aborted_by_savepoint_rollback(&mut self) {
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
    // mode there is no enclosing step savepoint, so aborting rolls back and releases that
    // savepoint explicitly to restore triggers and return the connection to autocommit.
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

enum CycleOutcome<'m> {
    Done,
    RunNoTransactionStep(&'m ResolvedMigration),
}

struct TransactionalStepFailure {
    error: MigrateError,
    savepoint_rolled_back: bool,
}

struct MigrationSession<'db, F> {
    db: &'db Db,
    conn: PoolConnection<Sqlite>,
    progress: ProgressTracker<F>,
}

impl<'db, F: FnMut(crate::MigrationProgress) + Send> MigrationSession<'db, F> {
    fn new(db: &'db Db, conn: PoolConnection<Sqlite>, on_progress: F) -> Self {
        Self {
            db,
            conn,
            progress: ProgressTracker::new(on_progress),
        }
    }

    async fn run(mut self, migrations: &[ResolvedMigration]) -> Result<(), MigrateError> {
        loop {
            let cycle = self.run_locked_cycle(migrations).await?;
            match cycle {
                CycleOutcome::Done => return Ok(()),
                CycleOutcome::RunNoTransactionStep(step) => {
                    self.progress.before_step();
                    apply_no_transaction_step(self.db, &mut self.conn, step).await?;
                    self.progress.after_step();
                }
            }
        }
    }

    async fn run_locked_cycle<'m>(
        &mut self,
        migrations: &'m [ResolvedMigration],
    ) -> Result<CycleOutcome<'m>, MigrateError> {
        let mut lock = MigrationLock::acquire(&mut self.conn).await?;
        let outcome =
            validate_and_apply_transactional(self.db, &mut lock, migrations, &mut self.progress)
                .await;
        let should_commit =
            outcome.is_ok() || lock.release_policy == LockReleasePolicy::CommitCompletedSteps;
        let release_result = lock.release(should_commit).await;

        match (outcome, release_result) {
            (Ok(cycle), Ok(())) => Ok(cycle),
            (Ok(_), Err(release_error)) => Err(release_error.into()),
            (Err(migration_error), Ok(())) => Err(migration_error),
            (Err(migration_error), Err(release_error)) => Err(MigrateError::LockReleaseFailed {
                migration_error: Box::new(migration_error),
                release_error,
            }),
        }
    }
}

pub(crate) async fn run_migrations(
    db: &Db,
    schema: DbSchema,
    on_progress: impl FnMut(crate::MigrationProgress) + Send,
) -> Result<(), MigrateError> {
    let migrations = resolve_migrations(schema)?;
    let conn = db.pool().acquire().await?;
    let session = MigrationSession::new(db, conn, on_progress);
    session.run(&migrations).await
}

async fn validate_and_apply_transactional<'m, F: FnMut(crate::MigrationProgress)>(
    db: &Db,
    lock: &mut MigrationLock<'_>,
    migrations: &'m [ResolvedMigration],
    progress: &mut ProgressTracker<F>,
) -> Result<CycleOutcome<'m>, MigrateError> {
    let pending = {
        let conn = lock.conn();
        <SqliteConnection as Migrate>::ensure_migrations_table(conn, MIGRATIONS_TABLE).await?;
        ensure_schema_compat_table(conn).await?;

        if let Some(version) =
            <SqliteConnection as Migrate>::dirty_version(conn, MIGRATIONS_TABLE).await?
        {
            return Err(SqlxMigrateError::Dirty(version).into());
        }

        let applied_migrations =
            <SqliteConnection as Migrate>::list_applied_migrations(conn, MIGRATIONS_TABLE).await?;
        let max_known_version = migrations
            .iter()
            .map(|step| step.migration.version)
            .max()
            .unwrap_or(0);
        let max_applied_version = applied_migrations
            .iter()
            .map(|migration| migration.version)
            .max()
            .unwrap_or(0);
        validate_applied_migrations(&applied_migrations, migrations, max_known_version)?;

        // A database written by a newer build is fine to keep using as long as
        // none of its extra migrations were marked "-- breaking"; the compat
        // floor records the newest breaking migration ever applied.
        let min_supported_version = read_min_supported_version(conn).await?;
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
            && let Some(step) = migrations.iter().find(|step| {
                !step.migration.migration_type.is_down_migration()
                    && !applied_by_version.contains_key(&step.migration.version)
            })
        {
            return Err(MigrateError::DatabaseAhead {
                missing_version: step.migration.version,
                max_applied_version,
            });
        }

        let mut pending = Vec::new();
        for step in migrations {
            if step.migration.migration_type.is_down_migration() {
                continue;
            }
            match applied_by_version.get(&step.migration.version) {
                Some(applied) => {
                    if step.migration.checksum != applied.checksum {
                        return Err(
                            SqlxMigrateError::VersionMismatch(step.migration.version).into()
                        );
                    }
                }
                None => pending.push(step),
            }
        }
        pending
    };

    progress.init_total(pending.len());

    for step in pending {
        if step.transaction_mode == TransactionMode::NoTransaction {
            // Release the outer BEGIN IMMEDIATE transaction so SQLite runs the step in
            // genuine autocommit mode (required for statements like PRAGMA foreign_keys
            // or VACUUM), then re-acquire and re-validate before any later steps.
            return Ok(CycleOutcome::RunNoTransactionStep(step));
        }

        progress.before_step();
        match apply_transactional_step(db, lock, step).await {
            Ok(()) => {
                lock.mark_step_completed();
                progress.after_step();
            }
            Err(failure) => {
                if !failure.savepoint_rolled_back {
                    lock.mark_rollback_required();
                }
                return Err(failure.error);
            }
        }
    }

    Ok(CycleOutcome::Done)
}

async fn apply_transactional_step(
    db: &Db,
    lock: &mut MigrationLock<'_>,
    step: &ResolvedMigration,
) -> Result<(), TransactionalStepFailure> {
    let start = Instant::now();
    let conn = lock.conn();

    if let Err(err) = sqlx::query("SAVEPOINT anlg_migrate_step")
        .execute(&mut *conn)
        .await
    {
        return Err(TransactionalStepFailure {
            error: err.into(),
            savepoint_rolled_back: true,
        });
    }

    let mut alter_window = AlterWindow::inactive();
    let body_result: Result<(), SqlxMigrateError> = async {
        // Keep the compat-floor bump inside the step savepoint so any rollback
        // leaves older builds able to open the unchanged schema.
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
    .await;

    match body_result {
        Ok(()) => {
            alter_window.assert_settled();
            match sqlx::query("RELEASE SAVEPOINT anlg_migrate_step")
                .execute(&mut *conn)
                .await
            {
                Ok(_) => Ok(()),
                Err(release_err) => {
                    let rolled_back = rollback_step_savepoint(conn).await.is_ok()
                        && matches!(alter_window.state(), AlterWindowState::Inactive);
                    Err(TransactionalStepFailure {
                        error: release_err.into(),
                        savepoint_rolled_back: rolled_back,
                    })
                }
            }
        }
        Err(migration_error) => match rollback_step_savepoint(conn).await {
            Ok(()) => {
                alter_window.mark_aborted_by_savepoint_rollback();
                alter_window.assert_settled();
                Err(TransactionalStepFailure {
                    error: migration_error.into(),
                    savepoint_rolled_back: true,
                })
            }
            Err(abort_error) => {
                let error = match alter_window.state() {
                    AlterWindowState::Open { table_name } => {
                        alter_window.mark_abort_failed();
                        MigrateError::CloudsyncAlterAbortFailed {
                            version: step.migration.version,
                            table_name,
                            migration_error: Box::new(migration_error),
                            abort_error,
                        }
                    }
                    _ => migration_error.into(),
                };
                alter_window.assert_settled();
                Err(TransactionalStepFailure {
                    error,
                    savepoint_rolled_back: false,
                })
            }
        },
    }
}

async fn rollback_step_savepoint(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    sqlx::query("ROLLBACK TO SAVEPOINT anlg_migrate_step")
        .execute(&mut *conn)
        .await?;
    sqlx::query("RELEASE SAVEPOINT anlg_migrate_step")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn apply_no_transaction_step(
    db: &Db,
    conn: &mut SqliteConnection,
    step: &ResolvedMigration,
) -> Result<(), MigrateError> {
    let start = Instant::now();
    let alter_target = resolve_alter_target(db, conn, step.scope).await?;

    match alter_target {
        None => {
            execute_migration_sql(conn, &step.migration).await?;

            // Because `-- no-transaction` DDL runs in autocommit mode, only raise the
            // compat floor after the schema mutation succeeds, atomically with the
            // `_sqlx_migrations` bookkeeping row.
            let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
            record_applied_migration(&mut tx, &step.migration, start.elapsed()).await?;
            if step.breaking {
                raise_min_supported_version(&mut tx, step.migration.version).await?;
            }
            tx.commit().await?;
            Ok(())
        }
        Some(cs_table) => {
            let mut alter_window = AlterWindow::inactive();
            alter_window.enter(conn, cs_table).await?;

            let body_result: Result<(), SqlxMigrateError> = async {
                execute_migration_sql(conn, &step.migration).await?;
                record_applied_migration(conn, &step.migration, start.elapsed()).await?;
                if step.breaking {
                    raise_min_supported_version(conn, step.migration.version)
                        .await
                        .map_err(SqlxMigrateError::from)?;
                }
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
                        Err(migration_error.into())
                    }
                    Err((table_name, abort_error)) => {
                        alter_window.assert_settled();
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

fn validate_applied_migrations(
    applied_migrations: &[AppliedMigration],
    migrations: &[ResolvedMigration],
    max_known_version: i64,
) -> Result<(), SqlxMigrateError> {
    let versions: HashSet<_> = migrations
        .iter()
        .map(|step| step.migration.version)
        .collect();

    for applied_migration in applied_migrations {
        if versions.contains(&applied_migration.version) {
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

fn leading_comment_lines(sql: &str) -> impl Iterator<Item = &str> {
    sql.lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with("--"))
}

// A step whose leading comment block contains a "-- breaking" line makes the
// schema unreadable by builds that don't include it (e.g. dropped or renamed
// columns); applying it raises the compat floor so older builds refuse to
// open the database with a clear "update Anarlog" message instead of
// misbehaving on a schema they don't understand.
fn is_breaking_step(sql: &str) -> bool {
    leading_comment_lines(sql).any(|line| line == "-- breaking")
}

fn is_no_transaction_step(sql: &str) -> bool {
    leading_comment_lines(sql).any(|line| line.starts_with("-- no-transaction"))
}

async fn ensure_schema_compat_table(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS _anlg_schema_compat ( \
             id INTEGER PRIMARY KEY CHECK (id = 0), \
             min_supported_version INTEGER NOT NULL \
         )",
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query(
        "INSERT OR IGNORE INTO _anlg_schema_compat (id, min_supported_version) VALUES (0, 0)",
    )
    .execute(&mut *conn)
    .await?;

    Ok(())
}

async fn read_min_supported_version(conn: &mut SqliteConnection) -> Result<i64, sqlx::Error> {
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

fn resolve_migrations(schema: DbSchema) -> Result<Vec<ResolvedMigration>, MigrateError> {
    let mut seen_versions = HashMap::new();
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
        migrations.push(ResolvedMigration {
            migration: Migration::new(
                version,
                Cow::Borrowed(description),
                MigrationType::Simple,
                step.sql.into_sql_str(),
                no_tx,
            ),
            scope: step.scope,
            breaking: is_breaking_step(step.sql),
            transaction_mode: if no_tx {
                TransactionMode::NoTransaction
            } else {
                TransactionMode::Transactional
            },
        });
    }

    migrations.sort_by_key(|step| step.migration.version);
    Ok(migrations)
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

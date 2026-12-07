#![forbid(unsafe_code)]

mod error;
mod migrate;
mod schema;

pub use error::MigrateError;
pub use schema::{DbSchema, MigrationScope, MigrationStep};

use anlg_db_core::Db;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MigrationProgress {
    pub completed: usize,
    pub total: usize,
}

pub async fn migrate(db: &Db, schema: DbSchema) -> Result<(), MigrateError> {
    migrate_with_progress(db, schema, |_| {}).await
}

pub async fn migrate_with_progress(
    db: &Db,
    schema: DbSchema,
    on_progress: impl FnMut(MigrationProgress) + Send,
) -> Result<(), MigrateError> {
    migrate::run_migrations(db, schema, on_progress).await
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use anlg_db_core::{DbOpenOptions, DbStorage};
    use sqlx::Connection;

    struct TempDbPath(PathBuf);

    impl TempDbPath {
        fn new(label: &str) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "anlg-db-migrate-{label}-{}-{id}.db",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            Self(path)
        }
    }

    impl Drop for TempDbPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = self.0.as_os_str().to_os_string();
                sidecar.push(suffix);
                let _ = std::fs::remove_file(sidecar);
            }
        }
    }

    fn schema_of(steps: &'static [MigrationStep]) -> DbSchema {
        DbSchema {
            steps,
            validate_cloudsync_table: |_table| false,
        }
    }

    async fn open_memory_db() -> Db {
        Db::open(DbOpenOptions {
            storage: DbStorage::Memory,
            cloudsync_enabled: false,
            journal_mode_wal: true,
            foreign_keys: true,
            max_connections: Some(1),
        })
        .await
        .unwrap()
    }

    async fn open_local_db(path: &Path) -> Db {
        Db::open(DbOpenOptions {
            storage: DbStorage::Local(path),
            cloudsync_enabled: false,
            journal_mode_wal: true,
            foreign_keys: true,
            max_connections: Some(4),
        })
        .await
        .unwrap()
    }

    const STEP_ONE: MigrationStep = MigrationStep {
        id: "10_one",
        scope: MigrationScope::Plain,
        sql: "CREATE TABLE t_one (id INTEGER PRIMARY KEY);",
    };
    const STEP_TWO_ADDITIVE: MigrationStep = MigrationStep {
        id: "20_two",
        scope: MigrationScope::Plain,
        sql: "CREATE TABLE t_two (id INTEGER PRIMARY KEY);",
    };
    const STEP_TWO_BREAKING: MigrationStep = MigrationStep {
        id: "20_two",
        scope: MigrationScope::Plain,
        sql: "-- reworks t_one in a way older builds cannot read\n-- breaking\nCREATE TABLE t_two (id INTEGER PRIMARY KEY);",
    };
    const STEP_TWO_BREAKING_FAILS: MigrationStep = MigrationStep {
        id: "20_two",
        scope: MigrationScope::Plain,
        sql: "-- breaking\nCREATE TABLE t_two (id INTEGER PRIMARY KEY);\nALTER TABLE missing_table ADD COLUMN broken TEXT;",
    };
    const STEP_TWO_NO_TX_BREAKING: MigrationStep = MigrationStep {
        id: "20_two",
        scope: MigrationScope::Plain,
        sql: "-- no-transaction\n-- breaking\nVACUUM;\nCREATE TABLE t_two (id INTEGER PRIMARY KEY);",
    };
    const STEP_THREE_ADDITIVE: MigrationStep = MigrationStep {
        id: "30_three",
        scope: MigrationScope::Plain,
        sql: "CREATE TABLE t_three (id INTEGER PRIMARY KEY);",
    };
    const STEP_PARENT_CHILD_TABLES: MigrationStep = MigrationStep {
        id: "10_parent_child",
        scope: MigrationScope::Plain,
        sql: "CREATE TABLE parents (id INTEGER PRIMARY KEY);\n\
              CREATE TABLE children (\n\
                  id INTEGER PRIMARY KEY,\n\
                  parent_id INTEGER NOT NULL REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED\n\
              );",
    };
    const STEP_DEFERRED_FK_VIOLATION_BREAKING: MigrationStep = MigrationStep {
        id: "20_deferred_fk_fail",
        scope: MigrationScope::Plain,
        sql: "-- breaking\nINSERT INTO children (id, parent_id) VALUES (1, 999);",
    };
    const STEP_VALID_CHILD: MigrationStep = MigrationStep {
        id: "20_valid_child",
        scope: MigrationScope::Plain,
        sql: "INSERT INTO parents (id) VALUES (1);\nINSERT INTO children (id, parent_id) VALUES (1, 1);",
    };
    const STEP_THREE_SQL_FAILS: MigrationStep = MigrationStep {
        id: "30_three_fails",
        scope: MigrationScope::Plain,
        sql: "CREATE TABLE t_three (id INTEGER PRIMARY KEY);\nALTER TABLE missing_table ADD COLUMN broken TEXT;",
    };
    const STEP_COUNTER_INIT: MigrationStep = MigrationStep {
        id: "10_counter_init",
        scope: MigrationScope::Plain,
        sql: "CREATE TABLE counter (id INTEGER PRIMARY KEY CHECK (id = 0), n INTEGER NOT NULL);\n\
              INSERT INTO counter (id, n) VALUES (0, 0);",
    };
    const STEP_COUNTER_INC_NO_TX: MigrationStep = MigrationStep {
        id: "20_counter_inc_no_tx",
        scope: MigrationScope::Plain,
        sql: "-- no-transaction\nVACUUM;\nUPDATE counter SET n = n + 1 WHERE id = 0;",
    };
    const STEP_COUNTER_INC2_NO_TX: MigrationStep = MigrationStep {
        id: "30_counter_inc2_no_tx",
        scope: MigrationScope::Plain,
        sql: "-- no-transaction\nUPDATE counter SET n = n + 1 WHERE id = 0;",
    };
    const STEP_COUNTER_FAIL_NO_TX: MigrationStep = MigrationStep {
        id: "40_counter_fail_no_tx",
        scope: MigrationScope::Plain,
        sql: "-- no-transaction\nUPDATE counter SET n = n + 1 WHERE id = 0;\nALTER TABLE missing_table ADD COLUMN broken TEXT;",
    };
    const STEP_LEADING_COMMENT_BEFORE_NO_TX_FAILS: MigrationStep = MigrationStep {
        id: "20_comment_before_no_tx",
        scope: MigrationScope::Plain,
        sql: "-- descriptive comment keeps this step transactional\n-- no-transaction\nUPDATE counter SET n = n + 1 WHERE id = 0;\nALTER TABLE missing_table ADD COLUMN broken TEXT;",
    };

    #[tokio::test]
    async fn older_build_tolerates_newer_additive_migrations() {
        let db = open_memory_db().await;
        migrate(&db, schema_of(&[STEP_ONE, STEP_TWO_ADDITIVE]))
            .await
            .unwrap();

        migrate(&db, schema_of(&[STEP_ONE])).await.unwrap();

        let recorded: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(recorded, vec![10, 20]);
    }

    #[tokio::test]
    async fn newer_database_rejects_missing_local_migration() {
        let db = open_memory_db().await;
        migrate(&db, schema_of(&[STEP_ONE, STEP_THREE_ADDITIVE]))
            .await
            .unwrap();

        let error = migrate(&db, schema_of(&[STEP_ONE, STEP_TWO_ADDITIVE]))
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            MigrateError::DatabaseAhead {
                missing_version: 20,
                max_applied_version: 30,
            }
        ));

        let recorded: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(recorded, vec![10, 30]);

        let table_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 't_two'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(table_count, 0);
    }

    #[tokio::test]
    async fn breaking_migration_blocks_older_builds() {
        let db = open_memory_db().await;
        migrate(&db, schema_of(&[STEP_ONE, STEP_TWO_BREAKING]))
            .await
            .unwrap();

        let error = migrate(&db, schema_of(&[STEP_ONE])).await.unwrap_err();

        assert!(matches!(
            error,
            MigrateError::SchemaFromNewerApp {
                min_supported_version: 20,
                max_known_version: 10,
            }
        ));
    }

    #[tokio::test]
    async fn breaking_floor_allows_builds_that_include_it() {
        let db = open_memory_db().await;
        migrate(
            &db,
            schema_of(&[STEP_ONE, STEP_TWO_BREAKING, STEP_THREE_ADDITIVE]),
        )
        .await
        .unwrap();

        migrate(&db, schema_of(&[STEP_ONE, STEP_TWO_BREAKING]))
            .await
            .unwrap();

        let floor: i64 = sqlx::query_scalar(
            "SELECT min_supported_version FROM _anlg_schema_compat WHERE id = 0",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(floor, 20);
    }

    #[tokio::test]
    async fn migration_progress_only_counts_pending_steps() {
        let db = open_memory_db().await;
        migrate(&db, schema_of(&[STEP_ONE])).await.unwrap();

        let mut updates = Vec::new();
        migrate_with_progress(
            &db,
            schema_of(&[STEP_ONE, STEP_TWO_ADDITIVE, STEP_THREE_ADDITIVE]),
            |progress| updates.push(progress),
        )
        .await
        .unwrap();

        assert_eq!(
            updates,
            vec![
                MigrationProgress {
                    completed: 0,
                    total: 2,
                },
                MigrationProgress {
                    completed: 1,
                    total: 2,
                },
                MigrationProgress {
                    completed: 2,
                    total: 2,
                },
            ]
        );
    }

    #[tokio::test]
    async fn failing_transactional_breaking_migration_rolls_back_compat_floor() {
        let db = open_memory_db().await;
        migrate(&db, schema_of(&[STEP_ONE])).await.unwrap();

        let err = migrate(&db, schema_of(&[STEP_ONE, STEP_TWO_BREAKING_FAILS]))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::ExecuteMigration(_, 20))
        ));

        let floor: i64 = sqlx::query_scalar(
            "SELECT min_supported_version FROM _anlg_schema_compat WHERE id = 0",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(floor, 0);

        let t_two_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 't_two'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(t_two_count, 0);

        // Older builds that only know STEP_ONE must still be allowed to open the DB.
        migrate(&db, schema_of(&[STEP_ONE])).await.unwrap();
    }

    #[tokio::test]
    async fn breaking_no_transaction_migration_is_rejected() {
        let db = open_memory_db().await;
        migrate(&db, schema_of(&[STEP_ONE])).await.unwrap();

        let err = migrate(&db, schema_of(&[STEP_ONE, STEP_TWO_NO_TX_BREAKING]))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MigrateError::BreakingNoTransactionStep { step_id: "20_two" }
        ));

        let floor: i64 = sqlx::query_scalar(
            "SELECT min_supported_version FROM _anlg_schema_compat WHERE id = 0",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(floor, 0);

        let recorded: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(recorded, vec![10]);

        let t_two_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 't_two'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(t_two_count, 0);
    }

    #[tokio::test]
    async fn later_version_commit_failure_preserves_earlier_committed_version() {
        let db = open_memory_db().await;

        let mut updates = Vec::new();
        let err = migrate_with_progress(
            &db,
            schema_of(&[
                STEP_PARENT_CHILD_TABLES,
                STEP_DEFERRED_FK_VIOLATION_BREAKING,
            ]),
            |progress| updates.push(progress),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::ExecuteMigration(_, 20))
        ));

        // Progress must report version 10 complete only after commit, and never report
        // version 20 complete when its deferred foreign-key check fails on COMMIT.
        assert_eq!(
            updates,
            vec![
                MigrationProgress {
                    completed: 0,
                    total: 2,
                },
                MigrationProgress {
                    completed: 1,
                    total: 2,
                },
            ]
        );

        let conn = db.pool().acquire().await.unwrap();
        assert!(!conn.is_in_transaction());
        drop(conn);

        let recorded: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(recorded, vec![10]);

        let child_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM children")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(child_count, 0);

        let floor: i64 = sqlx::query_scalar(
            "SELECT min_supported_version FROM _anlg_schema_compat WHERE id = 0",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(floor, 0);

        // Version 20's mid-SQL failure in a later run must also preserve an earlier
        // version committed in the same run.
        let err = migrate(
            &db,
            schema_of(&[
                STEP_PARENT_CHILD_TABLES,
                STEP_VALID_CHILD,
                STEP_THREE_SQL_FAILS,
            ]),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::ExecuteMigration(_, 30))
        ));

        let recorded: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(recorded, vec![10, 20]);

        let child_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM children")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(child_count, 1);

        let t_three_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 't_three'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(t_three_count, 0);
    }

    #[tokio::test]
    async fn concurrent_openers_do_not_double_execute_no_transaction_step() {
        let temp = TempDbPath::new("no-tx-concurrent");
        let db_a = Arc::new(open_local_db(&temp.0).await);
        let db_b = Arc::new(open_local_db(&temp.0).await);

        migrate(&db_a, schema_of(&[STEP_COUNTER_INIT]))
            .await
            .unwrap();

        // A leading descriptive comment before `-- no-transaction` stays transactional
        // (matching sqlx), so a mid-script failure rolls back without leaving a dirty row.
        let err = migrate(
            &db_a,
            schema_of(&[STEP_COUNTER_INIT, STEP_LEADING_COMMENT_BEFORE_NO_TX_FAILS]),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::ExecuteMigration(_, 20))
        ));
        let count_after_tx_rollback: i64 = sqlx::query_scalar("SELECT n FROM counter WHERE id = 0")
            .fetch_one(db_a.pool())
            .await
            .unwrap();
        assert_eq!(count_after_tx_rollback, 0);

        let target = schema_of(&[STEP_COUNTER_INIT, STEP_COUNTER_INC_NO_TX]);
        let (res_a, res_b) = tokio::join!(migrate(&db_a, target), migrate(&db_b, target));
        for res in [&res_a, &res_b] {
            if let Err(err) = res {
                assert!(
                    matches!(
                        err,
                        MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::Dirty(20))
                    ),
                    "unexpected concurrent no-transaction error: {err:?}"
                );
            }
        }
        assert!(res_a.is_ok() || res_b.is_ok());

        // Idempotent rerun after completion must succeed without incrementing again.
        migrate(&db_b, target).await.unwrap();
        let count_after_race: i64 = sqlx::query_scalar("SELECT n FROM counter WHERE id = 0")
            .fetch_one(db_a.pool())
            .await
            .unwrap();
        assert_eq!(count_after_race, 1);

        // While another opener holds an in-flight `success = FALSE` claim for version 30,
        // a second opener must see `Dirty(30)` and never execute step 30's SQL.
        let step_30_checksum = sqlx::migrate::Migration::new(
            30,
            std::borrow::Cow::Borrowed("counter_inc2_no_tx"),
            sqlx::migrate::MigrationType::Simple,
            sqlx::SqlSafeStr::into_sql_str(STEP_COUNTER_INC2_NO_TX.sql),
            true,
        )
        .checksum;
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (30, 'counter_inc2_no_tx', FALSE, ?1, -1)",
        )
        .bind(&*step_30_checksum)
        .execute(db_a.pool())
        .await
        .unwrap();

        let with_step_30 = schema_of(&[
            STEP_COUNTER_INIT,
            STEP_COUNTER_INC_NO_TX,
            STEP_COUNTER_INC2_NO_TX,
        ]);
        let err = migrate(&db_b, with_step_30).await.unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::Dirty(30))
        ));
        let count_while_claimed: i64 = sqlx::query_scalar("SELECT n FROM counter WHERE id = 0")
            .fetch_one(db_a.pool())
            .await
            .unwrap();
        assert_eq!(count_while_claimed, 1);

        // Once the holder finishes and marks version 30 complete, rerun is idempotent.
        sqlx::query(
            "UPDATE _sqlx_migrations SET success = TRUE, execution_time = 0 WHERE version = 30",
        )
        .execute(db_a.pool())
        .await
        .unwrap();
        migrate(&db_b, with_step_30).await.unwrap();

        // A plain `-- no-transaction` failure after an autocommit statement leaves the
        // version dirty so subsequent retries cannot re-run the partial script.
        let with_failing_40 = schema_of(&[
            STEP_COUNTER_INIT,
            STEP_COUNTER_INC_NO_TX,
            STEP_COUNTER_INC2_NO_TX,
            STEP_COUNTER_FAIL_NO_TX,
        ]);
        let err = migrate(&db_a, with_failing_40).await.unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::ExecuteMigration(_, 40))
        ));
        let err = migrate(&db_b, with_failing_40).await.unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::Dirty(40))
        ));
        let count_after_dirty_retry: i64 = sqlx::query_scalar("SELECT n FROM counter WHERE id = 0")
            .fetch_one(db_a.pool())
            .await
            .unwrap();
        assert_eq!(count_after_dirty_retry, 2);
    }

    #[tokio::test]
    async fn failed_migration_releases_lock_for_subsequent_runs() {
        let temp = TempDbPath::new("lock-release");
        let db_a = open_local_db(&temp.0).await;
        let db_b = open_local_db(&temp.0).await;

        migrate(&db_a, schema_of(&[STEP_ONE])).await.unwrap();

        // Execution error inside locked session must still release the lock.
        migrate(&db_a, schema_of(&[STEP_ONE, STEP_TWO_BREAKING_FAILS]))
            .await
            .unwrap_err();

        let conn = db_a.pool().acquire().await.unwrap();
        assert!(!conn.is_in_transaction());
        drop(conn);

        // A second opener on the same SQLite file must acquire the lock immediately and succeed.
        migrate(&db_b, schema_of(&[STEP_ONE, STEP_TWO_ADDITIVE]))
            .await
            .unwrap();

        // Validation error (missing local migration / ahead DB) must also release the lock cleanly.
        let err = migrate(&db_a, schema_of(&[STEP_ONE, STEP_TWO_BREAKING]))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::VersionMismatch(20))
        ));

        migrate(
            &db_a,
            schema_of(&[STEP_ONE, STEP_TWO_ADDITIVE, STEP_THREE_ADDITIVE]),
        )
        .await
        .unwrap();

        let recorded: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(db_b.pool())
                .await
                .unwrap();
        assert_eq!(recorded, vec![10, 20, 30]);
    }

    #[tokio::test]
    async fn concurrent_openers_serialize_validate_and_apply_without_racing() {
        let temp = TempDbPath::new("concurrent-openers");
        let db_a = Arc::new(open_local_db(&temp.0).await);
        let db_b = open_local_db(&temp.0).await;

        migrate(&db_b, schema_of(&[STEP_ONE])).await.unwrap();

        // Hold SQLite's write lock as another opener applying STEP_TWO_ADDITIVE
        // before committing. Without a lock covering read-validate-apply, WAL
        // lets db_a read the pre-commit snapshot and then fail trying to re-apply 20.
        let mut writer = db_b.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
        let step_two_checksum = sqlx::migrate::Migration::new(
            20,
            std::borrow::Cow::Borrowed("two"),
            sqlx::migrate::MigrationType::Simple,
            sqlx::SqlSafeStr::into_sql_str(STEP_TWO_ADDITIVE.sql),
            false,
        )
        .checksum;
        sqlx::query(STEP_TWO_ADDITIVE.sql)
            .execute(&mut *writer)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (20, 'two', TRUE, ?1, 0)",
        )
        .bind(&*step_two_checksum)
        .execute(&mut *writer)
        .await
        .unwrap();

        let target = schema_of(&[STEP_ONE, STEP_TWO_ADDITIVE, STEP_THREE_ADDITIVE]);
        let handle_a = {
            let db = Arc::clone(&db_a);
            tokio::spawn(async move { migrate(&db, target).await })
        };

        // Give handle_a time to reach the migration lock while writer still holds it.
        tokio::task::spawn_blocking(|| std::thread::sleep(std::time::Duration::from_millis(30)))
            .await
            .unwrap();
        assert!(!handle_a.is_finished());

        writer.commit().await.unwrap();
        handle_a.await.unwrap().unwrap();

        let recorded: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(db_a.pool())
                .await
                .unwrap();
        assert_eq!(recorded, vec![10, 20, 30]);
    }

    #[tokio::test]
    async fn concurrent_interleave_between_committed_steps_invalidates_cached_plan() {
        let temp = TempDbPath::new("interleave-plan-invalidation");
        let db_a = open_local_db(&temp.0).await;
        let db_path = temp.0.clone();

        let (trigger_tx, trigger_rx) = std::sync::mpsc::sync_channel::<()>(0);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(0);
        let interleaver = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let db_b = open_local_db(&db_path).await;
                trigger_rx.recv().unwrap();
                migrate(&db_b, schema_of(&[STEP_ONE, STEP_TWO_ADDITIVE]))
                    .await
                    .unwrap();
                done_tx.send(()).unwrap();
            });
        });

        let mut trigger_tx = Some(trigger_tx);
        migrate_with_progress(
            &db_a,
            schema_of(&[STEP_ONE, STEP_TWO_ADDITIVE, STEP_THREE_ADDITIVE]),
            move |progress| {
                if progress.completed == 1
                    && let Some(tx) = trigger_tx.take()
                {
                    tx.send(()).unwrap();
                    done_rx.recv().unwrap();
                }
            },
        )
        .await
        .unwrap();

        interleaver.join().unwrap();
        let recorded: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(db_a.pool())
                .await
                .unwrap();
        assert_eq!(recorded, vec![10, 20, 30]);

        // Also verify a dirty claim injected by another connection between steps
        // invalidates the cached plan and stops the run with `Dirty(30)`.
        let temp_dirty = TempDbPath::new("interleave-dirty-invalidation");
        let db_c = open_local_db(&temp_dirty.0).await;
        let dirty_path = temp_dirty.0.clone();

        let (dirty_trigger_tx, dirty_trigger_rx) = std::sync::mpsc::sync_channel::<()>(0);
        let (dirty_done_tx, dirty_done_rx) = std::sync::mpsc::sync_channel::<()>(0);
        let dirty_writer = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let db_d = open_local_db(&dirty_path).await;
                dirty_trigger_rx.recv().unwrap();
                let step_three_checksum = sqlx::migrate::Migration::new(
                    30,
                    std::borrow::Cow::Borrowed("three"),
                    sqlx::migrate::MigrationType::Simple,
                    sqlx::SqlSafeStr::into_sql_str(STEP_THREE_ADDITIVE.sql),
                    false,
                )
                .checksum;
                sqlx::query(
                    "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
                     VALUES (30, 'three', FALSE, ?1, -1)",
                )
                .bind(&*step_three_checksum)
                .execute(db_d.pool())
                .await
                .unwrap();
                dirty_done_tx.send(()).unwrap();
            });
        });

        let mut dirty_trigger_tx = Some(dirty_trigger_tx);
        let err = migrate_with_progress(
            &db_c,
            schema_of(&[STEP_ONE, STEP_TWO_ADDITIVE, STEP_THREE_ADDITIVE]),
            move |progress| {
                if progress.completed == 1
                    && let Some(tx) = dirty_trigger_tx.take()
                {
                    tx.send(()).unwrap();
                    dirty_done_rx.recv().unwrap();
                }
            },
        )
        .await
        .unwrap_err();
        dirty_writer.join().unwrap();

        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::Dirty(30))
        ));
        let t_two_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 't_two'",
        )
        .fetch_one(db_c.pool())
        .await
        .unwrap();
        assert_eq!(t_two_count, 0);
    }
}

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
    const STEP_TWO_NO_TX_BREAKING_FAILS: MigrationStep = MigrationStep {
        id: "20_two",
        scope: MigrationScope::Plain,
        sql: "-- no-transaction\n-- breaking\nALTER TABLE missing_table ADD COLUMN broken TEXT;",
    };
    const STEP_TWO_NO_TX_BREAKING_OK: MigrationStep = MigrationStep {
        id: "20_two",
        scope: MigrationScope::Plain,
        sql: "-- no-transaction\n-- breaking\nVACUUM;\nCREATE TABLE t_two (id INTEGER PRIMARY KEY);",
    };
    const STEP_THREE_ADDITIVE: MigrationStep = MigrationStep {
        id: "30_three",
        scope: MigrationScope::Plain,
        sql: "CREATE TABLE t_three (id INTEGER PRIMARY KEY);",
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
    async fn no_transaction_breaking_migration_only_raises_compat_floor_after_success() {
        let db = open_memory_db().await;
        migrate(&db, schema_of(&[STEP_ONE])).await.unwrap();

        let err = migrate(&db, schema_of(&[STEP_ONE, STEP_TWO_NO_TX_BREAKING_FAILS]))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SqlxMigrate(sqlx::migrate::MigrateError::ExecuteMigration(_, 20))
        ));

        let floor_after_failure: i64 = sqlx::query_scalar(
            "SELECT min_supported_version FROM _anlg_schema_compat WHERE id = 0",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(floor_after_failure, 0);
        migrate(&db, schema_of(&[STEP_ONE])).await.unwrap();

        migrate(&db, schema_of(&[STEP_ONE, STEP_TWO_NO_TX_BREAKING_OK]))
            .await
            .unwrap();

        let floor_after_success: i64 = sqlx::query_scalar(
            "SELECT min_supported_version FROM _anlg_schema_compat WHERE id = 0",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(floor_after_success, 20);

        let err = migrate(&db, schema_of(&[STEP_ONE])).await.unwrap_err();
        assert!(matches!(
            err,
            MigrateError::SchemaFromNewerApp {
                min_supported_version: 20,
                max_known_version: 10,
            }
        ));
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
}

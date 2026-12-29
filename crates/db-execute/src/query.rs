use std::time::Duration;

use anlg_db_core::Db;
use sqlx::{
    Column, Connection, Row, Sqlite, Transaction, TypeInfo, ValueRef, pool::PoolConnection,
};

use crate::{Error, ProxyQueryMethod, ProxyQueryResult, TransactionStatement};

const TRY_CONNECTION_WAIT: Duration = Duration::from_millis(250);

pub async fn run_query(
    db: &Db,
    sql: &str,
    params: &[serde_json::Value],
) -> std::result::Result<Vec<serde_json::Value>, sqlx::Error> {
    let rows = fetch_rows(db, sql, params).await?;
    rows.iter().map(|row| row_to_json(row, None)).collect()
}

pub async fn run_display_query(
    db: &Db,
    sql: &str,
    params: &[serde_json::Value],
    text_column: &str,
) -> std::result::Result<Vec<serde_json::Value>, sqlx::Error> {
    let rows = fetch_rows(db, sql, params).await?;
    rows.iter()
        .map(|row| row_to_json(row, Some(text_column)))
        .collect()
}

pub async fn run_query_proxy(
    db: &Db,
    sql: &str,
    params: &[serde_json::Value],
    method: ProxyQueryMethod,
) -> std::result::Result<ProxyQueryResult, sqlx::Error> {
    if method == ProxyQueryMethod::Run {
        bind_params(sqlx::query(sqlx::AssertSqlSafe(sql)), params)
            .execute(db.pool())
            .await?;
        return Ok(ProxyQueryResult { rows: Vec::new() });
    }

    let rows = fetch_rows(db, sql, params).await?;
    let rows = match method {
        ProxyQueryMethod::Get => rows
            .first()
            .map(row_to_json_array)
            .transpose()?
            .unwrap_or_default(),
        ProxyQueryMethod::All | ProxyQueryMethod::Values => rows
            .iter()
            .map(|row| row_to_json_array(row).map(serde_json::Value::Array))
            .collect::<std::result::Result<_, _>>()?,
        ProxyQueryMethod::Run => Vec::new(),
    };

    Ok(ProxyQueryResult { rows })
}

pub async fn run_write(
    db: &Db,
    sql: &str,
    params: &[serde_json::Value],
) -> crate::Result<Vec<serde_json::Value>> {
    let transaction = db
        .pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(begin_error)?;
    write(transaction, sql, params).await
}

pub async fn try_run_write(
    db: &Db,
    sql: &str,
    params: &[serde_json::Value],
) -> crate::Result<Vec<serde_json::Value>> {
    let connection = tokio::time::timeout(TRY_CONNECTION_WAIT, db.pool().acquire())
        .await
        .unwrap_or(Err(sqlx::Error::PoolTimedOut))
        .map_err(begin_error)?;
    let mut held = HeldConnection {
        connection,
        restored: false,
    };
    let HeldConnection {
        connection,
        restored,
    } = &mut held;
    let wait: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
        .fetch_one(&mut **connection)
        .await?;
    let restore = sqlx::AssertSqlSafe(format!("PRAGMA busy_timeout = {wait}"));
    let refused = match connection
        .begin_with("PRAGMA busy_timeout = 0; BEGIN IMMEDIATE")
        .await
    {
        Ok(mut transaction) => {
            sqlx::query(restore).execute(&mut *transaction).await?;
            *restored = true;
            return write(transaction, sql, params).await;
        }
        Err(error) => error,
    };
    *restored = sqlx::query(restore)
        .execute(&mut **connection)
        .await
        .is_ok();
    Err(begin_error(refused))
}

struct HeldConnection {
    connection: PoolConnection<Sqlite>,
    restored: bool,
}

impl Drop for HeldConnection {
    fn drop(&mut self) {
        if !self.restored {
            self.connection.close_on_drop();
        }
    }
}

async fn write(
    mut transaction: Transaction<'_, Sqlite>,
    sql: &str,
    params: &[serde_json::Value],
) -> crate::Result<Vec<serde_json::Value>> {
    let rows = bind_params(sqlx::query(sqlx::AssertSqlSafe(sql)), params)
        .fetch_all(&mut *transaction)
        .await?
        .iter()
        .map(|row| row_to_json(row, None))
        .collect::<std::result::Result<_, _>>()?;
    transaction.commit().await?;
    Ok(rows)
}

fn begin_error(error: sqlx::Error) -> Error {
    const SQLITE_BUSY: i32 = 5;
    let refused = match &error {
        sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Database(error) => error
            .code()
            .and_then(|code| code.parse::<i32>().ok())
            .is_some_and(|code| code & 0xff == SQLITE_BUSY),
        _ => false,
    };
    if refused {
        Error::NotStarted(error)
    } else {
        Error::Sqlx(error)
    }
}

pub async fn run_transaction(
    db: &Db,
    statements: Vec<TransactionStatement>,
) -> crate::Result<Vec<u64>> {
    let transaction = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    run_statements(transaction, statements).await
}

pub async fn run_write_transaction(
    db: &Db,
    statements: Vec<TransactionStatement>,
) -> crate::Result<Vec<u64>> {
    let transaction = db
        .pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(begin_error)?;
    run_statements(transaction, statements).await
}

async fn run_statements(
    mut transaction: Transaction<'_, Sqlite>,
    statements: Vec<TransactionStatement>,
) -> crate::Result<Vec<u64>> {
    let mut rows_affected = Vec::with_capacity(statements.len());

    for (statement_index, statement) in statements.into_iter().enumerate() {
        let result = bind_params(
            sqlx::query(sqlx::AssertSqlSafe(statement.sql.as_str())),
            &statement.params,
        )
        .execute(&mut *transaction)
        .await?;
        let actual = result.rows_affected();
        if let Some(expected) = statement.expected_rows_affected
            && actual != expected
        {
            transaction.rollback().await?;
            return Err(Error::UnexpectedRowsAffected {
                statement_index,
                expected,
                actual,
            });
        }
        rows_affected.push(actual);
    }

    transaction.commit().await?;
    Ok(rows_affected)
}

async fn fetch_rows(
    db: &Db,
    sql: &str,
    params: &[serde_json::Value],
) -> std::result::Result<Vec<sqlx::sqlite::SqliteRow>, sqlx::Error> {
    bind_params(sqlx::query(sqlx::AssertSqlSafe(sql)), params)
        .fetch_all(db.pool())
        .await
}

fn row_to_json(
    row: &sqlx::sqlite::SqliteRow,
    display_column: Option<&str>,
) -> std::result::Result<serde_json::Value, sqlx::Error> {
    let mut map = serde_json::Map::new();
    for (index, column) in row.columns().iter().enumerate() {
        let value = if display_column == Some(column.name()) {
            row.try_get::<Option<Vec<u8>>, _>(index)?
                .map(|text| String::from_utf8_lossy(&text).into())
                .unwrap_or(serde_json::Value::Null)
        } else {
            json_value_at(row, index)?
        };
        map.insert(column.name().to_string(), value);
    }

    Ok(serde_json::Value::Object(map))
}

fn row_to_json_array(
    row: &sqlx::sqlite::SqliteRow,
) -> std::result::Result<Vec<serde_json::Value>, sqlx::Error> {
    (0..row.columns().len())
        .map(|index| json_value_at(row, index))
        .collect()
}

fn json_value_at(
    row: &sqlx::sqlite::SqliteRow,
    index: usize,
) -> std::result::Result<serde_json::Value, sqlx::Error> {
    Ok(match row.try_get_raw(index) {
        Ok(raw) if !raw.is_null() => match raw.type_info().name() {
            "BOOLEAN" => row
                .try_get::<Option<bool>, _>(index)?
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null),
            "INTEGER" | "INT" => row
                .try_get::<Option<i64>, _>(index)?
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null),
            "REAL" => row
                .try_get::<Option<f64>, _>(index)?
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null),
            "BLOB" => row
                .try_get::<Option<Vec<u8>>, _>(index)?
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null),
            _ => row
                .try_get::<Option<String>, _>(index)?
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        },
        _ => serde_json::Value::Null,
    })
}

fn bind_params<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    params: &[serde_json::Value],
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    for param in params {
        query = match param {
            serde_json::Value::Null => query.bind(None::<String>),
            serde_json::Value::Bool(value) => query.bind(*value),
            serde_json::Value::Number(value) => {
                if let Some(integer) = value.as_i64() {
                    query.bind(integer)
                } else {
                    query.bind(value.as_f64().unwrap_or_default())
                }
            }
            serde_json::Value::String(value) => query.bind(value.clone()),
            other => query.bind(other.to_string()),
        };
    }

    query
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::DbExecutor;

    async fn test_db() -> anlg_db_core::Db {
        anlg_db_core::Db::connect_memory_plain().await.unwrap()
    }

    #[tokio::test]
    async fn run_query_serializes_blob_null_and_boolean_values() {
        let db = test_db().await;
        let executor = DbExecutor::new(std::sync::Arc::new(db));

        sqlx::query(
            "CREATE TABLE query_types (
                id TEXT PRIMARY KEY NOT NULL,
                payload BLOB,
                enabled BOOLEAN,
                note TEXT
            )",
        )
        .execute(executor.db.pool())
        .await
        .unwrap();

        sqlx::query("INSERT INTO query_types (id, payload, enabled, note) VALUES (?, ?, ?, ?)")
            .bind("row-1")
            .bind(vec![0_u8, 1_u8, 2_u8, 255_u8])
            .bind(true)
            .bind(Option::<String>::None)
            .execute(executor.db.pool())
            .await
            .unwrap();

        let rows = executor
            .execute(
                "SELECT id, payload, enabled, note FROM query_types".to_string(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(
            rows,
            vec![json!({
                "id": "row-1",
                "payload": [0, 1, 2, 255],
                "enabled": 1,
                "note": serde_json::Value::Null,
            })]
        );
    }

    #[tokio::test]
    async fn run_query_binds_object_and_array_params_as_json_strings() {
        let db = test_db().await;
        let executor = DbExecutor::new(std::sync::Arc::new(db));
        let object_payload = json!({ "kind": "object", "count": 2 });
        let array_payload = json!(["a", "b"]);

        let rows = executor
            .execute(
                "SELECT ? AS object_payload, ? AS array_payload, ? AS null_payload".to_string(),
                vec![
                    object_payload.clone(),
                    array_payload.clone(),
                    serde_json::Value::Null,
                ],
            )
            .await
            .unwrap();

        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row["null_payload"], serde_json::Value::Null);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(row["object_payload"].as_str().unwrap())
                .unwrap(),
            object_payload
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(row["array_payload"].as_str().unwrap())
                .unwrap(),
            array_payload
        );
    }

    #[tokio::test]
    async fn execute_proxy_supports_run_all_get_values_and_invalid_method() {
        let db = test_db().await;
        let executor = DbExecutor::new(std::sync::Arc::new(db));

        sqlx::query(
            "CREATE TABLE proxy_values (
                id TEXT PRIMARY KEY NOT NULL,
                visits INTEGER NOT NULL
            )",
        )
        .execute(executor.db.pool())
        .await
        .unwrap();

        let inserted = executor
            .execute_proxy(
                "INSERT INTO proxy_values (id, visits) VALUES (?, ?)".to_string(),
                vec![json!("row-1"), json!(42)],
                ProxyQueryMethod::Run,
            )
            .await
            .unwrap();
        assert!(inserted.rows.is_empty());

        let all_rows = executor
            .execute_proxy(
                "SELECT id, visits FROM proxy_values ORDER BY id".to_string(),
                vec![],
                ProxyQueryMethod::All,
            )
            .await
            .unwrap();
        assert_eq!(all_rows.rows, vec![json!(["row-1", 42])]);

        let first_row = executor
            .execute_proxy(
                "SELECT id, visits FROM proxy_values ORDER BY id".to_string(),
                vec![],
                ProxyQueryMethod::Get,
            )
            .await
            .unwrap();
        assert_eq!(first_row.rows, vec![json!("row-1"), json!(42)]);

        let empty_row = executor
            .execute_proxy(
                "SELECT id FROM proxy_values WHERE id = ?".to_string(),
                vec![json!("missing")],
                ProxyQueryMethod::Get,
            )
            .await
            .unwrap();
        assert!(empty_row.rows.is_empty());

        let values_rows = executor
            .execute_proxy(
                "SELECT id, visits FROM proxy_values ORDER BY id".to_string(),
                vec![],
                ProxyQueryMethod::Values,
            )
            .await
            .unwrap();
        assert_eq!(values_rows.rows, vec![json!(["row-1", 42])]);

        let error = "bogus".parse::<ProxyQueryMethod>().unwrap_err();
        assert!(matches!(error, crate::Error::InvalidQueryMethod(method) if method == "bogus"));
    }

    #[tokio::test]
    async fn execute_transaction_commits_atomically_and_checks_affected_rows() {
        let db = test_db().await;
        let executor = DbExecutor::new(std::sync::Arc::new(db));
        executor
            .execute(
                "CREATE TABLE transaction_values (id TEXT PRIMARY KEY NOT NULL)".to_string(),
                vec![],
            )
            .await
            .unwrap();

        let affected = executor
            .execute_transaction(vec![
                TransactionStatement {
                    sql: "INSERT INTO transaction_values (id) VALUES (?)".to_string(),
                    params: vec![json!("row-1")],
                    expected_rows_affected: Some(1),
                },
                TransactionStatement {
                    sql: "INSERT INTO transaction_values (id) VALUES (?)".to_string(),
                    params: vec![json!("row-2")],
                    expected_rows_affected: Some(1),
                },
            ])
            .await
            .unwrap();

        assert_eq!(affected, vec![1, 1]);

        let error = executor
            .execute_transaction(vec![
                TransactionStatement {
                    sql: "INSERT INTO transaction_values (id) VALUES (?)".to_string(),
                    params: vec![json!("rolled-back")],
                    expected_rows_affected: Some(1),
                },
                TransactionStatement {
                    sql: "UPDATE transaction_values SET id = id WHERE id = ?".to_string(),
                    params: vec![json!("missing")],
                    expected_rows_affected: Some(1),
                },
            ])
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            crate::Error::UnexpectedRowsAffected {
                statement_index: 1,
                expected: 1,
                actual: 0,
            }
        ));
        let rows = executor
            .execute(
                "SELECT id FROM transaction_values WHERE id = ?".to_string(),
                vec![json!("rolled-back")],
            )
            .await
            .unwrap();
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn a_write_that_gets_no_connection_never_started() {
        let db = std::sync::Arc::new(test_db().await);
        let executor = DbExecutor::new(db.clone());
        let held = db.pool().acquire().await.unwrap();
        tokio::time::pause();

        let refused = executor
            .execute_write("CREATE TABLE written (id TEXT)".to_string(), vec![])
            .await;

        assert!(matches!(
            refused,
            Err(crate::Error::NotStarted(sqlx::Error::PoolTimedOut))
        ));
        drop(held);
    }
}

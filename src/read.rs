//! Short, idempotent reads through the existing Database host pools.
use crate::{
    DatabaseConnection, QueryResult, Result, ScopedStorage, Statement, StorageError, modules,
};
use sea_orm::{sea_query::Values, sqlx};
use sea_query_binder::SqlxValues;

pub(crate) async fn rows(
    db: &DatabaseConnection,
    statement: Statement,
) -> Result<Vec<QueryResult>> {
    let pool = db.get_postgres_connection_pool();
    let values = statement.values.unwrap_or_else(|| Values(Vec::new()));
    let query = || sqlx::query_with(&statement.sql, SqlxValues(values.clone()));
    // Skip the extra ping when a pooled connection is idle. A transport failure
    // gets one retry through the regular checked pool, never on a write.
    let result = if let Some(mut conn) = pool.try_acquire() {
        match query().fetch_all(&mut *conn).await {
            Err(sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::Protocol(_)) => {
                conn.close_on_drop();
                drop(conn);
                query().fetch_all(pool).await
            }
            result => result,
        }
    } else {
        query().fetch_all(pool).await
    };
    result
        .map(|rows| rows.into_iter().map(QueryResult::from).collect())
        .map_err(
            |err| match err.as_database_error().and_then(|db| db.code()).as_deref() {
                Some("42501") => StorageError::Denied,
                Some("22023") => StorageError::Invalid("invalid read parameter".into()),
                _ => StorageError::Backend,
            },
        )
}

impl ScopedStorage {
    pub(crate) async fn read_rows(
        &self,
        module: &str,
        resource: &str,
        statement: Statement,
    ) -> Result<Vec<QueryResult>> {
        let spec = modules::spec(module).ok_or(StorageError::NotFound)?;
        if self.module != module
            || !spec
                .storage
                .iter()
                .any(|access| access.resource == resource && access.read)
        {
            return Err(StorageError::Denied);
        }
        rows(&self.db, statement).await
    }
}

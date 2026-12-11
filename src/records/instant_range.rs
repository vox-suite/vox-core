use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Alias, Expr, Order};
use uuid::Uuid;
use vox_connections::{FieldType, InstantRangeReader, Page, Result, StorageError};

use crate::{ScopedStorage, policy::Operation};

#[async_trait::async_trait]
impl InstantRangeReader for ScopedStorage {
    async fn list_by_instant(
        &self,
        resource: &str,
        field: &str,
        range: std::ops::Range<DateTime<Utc>>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<Page> {
        let invalid = || StorageError::Invalid("invalid record range or cursor".into());
        if range.start >= range.end || !(1..=100).contains(&limit) {
            return Err(invalid());
        }
        let store = self.resource(resource, Operation::Read).await?;
        if store
            .resource
            .resource
            .fields
            .get(field)
            .map(|field| field.kind)
            != Some(FieldType::Instant)
        {
            return Err(invalid());
        }
        let column = Alias::new(format!("f_{field}"));
        let id = Alias::new("id");
        let mut query = store.select();
        query
            .and_where(Expr::col(Alias::new("deleted_at")).is_null())
            .and_where(Expr::col(column.clone()).gte(range.start))
            .and_where(Expr::col(column.clone()).lt(range.end))
            .order_by(column.clone(), Order::Desc)
            .order_by(id.clone(), Order::Desc)
            .limit(u64::from(limit) + 1);
        if let Some(cursor) = cursor {
            let (instant, record) = cursor.split_once('/').ok_or_else(invalid)?;
            let instant: DateTime<Utc> = instant.parse().map_err(|_| invalid())?;
            let record = Uuid::parse_str(record).map_err(|_| invalid())?;
            if !range.contains(&instant) {
                return Err(invalid());
            }
            query.and_where(
                Expr::col(column.clone())
                    .lt(instant)
                    .or(Expr::col(column).eq(instant).and(Expr::col(id).lt(record))),
            );
        }
        let (records, has_next) = store.page(query, limit).await?;
        let next_cursor = if has_next {
            records.last().and_then(|record| {
                record
                    .data
                    .get(field)?
                    .as_str()
                    .map(|instant| format!("{instant}/{}", record.receipt.source.record_id))
            })
        } else {
            None
        };
        Ok(Page {
            records,
            next_cursor,
        })
    }
}

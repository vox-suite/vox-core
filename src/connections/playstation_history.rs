use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;
use serde::Deserialize;
use serde_json::json;
use vox_connections::{
    ACTIVITY_SCHEMA, ActivityFields, ConnectorFunction, Data, Export, Field, FieldType,
    FunctionOperation, ModelAccess, ModuleFunction, ModuleSpec, Resource, Result, SourceOrder,
    Storage, StorageAccess, StorageError, Upsert, providers::playstation,
};

use crate::{ScopedStorage, StorageHost, backend, column, stmt};

pub(crate) const RESOURCE: &str = "playtime_history";
pub(crate) const EXPORT: &str = "playtime";

pub(crate) struct EmitPlaytime;
impl ModuleFunction for EmitPlaytime {
    const MODULE: &'static str = playstation::MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "emit_playstation_playtime",
        label: "Publish playtime to Timeline",
        icon: "timer-plus",
        purpose: "Publish observed increases and the original playtime baseline",
        operation: FunctionOperation::Emit,
        resource: Some(RESOURCE),
        input_schema: "vox.record_committed.v1",
        output_schema: "vox.record_change.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}

pub async fn initialize(storage: &StorageHost) -> Result<()> {
    storage
        .provision(&super::Provider::PlayStation.spec().manifest())
        .await
}

pub(super) fn declare(spec: &mut ModuleSpec) {
    use FieldType::*;
    spec.resources.push(Resource {
        name: RESOURCE.into(),
        version: 1,
        provider_keys: true,
        fields: [
            ("title_id", Text),
            ("title", Text),
            ("platform", Text),
            ("occurred_at", Instant),
            ("duration_seconds", Duration),
            ("total_seconds", Duration),
            ("timing", Text),
        ]
        .into_iter()
        .map(|(name, kind)| {
            (
                name.into(),
                Field {
                    kind,
                    required: true,
                    nullable: false,
                    meaning: None,
                    choices: vec![],
                    fields: None,
                    items: None,
                },
            )
        })
        .collect(),
    });
    spec.storage.push(StorageAccess {
        resource: RESOURCE.into(),
        read: true,
        write: true,
        delete: false,
        purpose: "Keep PlayStation playtime observations for Timeline",
    });
    spec.exports.push(Export {
        id: EXPORT,
        resource: RESOURCE.into(),
        schema: ACTIVITY_SCHEMA,
        fields: vec![
            "title",
            "occurred_at",
            "platform",
            "duration_seconds",
            "timing",
        ],
        purpose: "Show PlayStation playtime history on Timeline",
        activity: Some(ActivityFields {
            title: "title",
            timestamp: "occurred_at",
        }),
    });
}

#[derive(Deserialize)]
struct Game {
    title_id: String,
    title: String,
    platform: String,
    last_played_at: Option<DateTime<Utc>>,
    play_duration_seconds: String,
}

pub(super) async fn capture(storage: &ScopedStorage) -> Result<()> {
    let fence = storage.begin_sync().await?;
    let (tx, table) = storage.read_resource(RESOURCE).await?;
    let rows = tx
        .query_all(stmt(
            format!(
                "SELECT f_title_id AS title_id, max(f_total_seconds) AS total
                 FROM {table} WHERE deleted_at IS NULL GROUP BY f_title_id"
            ),
            [],
        ))
        .await
        .map_err(backend)?;
    tx.commit().await.map_err(backend)?;
    let mut totals = HashMap::<String, i64>::new();
    for row in rows {
        totals.insert(column(&row, "title_id")?, column(&row, "total")?);
    }

    let mut cursor = None;
    loop {
        let page = storage
            .list(playstation::GAMES, cursor.as_deref(), 100)
            .await?;
        for record in page.records {
            let game: Game =
                serde_json::from_value(record.data.into()).map_err(|_| StorageError::Backend)?;
            let Some(played_at) = game.last_played_at else {
                continue;
            };
            let current = game
                .play_duration_seconds
                .parse::<i64>()
                .map_err(|_| StorageError::Backend)?;
            let previous = totals.get(&game.title_id).copied();
            let delta = current - previous.unwrap_or(0);
            if delta <= 0 {
                continue;
            }
            let timing = if previous.is_some() {
                "Observed playtime increase"
            } else {
                "Total playtime before first sync"
            };
            storage
                .upsert(
                    RESOURCE,
                    Upsert {
                        schema_version: 1,
                        provider_key: format!("{}:{current}", game.title_id),
                        order: SourceOrder::Fence(fence),
                        data: Data::from_iter([
                            ("title_id".into(), json!(game.title_id)),
                            ("title".into(), json!(game.title)),
                            ("platform".into(), json!(game.platform)),
                            ("occurred_at".into(), json!(played_at)),
                            ("duration_seconds".into(), json!(delta.to_string())),
                            ("total_seconds".into(), json!(current.to_string())),
                            ("timing".into(), json!(timing)),
                        ]),
                    },
                )
                .await?;
            totals.insert(game.title_id, current);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(());
        }
    }
}

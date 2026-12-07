use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use vox_connections::providers::{
    devrev, github, google, playstation, spotify, steam, strava, youtube,
};
use vox_connections::{Page, Storage, StorageError};

use super::{ConnectionError, ConnectionService, Provider, Result};

pub(crate) const SPOTIFY_PLAYBACK_EVENT: &str = "emit_songs_played_event";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FunctionOperation {
    Read,
    Project,
    Sync,
    Import,
    Status,
    Emit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelAccess {
    None,
    LinkedStatus,
    SelectedAccount,
    DisplaySelectedAccount,
}

type Name = (&'static str, &'static str, &'static str);

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ConnectorFunction {
    pub id: &'static str,
    pub label: &'static str,
    pub icon: &'static str,
    pub purpose: &'static str,
    pub operation: FunctionOperation,
    pub resource: Option<&'static str>,
    pub input_schema: &'static str,
    pub output_schema: &'static str,
    pub event_export: Option<&'static str>,
    pub export_id: Option<&'static str>,
    pub model_access: ModelAccess,
}

/// A tenant may narrow the agent access declared by installed code.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorContract {
    pub orchestrator: Vec<String>,
    pub sync_to_database: bool,
}

impl ConnectorContract {
    pub fn defaults(provider: Provider) -> Self {
        Self {
            sync_to_database: provider
                .functions()
                .iter()
                .any(|f| f.operation == FunctionOperation::Sync),
            orchestrator: provider
                .functions()
                .into_iter()
                .filter(|function| function.model_access != ModelAccess::None)
                .map(|function| function.id.to_owned())
                .collect(),
        }
    }
}

impl ConnectionService {
    pub async fn connector_contracts(
        &self,
        tenant: Uuid,
    ) -> Result<HashMap<String, ConnectorContract>> {
        self.storage
            .admin
            .query_all(crate::stmt(
                "SELECT module, contract FROM vox_connectors.module_contracts WHERE tenant_id = $1",
                [tenant.into()],
            ))
            .await
            .map_err(crate::backend)?
            .into_iter()
            .map(|row| {
                let module = crate::column(&row, "module")?;
                let value: Value = crate::column(&row, "contract")?;
                let contract = serde_json::from_value(value).map_err(|_| StorageError::Backend)?;
                Ok((module, contract))
            })
            .collect()
    }

    pub async fn save_connector_contract(
        &self,
        tenant: Uuid,
        provider: Provider,
        mut contract: ConnectorContract,
    ) -> Result<()> {
        let allowed = ConnectorContract::defaults(provider);
        if (contract.sync_to_database && !allowed.sync_to_database)
            || contract.orchestrator.len() > allowed.orchestrator.len()
            || !contract
                .orchestrator
                .iter()
                .all(|id| allowed.orchestrator.contains(id))
        {
            return Err(StorageError::Denied.into());
        }
        contract.orchestrator.sort_unstable();
        contract.orchestrator.dedup();
        self.storage
            .admin
            .execute(crate::stmt(
                "INSERT INTO vox_connectors.module_contracts (tenant_id, module, contract)
             VALUES ($1, $2, $3) ON CONFLICT (tenant_id, module)
             DO UPDATE SET contract = EXCLUDED.contract",
                [
                    tenant.into(),
                    provider.module().into(),
                    json!(contract).into(),
                ],
            ))
            .await
            .map_err(crate::backend)?;
        self.storage
            .activity
            .publish(tenant, crate::activity::Activity::ConnectorStatus);
        Ok(())
    }
}

impl Provider {
    pub fn functions(self) -> Vec<ConnectorFunction> {
        use FunctionOperation::*;
        let resource = match self {
            Self::Spotify => spotify::PLAYBACK,
            Self::PlayStation => playstation::GAMES,
            Self::GoogleCalendar => google::Kind::Calendar.resource(),
            Self::Gmail => google::Kind::Gmail.resource(),
            Self::DevRev => devrev::WORK,
            Self::Github => github::ACTIVITY,
            Self::Steam => steam::GAMES,
            Self::Youtube => youtube::WATCH_HISTORY,
            Self::Strava => strava::ACTIVITIES,
        };
        let (read, project, ingest, lifecycle): (Name, Option<Name>, Name, Name) = match self {
            Self::Spotify => (
                ("get_songs_played", "Get songs", "list-music"),
                None,
                ("sync_songs_played", "Sync songs", "music"),
                (SPOTIFY_PLAYBACK_EVENT, "Emit songs played event", "radio"),
            ),
            Self::PlayStation => (
                ("get_playstation_games", "Get PlayStation games", "gamepad"),
                Some((
                    "format_console_activity",
                    "Format console activity",
                    "joystick",
                )),
                (
                    "sync_playstation_games",
                    "Sync PlayStation games",
                    "gamepad-2",
                ),
                (
                    "check_playstation_sync",
                    "Check PlayStation sync",
                    "monitor-check",
                ),
            ),
            Self::GoogleCalendar => (
                (
                    "get_calendar_events",
                    "Get calendar events",
                    "calendar-days",
                ),
                Some((
                    "format_calendar_agenda",
                    "Format calendar agenda",
                    "calendar-range",
                )),
                (
                    "sync_calendar_events",
                    "Sync calendar events",
                    "calendar-sync",
                ),
                (
                    "check_calendar_sync",
                    "Check calendar sync",
                    "calendar-check",
                ),
            ),
            Self::Gmail => (
                ("get_email_metadata", "Get email metadata", "mails"),
                None,
                ("sync_inbox_metadata", "Sync inbox metadata", "inbox"),
                ("check_inbox_sync", "Check inbox sync", "mail-check"),
            ),
            Self::DevRev => (
                ("get_assigned_work", "Get assigned work", "clipboard-list"),
                Some(("format_work_updates", "Format work updates", "list-checks")),
                ("sync_assigned_work", "Sync assigned work", "clipboard-copy"),
                ("check_work_sync", "Check work sync", "clipboard-check"),
            ),
            Self::Github => (
                (
                    "get_commits_and_pull_requests",
                    "Get commits and PRs",
                    "git-pull-request",
                ),
                Some((
                    "format_repository_activity",
                    "Format repository activity",
                    "git-commit-horizontal",
                )),
                (
                    "sync_selected_repositories",
                    "Sync selected repos",
                    "git-branch",
                ),
                (
                    "check_repository_sync",
                    "Check repository sync",
                    "folder-check",
                ),
            ),
            Self::Steam => (
                ("get_steam_playtime", "Get Steam playtime", "timer"),
                Some(("format_steam_activity", "Format Steam activity", "trophy")),
                ("sync_steam_playtime", "Sync Steam playtime", "hourglass"),
                ("check_steam_sync", "Check Steam sync", "timer-reset"),
            ),
            Self::Youtube => (
                ("get_videos_watched", "Get videos watched", "video"),
                Some((
                    "format_watch_history",
                    "Format watch history",
                    "clapperboard",
                )),
                ("import_youtube_takeout", "Import YouTube Takeout", "film"),
                (
                    "check_watch_history_import",
                    "Check watch import",
                    "circle-play",
                ),
            ),
            Self::Strava => (
                ("get_recorded_workouts", "Get recorded workouts", "dumbbell"),
                Some((
                    "format_training_timeline",
                    "Format training timeline",
                    "route",
                )),
                (
                    "import_strava_workouts",
                    "Import Strava workouts",
                    "file-spreadsheet",
                ),
                (
                    "check_workout_import",
                    "Check workout import",
                    "heart-pulse",
                ),
            ),
        };
        let ingest_op = if matches!(self, Self::Youtube | Self::Strava) {
            Import
        } else {
            Sync
        };
        [
            Some((read, Read)),
            project.map(|name| (name, Project)),
            Some((ingest, ingest_op)),
            Some((lifecycle, if self == Self::Spotify { Emit } else { Status })),
        ]
        .into_iter()
        .flatten()
        .map(|((id, label, icon), operation)| {
            let (purpose, input_schema, output_schema) = match operation {
                Read if self == Self::Spotify => (
                    "Get songs played between start_at (inclusive) and end_at (exclusive), using RFC 3339 timestamps.",
                    "vox.spotify.song_range.v1",
                    "vox.connector_records.v1",
                ),
                Read => (
                    "Read stored records for one linked account.",
                    "vox.record_query.v1",
                    "vox.connector_records.v1",
                ),
                Project => (
                    "Format stored records for Timeline.",
                    "vox.record_query.v1",
                    vox_connections::ACTIVITY_SCHEMA,
                ),
                Sync if self == Self::Spotify => (
                    "Fetch recent plays and save them in Spotify’s Songs played table.",
                    "vox.connector_account.v1",
                    "vox.import_accepted.v1",
                ),
                Sync => (
                    "Fetch provider data and save it in Vox.",
                    "vox.connector_account.v1",
                    "vox.import_accepted.v1",
                ),
                Import => (
                    "Import a user-supplied archive into Vox.",
                    "vox.connector_file.v1",
                    "vox.import_accepted.v1",
                ),
                Status => (
                    "Check whether Vox has linked and synced this source.",
                    "vox.connector_status_query.v1",
                    "vox.connector_status.v1",
                ),
                Emit => (
                    "Publish a committed change to Songs played for linked subscribers.",
                    "vox.record_committed.v1",
                    "vox.record_change.v1",
                ),
            };
            ConnectorFunction {
                id,
                label,
                icon,
                purpose,
                operation,
                resource: (operation != Status).then_some(resource),
                input_schema,
                output_schema,
                event_export: (operation == Emit).then_some("activity"),
                export_id: (operation == Project).then_some("activity"),
                model_access: match (self, operation) {
                    (_, Status) => ModelAccess::LinkedStatus,
                    (Self::Github, Project) => ModelAccess::SelectedAccount,
                        (Self::Spotify, Read) => ModelAccess::DisplaySelectedAccount,
                    _ => ModelAccess::None,
                },
            }
        })
        .collect()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordQuery {
    instance_id: Uuid,
    record_id: Option<Uuid>,
    cursor: Option<String>,
    limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SongRange {
    instance_id: Uuid,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    cursor: Option<String>,
    limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountQuery {
    instance_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusQuery {
    instance_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportInput {
    contents: String,
}

fn input<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|_| StorageError::Invalid("invalid connector function arguments".into()).into())
}

impl ConnectionService {
    pub async fn invoke_connector_function(
        self: &Arc<Self>,
        tenant: Uuid,
        provider: Provider,
        function_id: &str,
        arguments: Value,
    ) -> Result<Value> {
        let function = provider
            .functions()
            .into_iter()
            .find(|function| function.id == function_id)
            .ok_or(ConnectionError::NotFound)?;
        if self.provider_availability()[provider.module()] != true {
            return Err(ConnectionError::Unavailable);
        }
        match function.operation {
            FunctionOperation::Emit => Err(StorageError::Denied.into()),
            FunctionOperation::Sync => {
                let AccountQuery { instance_id } = input(arguments)?;
                self.connector_scope(tenant, provider, instance_id).await?;
                self.start_sync(tenant, instance_id).await?;
                Ok(json!({"accepted": true}))
            }
            FunctionOperation::Import => {
                let ImportInput { contents } = input(arguments)?;
                self.start_import(tenant, provider, contents).await?;
                Ok(json!({"accepted": true}))
            }
            FunctionOperation::Status => {
                let StatusQuery { instance_id } = input(arguments)?;
                if let Some(id) = instance_id {
                    self.connector_scope(tenant, provider, id).await?;
                }
                let sources: Vec<_> = self.account_statuses(tenant).await?.into_iter()
                    .filter(|status| status.account.provider == provider && instance_id.is_none_or(|id| status.account.instance_id == id))
                    .map(|status| json!({"state": status.sync_state, "last_synced_at": status.last_synced_at}))
                    .collect();
                Ok(json!({"sources": sources}))
            }
            FunctionOperation::Read if provider == Provider::Spotify => {
                let query: SongRange = input(arguments)?;
                let scope = self
                    .connector_scope(tenant, provider, query.instance_id)
                    .await?;
                let page = scope
                    .list_by_instant(
                        spotify::PLAYBACK,
                        "played_at",
                        query.start_at..query.end_at,
                        query.cursor.as_deref(),
                        query.limit.unwrap_or(20),
                    )
                    .await?;
                Ok(
                    json!({"resource": spotify::PLAYBACK, "records": page.records, "next_cursor": page.next_cursor}),
                )
            }
            FunctionOperation::Read | FunctionOperation::Project => {
                let query: RecordQuery = input(arguments)?;
                let scope = self
                    .connector_scope(tenant, provider, query.instance_id)
                    .await?;
                let spec =
                    crate::modules::spec(provider.module()).ok_or(ConnectionError::Unavailable)?;
                let resource = spec
                    .resources
                    .iter()
                    .find(|resource| Some(resource.name.as_str()) == function.resource)
                    .ok_or(ConnectionError::Unavailable)?;
                let limit = query.limit.unwrap_or(20);
                if !(1..=100).contains(&limit)
                    || query
                        .cursor
                        .as_ref()
                        .is_some_and(|cursor| cursor.len() > 1024)
                    || (query.record_id.is_some()
                        && (query.cursor.is_some() || query.limit.is_some()))
                {
                    return Err(
                        StorageError::Invalid("invalid connector record query".into()).into(),
                    );
                }
                let page = match query.record_id {
                    Some(id) => Page {
                        records: scope.get(&resource.name, id).await?.into_iter().collect(),
                        next_cursor: None,
                    },
                    None => {
                        scope
                            .list(&resource.name, query.cursor.as_deref(), limit)
                            .await?
                    }
                };
                if function.operation == FunctionOperation::Read {
                    return Ok(
                        json!({"resource": resource.name, "records": page.records, "next_cursor": page.next_cursor}),
                    );
                }
                let export = spec
                    .exports
                    .iter()
                    .find(|export| Some(export.id) == function.export_id)
                    .ok_or(ConnectionError::Unavailable)?;
                let records: Vec<_> = page
                    .records
                    .iter()
                    .filter_map(|record| export.project(&record.data))
                    .collect();
                Ok(
                    json!({"schema": export.schema, "records": records, "next_cursor": page.next_cursor}),
                )
            }
        }
    }

    async fn connector_scope(
        &self,
        tenant: Uuid,
        provider: Provider,
        instance: Uuid,
    ) -> Result<crate::ScopedStorage> {
        let scope = self
            .storage
            .open(tenant, instance)
            .await
            .map_err(|error| match error {
                StorageError::Denied => ConnectionError::NotFound,
                error => error.into(),
            })?;
        if scope.module != provider.module() {
            return Err(ConnectionError::NotFound);
        }
        Ok(scope)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn every_connector_declares_unique_named_functions_and_matching_exports() {
        let mut ids = HashSet::new();
        let mut icons = HashSet::new();
        for provider in Provider::ALL {
            let spec = provider.module_spec();
            let functions = provider.functions();
            assert_eq!(
                functions.len(),
                3 + if provider == Provider::Spotify {
                    0
                } else {
                    spec.exports.len()
                }
            );
            for function in functions {
                assert!(ids.insert(function.id) && function.id.len() <= 64);
                assert!(icons.insert(function.icon));
                assert_ne!(function.label, "Activity");
                if let Some(resource) = function.resource {
                    assert!(spec.resources.iter().any(|owned| owned.name == resource));
                }
                assert!(
                    function.input_schema.ends_with(".v1")
                        && function.output_schema.ends_with(".v1")
                );
                if let Some(id) = function.export_id {
                    assert!(
                        spec.exports.iter().any(
                            |export| export.id == id && export.schema == function.output_schema
                        )
                    );
                }
                if function.model_access == ModelAccess::SelectedAccount {
                    assert_eq!(provider, Provider::Github);
                    assert_eq!(function.operation, FunctionOperation::Project);
                }
                if function.model_access == ModelAccess::LinkedStatus {
                    assert_eq!(function.operation, FunctionOperation::Status);
                }
                if function.model_access == ModelAccess::DisplaySelectedAccount {
                    assert_eq!(provider, Provider::Spotify);
                    assert_eq!(function.operation, FunctionOperation::Read);
                }
            }
        }
        assert_eq!(ids.len(), 34);
    }
}

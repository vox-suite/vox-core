use sea_orm::ConnectionTrait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{ConnectionService, Result};

pub const MAX_MEETING_CONTEXT_BYTES: usize = 800_000;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeetingAccess {
    pub summary: bool,
    pub transcript: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeetingAccessUpdate {
    pub summary: Option<bool>,
    pub transcript: Option<bool>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingView {
    Summary,
    Transcript,
}

impl MeetingAccess {
    pub fn allows(self, view: MeetingView) -> bool {
        match view {
            MeetingView::Summary => self.summary,
            MeetingView::Transcript => self.transcript,
        }
    }
}

impl ConnectionService {
    pub async fn meeting_local_day(&self, zone: &str) -> Result<String> {
        let row=self.storage.admin.query_one(crate::stmt("SELECT (now() AT TIME ZONE name)::date::text AS day FROM pg_timezone_names WHERE name=$1",[zone.to_owned().into()])).await.map_err(crate::backend)?.ok_or_else(||vox_connections::StorageError::Invalid("invalid timezone".into()))?;
        Ok(crate::column(&row, "day")?)
    }
    pub async fn meeting_access(&self, tenant: Uuid) -> Result<MeetingAccess> {
        let row = self
            .storage
            .admin
            .query_one(crate::stmt(
                "SELECT summary, transcript FROM vox_connectors.meeting_access WHERE tenant_id=$1",
                [tenant.into()],
            ))
            .await
            .map_err(crate::backend)?;
        match row {
            Some(row) => Ok(MeetingAccess {
                summary: crate::column(&row, "summary")?,
                transcript: crate::column(&row, "transcript")?,
            }),
            None => Ok(MeetingAccess::default()),
        }
    }

    pub async fn set_meeting_access(
        &self,
        tenant: Uuid,
        update: MeetingAccessUpdate,
    ) -> Result<MeetingAccess> {
        use vox_connections::StorageError;
        let row = self.storage.admin.query_one(crate::stmt(
            "INSERT INTO vox_connectors.meeting_access AS current (tenant_id, summary, transcript)
             VALUES ($1,COALESCE($2,false),COALESCE($3,false)) ON CONFLICT (tenant_id) DO UPDATE
             SET summary=COALESCE($2,current.summary), transcript=COALESCE($3,current.transcript)
             RETURNING summary, transcript",
            [tenant.into(), update.summary.into(), update.transcript.into()],
        )).await.map_err(crate::backend)?.ok_or(StorageError::Backend)?;
        Ok(MeetingAccess {
            summary: crate::column(&row, "summary")?,
            transcript: crate::column(&row, "transcript")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meeting_access_is_opt_in_for_each_view() {
        let defaults = MeetingAccess::default();
        assert!(!defaults.allows(MeetingView::Summary));
        assert!(!defaults.allows(MeetingView::Transcript));
        let summary_only = MeetingAccess {
            summary: true,
            ..defaults
        };
        assert!(summary_only.allows(MeetingView::Summary));
        assert!(!summary_only.allows(MeetingView::Transcript));
        let transcript_only = MeetingAccess {
            transcript: true,
            ..defaults
        };
        assert!(!transcript_only.allows(MeetingView::Summary));
        assert!(transcript_only.allows(MeetingView::Transcript));
    }
}

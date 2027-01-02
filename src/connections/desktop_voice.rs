use sea_orm::ConnectionTrait;
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{ConnectionService, Result, agent_identity::AgentIdentity};

#[derive(Serialize)]
pub struct VoiceTicket {
    pub session_id: Uuid,
    pub ticket: Uuid,
    pub media_path: &'static str,
}

#[derive(Serialize)]
pub struct DesktopVoiceSession {
    pub tenant_id: Uuid,
    pub memory_v1: bool,
    pub blueprint_v1: bool,
    pub session_id: Uuid,
    pub identity: AgentIdentity,
}

fn ticket_hash(ticket: Uuid) -> String {
    hex::encode(Sha256::digest(ticket.as_bytes()))
}

impl ConnectionService {
    pub async fn active_desktop_owner(&self, id: Uuid) -> Result<Option<Uuid>> {
        let row=self.storage.admin.query_one(crate::stmt("SELECT o.tenant_id FROM vox_connectors.desktop_voice_owners o
          JOIN public.voice_sessions s ON s.id=o.session_id WHERE s.id=$1 AND s.channel='desktop' AND s.status='active'
          AND s.ended_at IS NULL AND s.started_at>now()-interval '12 hours'",[id.into()])).await.map_err(crate::backend)?;
        Ok(row.map(|r| crate::column(&r, "tenant_id")).transpose()?)
    }
    pub async fn issue_desktop_voice(&self, tenant: Uuid) -> Result<VoiceTicket> {
        let session_id = Uuid::new_v4();
        let ticket = Uuid::new_v4();
        self.storage.admin.execute(crate::stmt(
            "INSERT INTO vox_connectors.desktop_voice_tickets VALUES ($1, $2, $3, now() + interval '1 minute')
             ON CONFLICT (tenant_id) DO UPDATE SET session_id = EXCLUDED.session_id,
                 ticket_hash = EXCLUDED.ticket_hash, expires_at = EXCLUDED.expires_at",
            [tenant.into(), session_id.into(), ticket_hash(ticket).into()],
        )).await.map_err(crate::backend)?;
        Ok(VoiceTicket {
            session_id,
            ticket,
            media_path: "/twilio/media?transport=desktop",
        })
    }

    pub async fn redeem_desktop_voice(&self, ticket: Uuid) -> Result<Option<DesktopVoiceSession>> {
        let row = self.storage.admin.query_one(crate::stmt(
            "WITH claimed AS (
                DELETE FROM vox_connectors.desktop_voice_tickets
                WHERE ticket_hash = $1 AND expires_at > now() RETURNING session_id, tenant_id
             ), started AS (
                INSERT INTO public.voice_sessions (id, channel, status, started_at)
                SELECT session_id, 'desktop', 'active', now() FROM claimed RETURNING id
             ), owned AS (
                INSERT INTO vox_connectors.desktop_voice_owners(session_id,tenant_id)
                SELECT started.id,claimed.tenant_id FROM started JOIN claimed ON started.id=claimed.session_id
                JOIN auth.users account ON account.id=claimed.tenant_id
             )
             SELECT claimed.session_id, claimed.tenant_id, identity.identity FROM claimed JOIN started ON started.id = claimed.session_id
             LEFT JOIN vox_connectors.agent_identities identity ON identity.tenant_id = claimed.tenant_id",
            [ticket_hash(ticket).into()],
        )).await.map_err(crate::backend)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let profile: Option<serde_json::Value> = crate::column(&row, "identity")?;
        let identity = profile
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| vox_connections::StorageError::Backend)?
            .unwrap_or_default();
        Ok(Some(DesktopVoiceSession {
            tenant_id: crate::column(&row, "tenant_id")?,
            blueprint_v1: true,
            memory_v1: self.memory_voice_enabled(crate::column(&row, "tenant_id")?),
            session_id: crate::column(&row, "session_id")?,
            identity,
        }))
    }
}

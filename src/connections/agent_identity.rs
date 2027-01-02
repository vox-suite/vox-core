use sea_orm::ConnectionTrait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vox_connections::StorageError;

use super::{ConnectionService, Result};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIdentity {
    pub name: String,
    pub persona: Persona,
    pub voice: Voice,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Persona {
    CalmColleague,
    MatureMan,
    CleverChild,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Voice {
    AaiKyla,
    AaiPeter,
    AaiCarrie,
    AaiBuford,
    AaiTitus,
    AaiGregorio,
    AaiMontgomery,
}

impl Default for AgentIdentity {
    fn default() -> Self {
        Self {
            name: "Vox".into(),
            persona: Persona::CalmColleague,
            voice: Voice::AaiMontgomery,
        }
    }
}

impl AgentIdentity {
    pub fn valid(&self) -> bool {
        !self.name.is_empty()
            && self.name.trim() == self.name
            && self.name.chars().count() <= 32
            && self
                .name
                .chars()
                .all(|c| c.is_alphabetic() || matches!(c, ' ' | '-' | '\'' | '’'))
    }

    pub fn instruction(&self) -> String {
        let style = match self.persona {
            Persona::CalmColleague => "Sound like a calm, curious colleague.",
            Persona::MatureMan => {
                "Speak like a calm, clever older man. Be dependable and quietly warm. Offer practical support, with understated wit when it fits."
            }
            Persona::CleverChild => {
                "Use the curiosity, playful wit, and simple language of a clever child."
            }
        };
        format!("Your display name is {:?}. {style}", self.name)
    }
}

impl ConnectionService {
    pub async fn agent_identity(&self, tenant: Uuid) -> Result<AgentIdentity> {
        let row = crate::read::rows(
            &self.storage.admin,
            crate::stmt(
                "SELECT identity FROM vox_connectors.agent_identities WHERE tenant_id=$1",
                [tenant.into()],
            ),
        )
        .await?
        .pop();
        let Some(row) = row else {
            return Ok(AgentIdentity::default());
        };
        serde_json::from_value(crate::column(&row, "identity")?)
            .map_err(|_| StorageError::Backend.into())
    }

    /// The phone number selects presentation only; it never establishes an authenticated tenant.
    pub async fn caller_identity(&self, number: &str) -> Result<Option<AgentIdentity>> {
        let Some(digits) = number.strip_prefix('+') else {
            return Ok(None);
        };
        if digits.is_empty()
            || digits.len() > 15
            || digits.starts_with('0')
            || !digits.bytes().all(|c| c.is_ascii_digit())
        {
            return Ok(None);
        }
        let rows = self
            .storage
            .admin
            .query_all(crate::stmt(
                "SELECT u.id, i.identity FROM auth.users u
             LEFT JOIN vox_connectors.agent_identities i ON i.tenant_id=u.id
             WHERE u.phone IN ($1,$2) AND u.phone_confirmed_at IS NOT NULL
               AND u.deleted_at IS NULL AND u.is_anonymous IS NOT TRUE
               AND (u.banned_until IS NULL OR u.banned_until <= now()) LIMIT 2",
                [number.into(), digits.into()],
            ))
            .await
            .map_err(crate::backend)?;
        let [row] = rows.as_slice() else {
            return Ok(None);
        };
        let value: Option<serde_json::Value> = crate::column(row, "identity")?;
        match value {
            Some(value) => serde_json::from_value(value)
                .map(Some)
                .map_err(|_| StorageError::Backend.into()),
            None => Ok(Some(AgentIdentity::default())),
        }
    }

    pub async fn phone_link_conflicts(&self, user: Uuid, number: &str) -> Result<bool> {
        let digits = number.trim_start_matches('+');
        let row = self
            .storage
            .admin
            .query_one(crate::stmt(
                "SELECT EXISTS(SELECT 1 FROM auth.users
                WHERE id <> $1 AND deleted_at IS NULL
                AND (phone IN ($2, $3) OR phone_change IN ($2, $3))) AS conflict",
                [user.into(), digits.into(), format!("+{digits}").into()],
            ))
            .await
            .map_err(crate::backend)?;
        let row = row.ok_or(StorageError::Backend)?;
        Ok(crate::column(&row, "conflict")?)
    }

    pub async fn save_agent_identity(&self, tenant: Uuid, identity: &AgentIdentity) -> Result<()> {
        self.storage
            .admin
            .execute(crate::stmt(
                "INSERT INTO vox_connectors.agent_identities (tenant_id, identity) VALUES ($1,$2)
             ON CONFLICT (tenant_id) DO UPDATE SET identity=EXCLUDED.identity",
                [tenant.into(), serde_json::json!(identity).into()],
            ))
            .await
            .map_err(crate::backend)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn speaking_voices_round_trip_through_saved_identity() {
        for voice in ["aai-kyla", "aai-gregorio", "aai-montgomery"] {
            let data = serde_json::json!({"name":"Vox","persona":"calm_colleague","voice":voice});
            let identity: AgentIdentity = serde_json::from_value(data.clone()).unwrap();
            assert!(identity.valid());
            assert_eq!(serde_json::to_value(identity).unwrap(), data);
        }
        assert_eq!(
            serde_json::to_value(AgentIdentity::default()).unwrap()["voice"],
            "aai-montgomery"
        );
    }
}

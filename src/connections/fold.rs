//! A read-only Fold client. Never proxy arbitrary MCP requests from the UI.
mod mcp;
use super::{ConnectionError as Error, ConnectionService, Result};
use crate::{backend, column, stmt};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use sea_orm::{ConnectionTrait, TransactionTrait};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;
use vox_connections::{
    ConnectorFunction, FunctionOperation, Manifest, ModelAccess, ModuleFunction, ModuleKind,
    ModuleSpec, RegisteredFunction, ServiceAccess, ServiceOperation,
};

pub const MODULE: &str = "fold";
pub const CALLBACK: &str = "/v1/connectors/fold/callback";
const RESOURCE: &str = "https://mcp.fold.money/mcp";
struct SyncFold;
impl ModuleFunction for SyncFold {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "sync_fold",
        label: "Sync Fold",
        icon: "refresh-cw",
        purpose: "Read posted INR transactions into Finance",
        operation: FunctionOperation::Sync,
        resource: None,
        input_schema: "fold.sync.v1",
        output_schema: "finance.count.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
static FUNCTIONS: [RegisteredFunction; 1] = [RegisteredFunction::new(&SyncFold)];
pub fn spec() -> ModuleSpec {
    let mut spec = ModuleSpec::new(
        Manifest {
            module: MODULE.into(),
            resources: vec![],
        },
        "Fold",
        "Read Indian bank and card transactions into Finance",
        ModuleKind::Connector,
    );
    spec.functions = &FUNCTIONS;
    spec.service_access.push(ServiceAccess {
        target: crate::finance::MODULE,
        operation: ServiceOperation::Invoke,
        purpose: "Send transactions to Finance for reconciliation",
    });
    spec
}
#[derive(Serialize, Deserialize)]
struct Pending {
    client_id: String,
    verifier: String,
    redirect: String,
}
#[derive(Serialize, Deserialize)]
struct Auth {
    client_id: String,
    access_token: String,
    refresh_token: Option<String>,
    expires: i64,
}
fn random() -> Result<String> {
    let mut b = [0; 32];
    SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| Error::Credentials)?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}
fn digest(s: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(s.as_bytes()))
}
fn http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|_| Error::Unavailable)
}
fn redirect() -> Option<String> {
    let url = url::Url::parse(&std::env::var("FOLD_REDIRECT_URI").ok()?).ok()?;
    (url.scheme() == "https"
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path() == CALLBACK)
        .then(|| url.into())
}
pub(super) fn enabled() -> bool {
    redirect().is_some()
}
async fn token(client_id: String, fields: &[(&str, &str)]) -> Result<Auth> {
    let body = {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.append_pair("client_id", &client_id)
            .append_pair("resource", RESOURCE)
            .extend_pairs(fields.iter().copied());
        form.finish()
    };
    let v = http()?
        .post("https://mcp.fold.money/oauth/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|_| Error::Credentials)?
        .json::<Value>()
        .await
        .map_err(|_| Error::Credentials)?;
    if v["scope"].as_str().is_some_and(|s| {
        s.split_whitespace()
            .any(|p| !matches!(p, "mcp:read" | "offline_access"))
    }) {
        return Err(Error::Credentials);
    }
    Ok(Auth {
        client_id,
        access_token: v["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Credentials)?
            .into(),
        refresh_token: v["refresh_token"].as_str().map(str::to_owned),
        expires: Utc::now().timestamp() + v["expires_in"].as_i64().unwrap_or(3600).clamp(0, 86400),
    })
}
impl ConnectionService {
    pub async fn fold_start(&self, tenant: Uuid) -> Result<Value> {
        let redirect = redirect().ok_or(Error::Unavailable)?;
        let verifier = random()?;
        let state = random()?;
        let client = http()?
            .post("https://mcp.fold.money/oauth/register")
            .json(&json!({
                "client_name":"Vox Finance",
                "redirect_uris":[&redirect],
                "token_endpoint_auth_method":"none",
                "grant_types":["authorization_code","refresh_token"],
                "response_types":["code"],
                "scope":"mcp:read offline_access"
            }))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| Error::Unavailable)?
            .json::<Value>()
            .await
            .map_err(|_| Error::Unavailable)?;
        let client_id = client["client_id"]
            .as_str()
            .ok_or(Error::Unavailable)?
            .to_owned();
        let mut url = url::Url::parse("https://mcp.fold.money/oauth/authorize").unwrap();
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &redirect)
            .append_pair("resource", RESOURCE)
            .append_pair("scope", "mcp:read offline_access")
            .append_pair("state", &state)
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &digest(&verifier));
        let pending = self.cipher.seal(
            &format!("fold/setup/{tenant}"),
            &Pending {
                client_id,
                verifier,
                redirect,
            },
        )?;
        let saved = self
            .storage
            .admin
            .execute(stmt(
                "INSERT INTO vox_connectors.fold_links
             (tenant_id,state_hash,pending,expires_at) VALUES ($1,$2,$3,now()+interval '10 minutes') ON CONFLICT(tenant_id) DO UPDATE SET
             state_hash=excluded.state_hash,pending=excluded.pending,expires_at=excluded.expires_at
             WHERE fold_links.credentials IS NULL",
                [tenant.into(), digest(&state).into(), pending.into()],
            ))
            .await
            .map_err(backend)?;
        if saved.rows_affected() != 1 {
            return Err(Error::SetupExpired);
        }
        Ok(json!({"url":url.as_str()}))
    }
    pub async fn fold_callback(&self, state: &str, code: Option<&str>) -> Result<()> {
        let code = code
            .filter(|s| !s.is_empty() && s.len() <= 4096)
            .ok_or(Error::SetupExpired)?;
        let hash = digest(state);
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "UPDATE vox_connectors.fold_links SET expires_at=NULL WHERE state_hash=$1 AND
             expires_at>now() RETURNING tenant_id,pending",
                [hash.clone().into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(Error::SetupExpired)?;
        let tenant: Uuid = column(&row, "tenant_id")?;
        let p: Pending = self
            .cipher
            .open(&format!("fold/setup/{tenant}"), column(&row, "pending")?)?;
        if redirect().as_ref() != Some(&p.redirect) {
            return Err(Error::SetupExpired);
        }
        let auth = token(
            p.client_id,
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &p.redirect),
                ("code_verifier", &p.verifier),
            ],
        )
        .await?;
        let encrypted = self.cipher.seal(&format!("fold/auth/{tenant}"), &auth)?;
        let saved = self
            .storage
            .admin
            .execute(stmt(
                "UPDATE vox_connectors.fold_links SET
             credentials=$1,state_hash=NULL,pending=NULL,next_sync=now() WHERE tenant_id=$2
             AND state_hash=$3",
                [encrypted.into(), tenant.into(), hash.into()],
            ))
            .await
            .map_err(backend)?;
        if saved.rows_affected() != 1 {
            return Err(Error::SetupExpired);
        }
        self.storage
            .activity
            .publish(tenant, crate::activity::Activity::ConnectorStatus);
        Ok(())
    }
    pub async fn fold_status(&self, tenant: Uuid) -> Result<Value> {
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "SELECT last_success,failed,lease IS NOT NULL AND next_sync>now() AS running
             FROM vox_connectors.fold_links WHERE tenant_id=$1 AND credentials IS NOT NULL",
                [tenant.into()],
            ))
            .await
            .map_err(backend)?;
        match row {
            None => Ok(json!({"connected":false})),
            Some(r) => Ok(
                json!({"connected":true,"last_success":column::<Option<DateTime<Utc>>>(&r,"last_success")?,"failed":column::<bool>(&r,"failed")?,"running":column::<bool>(&r,"running")?}),
            ),
        }
    }
    pub async fn fold_disconnect(&self, tenant: Uuid) -> Result<()> {
        self.storage
            .admin
            .execute(stmt(
                "DELETE FROM vox_connectors.fold_links WHERE tenant_id=$1",
                [tenant.into()],
            ))
            .await
            .map_err(backend)?;
        self.storage
            .activity
            .publish(tenant, crate::activity::Activity::ConnectorStatus);
        Ok(())
    }
    async fn fold_import(&self, tenant: Uuid, lease: Uuid, encrypted: Vec<u8>) -> Result<usize> {
        let context = format!("fold/auth/{tenant}");
        let mut auth: Auth = self.cipher.open(&context, encrypted)?;
        if auth.expires <= Utc::now().timestamp() + 60 {
            let refresh = auth.refresh_token.ok_or(Error::Credentials)?;
            auth = token(
                auth.client_id,
                &[("grant_type", "refresh_token"), ("refresh_token", &refresh)],
            )
            .await?;
            auth.refresh_token.get_or_insert(refresh);
            let saved = self
                .storage
                .admin
                .execute(stmt(
                    "UPDATE vox_connectors.fold_links SET credentials=$1 WHERE tenant_id=$2 AND
             lease=$3",
                    [
                        self.cipher.seal(&context, &auth)?.into(),
                        tenant.into(),
                        lease.into(),
                    ],
                ))
                .await
                .map_err(backend)?;
            if saved.rows_affected() != 1 {
                return Err(Error::NotFound);
            }
        }
        let rows = mcp::fetch(http()?, &auth.access_token).await?;
        // Serialize disconnect against the final import, without holding a DB lock during HTTP.
        let tx = self.storage.admin.begin().await.map_err(backend)?;
        tx.query_one(stmt(
            "SELECT tenant_id FROM vox_connectors.fold_links WHERE tenant_id=$1 AND
             lease=$2 FOR UPDATE",
            [tenant.into(), lease.into()],
        ))
        .await
        .map_err(backend)?
        .ok_or(Error::NotFound)?;
        let changed = self.finance().ingest(tenant, rows).await?;
        tx.commit().await.map_err(backend)?;
        Ok(changed)
    }
    pub async fn fold_sync(&self, tenant: Uuid) -> Result<usize> {
        if !enabled() {
            return Err(Error::Unavailable);
        }
        crate::modules::spec(MODULE)
            .ok_or(Error::Unavailable)?
            .function::<SyncFold>()?;
        crate::policy::Rule::service(MODULE, crate::finance::MODULE).ok_or(Error::Unavailable)?;
        let lease = Uuid::new_v4();
        let row = self
            .storage
            .admin
            .query_one(stmt(
                "UPDATE vox_connectors.fold_links SET lease=$1,next_sync=now()+interval '5 minutes' WHERE tenant_id=$2 AND credentials IS NOT NULL AND (lease IS NULL OR
             next_sync<=now()) RETURNING credentials",
                [lease.into(), tenant.into()],
            ))
            .await
            .map_err(backend)?
            .ok_or(Error::SyncRunning)?;
        let result = tokio::time::timeout(
            Duration::from_secs(180),
            self.fold_import(tenant, lease, column(&row, "credentials")?),
        )
        .await
        .unwrap_or(Err(Error::Unavailable));
        self.storage
            .admin
            .execute(stmt(
                "UPDATE vox_connectors.fold_links SET lease=NULL,failed=$1,last_success=CASE
             WHEN $1 THEN last_success ELSE now() END,next_sync=now()+CASE WHEN $1 THEN
             interval '1 hour' ELSE interval '6 hours' END WHERE tenant_id=$2 AND lease=$3",
                [result.is_err().into(), tenant.into(), lease.into()],
            ))
            .await
            .map_err(backend)?;
        result
    }
    pub async fn poll_fold(self: Arc<Self>) {
        if !enabled() {
            return;
        }
        loop {
            let due = stmt(
                "SELECT tenant_id FROM vox_connectors.fold_links
                 WHERE credentials IS NOT NULL AND next_sync<=now()
                 ORDER BY next_sync LIMIT 20",
                [],
            );
            match self.storage.admin.query_all(due).await {
                Ok(rows) => {
                    for row in rows {
                        if let Ok(tenant) = column(&row, "tenant_id") {
                            let _ = self.fold_sync(tenant).await;
                        }
                    }
                }
                Err(_) => tracing::warn!("Could not check Fold sync schedule"),
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }
}

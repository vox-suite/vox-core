//! Private, compressed versions. Only the authenticated tenant's scoped index
//! can name the object to read. The model has no storage capability.
use super::ConnectionService;
use crate::{ScopedStorage, StorageHost, backend, stmt};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use object_store::{ObjectStore, ObjectStoreExt, path::Path};
use sea_orm::{ConnectionTrait, TransactionTrait};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{Read, Write},
    sync::Arc,
};
use uuid::Uuid;
use vox_connections::{
    ConnectorFunction, Create, Field, FieldType, FunctionOperation, Manifest, ModelAccess,
    ModuleFunction, ModuleKind, ModuleSpec, RegisteredFunction, Resource, Result, Storage,
    StorageAccess, StorageError, Update,
};

pub const MODULE: &str = "blueprint";
const INDEX: &str = "sheets";
pub const MAX_BYTES: usize = 16 * 1024 * 1024;
struct Save;
struct Open;
impl ModuleFunction for Save {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "save_sheet",
        label: "Save Blueprint",
        icon: "blueprint",
        purpose: "Save a private drawing and its submitted work",
        operation: FunctionOperation::Import,
        resource: Some(INDEX),
        input_schema: "blueprint.save.v1",
        output_schema: "blueprint.receipt.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}
impl ModuleFunction for Open {
    const MODULE: &'static str = MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "open_sheet",
        label: "Open Blueprint",
        purpose: "List or open saved drawings",
        operation: FunctionOperation::Read,
        input_schema: "blueprint.open.v1",
        output_schema: "blueprint.library.v1",
        ..Save::FUNCTION
    };
}
static FUNCTIONS: [RegisteredFunction; 2] = [
    RegisteredFunction::new(&Save),
    RegisteredFunction::new(&Open),
];
pub fn spec() -> ModuleSpec {
    let fields = ["title", "snapshot"]
        .into_iter()
        .map(|key| {
            (
                key.to_string(),
                Field {
                    kind: FieldType::Text,
                    required: true,
                    nullable: false,
                    meaning: None,
                    choices: vec![],
                    fields: None,
                    items: None,
                },
            )
        })
        .collect();
    let mut spec = ModuleSpec::new(
        Manifest {
            module: MODULE.into(),
            resources: vec![Resource {
                name: INDEX.into(),
                version: 1,
                provider_keys: false,
                fields,
            }],
        },
        "Blueprint",
        "Keep drawings and submitted work in a private library",
        ModuleKind::Module,
    );
    spec.storage.push(StorageAccess {
        resource: INDEX.into(),
        read: true,
        write: true,
        delete: false,
        purpose: "Maintain the account's Blueprint index",
    });
    spec.functions = &FUNCTIONS;
    spec
}
impl StorageHost {
    pub async fn enable_blueprints(&mut self, objects: Arc<dyn ObjectStore>) -> Result<()> {
        self.provision(&spec().manifest()).await?;
        self.blueprint_objects = Some(objects);
        Ok(())
    }
    async fn blueprint_scope<F: ModuleFunction>(
        &self,
        tenant: Uuid,
    ) -> Result<(ScopedStorage, &dyn ObjectStore)> {
        let objects = self
            .blueprint_objects
            .as_deref()
            .ok_or(StorageError::Backend)?;
        crate::modules::spec(MODULE)
            .ok_or(StorageError::NotFound)?
            .function::<F>()?;
        if let Some(scope) = self
            .active_module_scope(&self.admin, tenant, MODULE)
            .await?
        {
            return Ok((scope, objects));
        }
        let tx = self.admin.begin().await.map_err(backend)?;
        tx.query_one(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            [format!("blueprint:{tenant}").into()],
        ))
        .await
        .map_err(backend)?;
        let scope = match self.active_module_scope(&tx, tenant, MODULE).await? {
            Some(s) => s,
            None => {
                if tx
                    .query_one(stmt(
                        "SELECT 1 FROM vox_storage.bindings WHERE tenant_id=$1 AND module=$2",
                        [tenant.into(), MODULE.into()],
                    ))
                    .await
                    .map_err(backend)?
                    .is_some()
                {
                    return Err(StorageError::Denied);
                }
                self.grant_installed_module_in(&tx, tenant, MODULE).await?
            }
        };
        tx.commit().await.map_err(backend)?;
        Ok((scope, objects))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveSheet {
    operation_id: Uuid,
    id: Option<Uuid>,
    revision: i64,
    document: Document,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    drawing: Drawing,
    answers: Vec<(String, Submission)>,
    messages: Vec<Message>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Drawing {
    title: String,
    steps: Vec<Value>,
    links: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fps: Option<u8>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    answer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<crate::agent::blueprint::Review>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    from: String,
    text: String,
}
fn invalid() -> StorageError {
    StorageError::Invalid("Invalid Blueprint".into())
}
impl Document {
    fn validate(&self) -> Result<()> {
        let d = &self.drawing;
        if d.title.trim().is_empty()
            || d.title.encode_utf16().count() > 160
            || d.title.contains('\0')
            || d.steps.len() > 2048
            || d.links.len() > 80
            || self.messages.len() > 80
            || self.messages.iter().any(|m| {
                !matches!(m.from.as_str(), "user" | "vox") || m.text.encode_utf16().count() > 4096
            })
            || d.fps.is_some_and(|n| !(1..=30).contains(&n))
        {
            return Err(invalid());
        }
        let mut steps = HashMap::new();
        for s in &d.steps {
            let id = s["id"].as_str().ok_or_else(invalid)?;
            if id.is_empty()
                || id.len() > 48
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                || s["label"]
                    .as_str()
                    .is_none_or(|v| v.trim().is_empty() || v.encode_utf16().count() > 160)
                || !s["x"].is_number()
                || !s["y"].is_number()
                || steps.insert(id, s).is_some()
            {
                return Err(invalid());
            }
        }
        for link in &d.links {
            for key in ["from", "to"] {
                if !steps.contains_key(link[key].as_str().ok_or_else(invalid)?) {
                    return Err(invalid());
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        for (id, a) in &self.answers {
            if !seen.insert(id)
                || steps.get(id.as_str()).is_none_or(|s| s["question"] != true)
                || a.answer.trim().is_empty()
                || a.answer.encode_utf16().count() > 1000
                || a.review.as_ref().is_some_and(|r| !r.valid())
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
    fn preserves(&self, old: &Self) -> bool {
        let answers: HashMap<_, _> = self.answers.iter().map(|(id, a)| (id, a)).collect();
        let question = |s: &Value| json!([s["label"], s["math"], s["note"], s["sketch"]]);
        let questions: HashMap<_, _> = self
            .drawing
            .steps
            .iter()
            .filter(|s| s["question"] == true)
            .map(|s| (s["id"].as_str().unwrap_or_default(), s))
            .collect();
        let before: HashMap<_, _> = old
            .drawing
            .steps
            .iter()
            .map(|s| (s["id"].as_str().unwrap_or_default(), s))
            .collect();
        old.answers.iter().all(|(id, a)| {
            answers.get(id).is_some_and(|next| {
                a.answer == next.answer
                    && (a.review.is_none() || a.review == next.review)
                    && questions
                        .get(id.as_str())
                        .zip(before.get(id.as_str()))
                        .is_some_and(|(x, y)| question(x) == question(y))
            })
        })
    }
}
fn compress(doc: &Document) -> Result<(String, Vec<u8>)> {
    doc.validate()?;
    let raw = serde_json::to_vec(doc).map_err(|_| invalid())?;
    if raw.len() > MAX_BYTES {
        return Err(invalid());
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&raw).map_err(|_| StorageError::Backend)?;
    Ok((
        hex::encode(Sha256::digest(&raw)),
        encoder.finish().map_err(|_| StorageError::Backend)?,
    ))
}
fn path(tenant: Uuid, hash: &str) -> Result<Path> {
    if hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(StorageError::Backend);
    }
    Ok(Path::from(format!("blueprints/{tenant}/v1/{hash}.json.gz")))
}
async fn read(objects: &dyn ObjectStore, tenant: Uuid, hash: &str) -> Result<Document> {
    let result = objects
        .get(&path(tenant, hash)?)
        .await
        .map_err(|_| StorageError::Backend)?;
    if result.meta.size > (MAX_BYTES + 65536) as u64 {
        return Err(StorageError::Backend);
    }
    let data = result.bytes().await.map_err(|_| StorageError::Backend)?;
    let mut bytes = Vec::new();
    GzDecoder::new(&data[..])
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| StorageError::Backend)?;
    if bytes.len() > MAX_BYTES || hex::encode(Sha256::digest(&bytes)) != hash {
        return Err(StorageError::Backend);
    }
    serde_json::from_slice(&bytes).map_err(|_| StorageError::Backend)
}
impl ConnectionService {
    pub fn blueprints_enabled(&self) -> bool {
        self.storage.blueprint_objects.is_some()
    }
    pub async fn saved_sheets(&self, tenant: Uuid) -> Result<Value> {
        let (scope, _) = self.storage.blueprint_scope::<Open>(tenant).await?;
        let mut cursor = None;
        let mut sheets = vec![];
        loop {
            let page = scope.list(INDEX, cursor.as_deref(), 100).await?;
            for r in page.records {
                sheets.push(json!({"id":r.receipt.source.record_id,"title":r.data["title"],"updated":r.updated_at}));
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        Ok(json!({"sheets":sheets}))
    }
    pub async fn open_sheet(&self, tenant: Uuid, id: Uuid) -> Result<Value> {
        let (scope, objects) = self.storage.blueprint_scope::<Open>(tenant).await?;
        let r = scope.get(INDEX, id).await?.ok_or(StorageError::NotFound)?;
        let doc = read(
            objects,
            tenant,
            r.data["snapshot"].as_str().ok_or(StorageError::Backend)?,
        )
        .await?;
        Ok(json!({"id":id,"revision":r.receipt.revision,"document":doc}))
    }
    pub async fn save_sheet(&self, tenant: Uuid, input: SaveSheet) -> Result<Value> {
        let (scope, objects) = self.storage.blueprint_scope::<Save>(tenant).await?;
        let SaveSheet {
            operation_id,
            id,
            revision,
            document,
        } = input;
        let (hash, bytes) = compress(&document)?;
        if let Some(id) = id {
            let current = scope.get(INDEX, id).await?.ok_or(StorageError::NotFound)?;
            let previous = current.data["snapshot"]
                .as_str()
                .ok_or(StorageError::Backend)?;
            if previous == hash {
                return Ok(json!({"id":id,"revision":current.receipt.revision}));
            }
            if current.receipt.revision != revision {
                return Err(StorageError::Conflict);
            }
            let old = read(objects, tenant, previous).await?;
            if !document.preserves(&old) {
                return Err(StorageError::Conflict);
            }
        } else if revision != 0 {
            return Err(invalid());
        }
        // Publish the pointer only after the immutable content is durable.
        objects
            .put(&path(tenant, &hash)?, bytes.into())
            .await
            .map_err(|_| StorageError::Backend)?;
        let data = [
            ("title".into(), json!(document.drawing.title)),
            ("snapshot".into(), json!(hash)),
        ]
        .into_iter()
        .collect();
        let receipt = match id {
            Some(id) => {
                scope
                    .update(
                        INDEX,
                        id,
                        Update {
                            operation_id,
                            expected_revision: revision,
                            schema_version: 1,
                            data,
                        },
                    )
                    .await?
            }
            None => {
                scope
                    .create(
                        INDEX,
                        Create {
                            operation_id,
                            schema_version: 1,
                            data,
                        },
                    )
                    .await?
            }
        };
        Ok(json!({"id":receipt.source.record_id,"revision":receipt.revision}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    fn doc(answer: &str) -> Document {
        serde_json::from_value(json!({
            "drawing":{"title":"Practice","steps":[{"id":"q","question":true,"label":"Integrate x","x":0,"y":0}],"links":[]},
            "answers":[["q",{"answer":answer}]],"messages":[]
        })).unwrap()
    }
    #[tokio::test]
    async fn gzip_roundtrip_and_answer_lock() {
        let objects = object_store::memory::InMemory::new();
        let account = Uuid::new_v4();
        let mut source = doc("x² + C");
        let original = doc("x² + C");
        assert!(!doc("different answer").preserves(&original));
        source.answers[0].1.review = Some(
            serde_json::from_value(
                json!({"correct":false,"correction":"x²/2 + C","explanation":"Divide by two."}),
            )
            .unwrap(),
        );
        assert!(source.preserves(&original));
        assert!(!original.preserves(&source));
        for n in 1..2048 {
            source.drawing.steps.push(
                json!({"id":n.to_string(),"label":"Worked example","math":"x^2/2+C","x":0,"y":n}),
            );
        }
        let raw = serde_json::to_vec(&source).unwrap();
        let (hash, bytes) = compress(&source).unwrap();
        eprintln!(
            "Blueprint 2048 lines: {} bytes, gzip {} bytes",
            raw.len(),
            bytes.len()
        );
        assert!(bytes.len() < raw.len() / 2);
        let key = path(account, &hash).unwrap();
        objects.put(&key, bytes.into()).await.unwrap();
        let result = read(&objects, account, &hash).await.unwrap();
        assert_eq!(serde_json::to_vec(&result).unwrap(), raw);
        assert!(read(&objects, Uuid::new_v4(), &hash).await.is_err());
        objects.put(&key, vec![0; 20].into()).await.unwrap();
        assert!(read(&objects, account, &hash).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, optionally a loopback S3 fixture"]
    async fn private_sheet_roundtrip() {
        let mut storage = StorageHost::connect(
            &env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        let objects: Arc<dyn ObjectStore> = match env::var("VOX_TEST_S3_ENDPOINT") {
            Ok(endpoint) => {
                assert!(endpoint.starts_with("http://127.0.0.1:"));
                Arc::new(
                    object_store::aws::AmazonS3Builder::new()
                        .with_bucket_name("vox-test")
                        .with_access_key_id("S3RVER")
                        .with_secret_access_key("S3RVER")
                        .with_region("us-east-1")
                        .with_allow_http(true)
                        .with_endpoint(endpoint)
                        .build()
                        .unwrap(),
                )
            }
            Err(env::VarError::NotPresent) => Arc::new(object_store::memory::InMemory::new()),
            Err(e) => panic!("{e}"),
        };
        storage.enable_blueprints(objects).await.unwrap();
        let service = ConnectionService::new(storage, &[3; 32], None, None).unwrap();
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let create = Uuid::new_v4();
        let initial = || SaveSheet {
            operation_id: create,
            id: None,
            revision: 0,
            document: doc("x² + C"),
        };
        let receipt = service.save_sheet(owner, initial()).await.unwrap();
        assert_eq!(receipt, service.save_sheet(owner, initial()).await.unwrap());
        let id = serde_json::from_value(receipt["id"].clone()).unwrap();
        assert!(service.open_sheet(other, id).await.is_err());
        assert_eq!(
            service.saved_sheets(other).await.unwrap()["sheets"],
            json!([])
        );
        assert_eq!(
            service.saved_sheets(owner).await.unwrap()["sheets"][0]["title"],
            "Practice"
        );
        let update = |answer: &str| SaveSheet {
            operation_id: Uuid::new_v4(),
            id: Some(id),
            revision: receipt["revision"].as_i64().unwrap(),
            document: doc(answer),
        };
        assert!(matches!(
            service.save_sheet(owner, update("changed")).await,
            Err(StorageError::Conflict)
        ));
        let mut checked = update("x² + C");
        checked.document.answers[0].1.review = Some(
            serde_json::from_value(
                json!({"correct":false,"correction":"x²/2 + C","explanation":"Divide by two."}),
            )
            .unwrap(),
        );
        service.save_sheet(owner, checked).await.unwrap();
        assert!(matches!(
            service.save_sheet(owner, update("x² + C")).await,
            Err(StorageError::Conflict)
        ));
        let saved = service.open_sheet(owner, id).await.unwrap();
        assert_eq!(
            saved["document"]["answers"][0][1]["review"]["correct"],
            false
        );
    }
}

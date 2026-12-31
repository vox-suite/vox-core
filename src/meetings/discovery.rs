//! Account-scoped meeting discovery. Only allowed projections enter the derived index.
use super::*;
use crate::connections::{ConnectionService, meeting_access::MeetingAccess};
use std::time::Duration;
use tokio::sync::Semaphore;

pub struct Search;
impl ModuleFunction for Search {
    const MODULE: &'static str = super::MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        input_schema: "meetings.discovery.query.v1",
        purpose: "Find shared past meetings by topic, date, app or decision in English or Hinglish",
        ..read_descriptor("search_meetings", "Search meetings", "meetings.passages.v1")
    };
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    pub topic: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub from: Option<chrono::NaiveDate>,
    #[serde(default)]
    pub until: Option<chrono::NaiveDate>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Reference {
    pub meeting_id: Uuid,
    pub title: String,
    pub created_ms: i64,
    pub start_ms: Option<i64>,
    pub projection: String,
}

#[derive(Serialize, Debug)]
pub(crate) struct Hit {
    pub reference: Reference,
    pub text: String,
}

#[derive(Serialize)]
struct Passage {
    body: String,
    start_ms: Option<i64>,
}

fn passages(text: &str, tracks: &Value) -> Vec<Passage> {
    let mut turns = Vec::new();
    for track in tracks.as_array().into_iter().flatten() {
        let label = if track["source"] == "mic" {
            "Microphone"
        } else {
            "Computer audio"
        };
        for seg in track["segments"].as_array().into_iter().flatten() {
            if let Some(words) = seg["text"].as_str() {
                let label = seg["speaker"].as_str().unwrap_or(label);
                turns.push((
                    seg["start_ms"]
                        .as_i64()
                        .filter(|ms| (0..=7_200_000).contains(ms)),
                    format!("{label}: {words}"),
                ));
            }
        }
    }
    turns.sort_by_key(|(ms, _)| *ms);
    if turns.is_empty() {
        turns.push((None, text.to_owned()))
    }
    let mut out = Vec::new();
    let mut current = Passage {
        body: String::new(),
        start_ms: None,
    };
    for (start, words) in turns {
        let mut rest = words.trim();
        while !rest.is_empty() {
            if current.body.is_empty() {
                current.start_ms = start;
            }
            let n = rest.floor_char_boundary(rest.len().min(1500));
            if !current.body.is_empty() && current.body.len() + n + 1 > 1500 {
                out.push(current);
                current = Passage {
                    body: String::new(),
                    start_ms: start,
                };
            }
            if !current.body.is_empty() {
                current.body.push('\n')
            }
            current.body.push_str(&rest[..n]);
            rest = &rest[n..];
        }
    }
    // Empty projections still support title and date lookups.
    out.push(current);
    out
}

const INDEX: &str = "vox_storage.meeting_passages";
impl Meetings<'_> {
    async fn refresh_index(
        &self,
        tenant: Uuid,
        scope: &ScopedStorage,
        access: MeetingAccess,
    ) -> Result<()> {
        let (tx, table) = scope.read_resource(RESOURCE).await?;
        let instance = scope.instance_id();
        tx.query_one(stmt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            [format!("meeting-index:{tenant}").into()],
        ))
        .await
        .map_err(backend)?;
        tx.execute(stmt(format!("DELETE FROM {INDEX} p WHERE tenant_id=$1 AND instance_id=$2 AND
            ((projection='summary' AND NOT $3) OR (projection='transcript' AND NOT $4) OR NOT EXISTS
            (SELECT 1 FROM {table} r WHERE r.tenant_id=p.tenant_id AND r.instance_id=p.instance_id AND r.deleted_at IS NULL
             AND r.provider_key=p.meeting_id::text AND (r.f_listing::jsonb->>'revision')::bigint=p.revision AND r.f_listing::jsonb->>'title'=p.title))"),
            [tenant.into(),instance.into(),access.summary.into(),access.transcript.into()])).await.map_err(backend)?;
        for (projection, allowed) in [
            ("summary", access.summary),
            ("transcript", access.transcript),
        ] {
            if !allowed {
                continue;
            }
            let fields = if projection == "summary" {
                "f_summary AS body, 'null'::jsonb AS tracks"
            } else {
                "f_transcript AS body, coalesce(f_snapshot::jsonb->'tracks','null'::jsonb) AS tracks"
            };
            let rows=tx.query_all(stmt(format!("SELECT f_listing,coalesce(f_snapshot::jsonb->>'title','') AS original_title,{fields} FROM {table} r
                WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL AND NOT EXISTS
                (SELECT 1 FROM {INDEX} p WHERE p.tenant_id=r.tenant_id AND p.instance_id=r.instance_id
                AND p.meeting_id::text=r.provider_key AND p.projection=$3 AND part=0)"),
                [tenant.into(),instance.into(),projection.into()])).await.map_err(backend)?;
            for row in rows {
                let listing: Listing = serde_json::from_str(&column::<String>(&row, "f_listing")?)
                    .map_err(|_| StorageError::Backend)?;
                let original: String = column(&row, "original_title")?;
                let source = original
                    .split(':')
                    .next()
                    .unwrap_or_default()
                    .to_lowercase();
                let chunks = passages(&column::<String>(&row, "body")?, &column(&row, "tracks")?);
                tx.execute(stmt(format!("INSERT INTO {INDEX}(tenant_id,instance_id,meeting_id,revision,title,created_at,projection,part,start_ms,body,source_app)
                  SELECT $1,$2,$3,$4,$5,to_timestamp($6::bigint/1000.0),$7,n-1,(item->>'start_ms')::bigint,item->>'body',$9
                  FROM jsonb_array_elements($8::jsonb) WITH ORDINALITY AS x(item,n)"),
                  [tenant.into(),instance.into(),listing.id.into(),listing.revision.into(),listing.title.into(),listing.created_ms.into(),projection.into(),json!(chunks).into(),source.into()])).await.map_err(backend)?;
            }
        }
        tx.commit().await.map_err(backend)
    }
}

const MODEL: &str = "models/gemini-embedding-2";
static SLOTS: Semaphore = Semaphore::const_new(3);

async fn embed(client: &reqwest::Client, key: &str, texts: Vec<String>) -> Option<Vec<String>> {
    let _slot = SLOTS.try_acquire().ok()?;
    let requests: Vec<_> = texts
        .iter()
        .map(|t| json!({"model":MODEL,"content":{"parts":[{"text":t}]},"outputDimensionality":768}))
        .collect();
    let data: Value = client
        .post(format!(
            "https://generativelanguage.googleapis.com/v1beta/{MODEL}:batchEmbedContents"
        ))
        .header("x-goog-api-key", key)
        .timeout(Duration::from_secs(12))
        .json(&json!({"requests":requests}))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    let vectors = data["embeddings"].as_array()?;
    if vectors.len() != texts.len() {
        return None;
    }
    vectors
        .iter()
        .map(|v| {
            let values = v["values"].as_array()?;
            (values.len() == 768 && values.iter().all(Value::is_number))
                .then(|| v["values"].to_string())
        })
        .collect()
}

fn keywords(topic: &str) -> String {
    topic
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .take(24)
        .collect::<Vec<_>>()
        .join(" | ")
}

const FILTERS:&str="p.tenant_id=$1 AND p.instance_id=$2 AND ((p.projection='summary' AND $3) OR (p.projection='transcript' AND $4))
          AND ($5='' OR strpos(p.source_app,$5)>0 OR
          ($5='google meet' AND (p.source_app LIKE 'chrome%' OR p.source_app LIKE 'google meet%')))
          AND ($6::date IS NULL OR p.created_at >= ($6::date::timestamp AT TIME ZONE $8))
          AND ($7::date IS NULL OR p.created_at < ($7::date::timestamp AT TIME ZONE $8))";
fn embedding_key() -> Option<String> {
    ["VOX_MEETINGS_GEMINI_API_KEY", "GEMINI_API_KEY"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
}

// No open database transaction while waiting for Gemini.
async fn embed_batch(
    scope: &ScopedStorage,
    client: &reqwest::Client,
    key: &str,
    params: &[sea_orm::Value],
    question: Option<&str>,
) -> Result<(Option<String>, bool)> {
    let filters = FILTERS;
    let tenant = scope.tenant;
    let instance = scope.instance_id();
    let (tx, table) = scope.read_resource(RESOURCE).await?;
    let rows=tx.query_all(stmt(format!("SELECT meeting_id,projection,revision,part,title,body FROM {INDEX} p WHERE {filters}
               AND EXISTS(SELECT 1 FROM {table} r WHERE r.tenant_id=p.tenant_id AND r.instance_id=p.instance_id AND r.provider_key=p.meeting_id::text
                 AND r.deleted_at IS NULL AND (r.f_listing::jsonb->>'revision')::bigint=p.revision AND r.f_listing::jsonb->>'title'=p.title)
               AND embedding IS NULL AND body<>'' ORDER BY (words @@ to_tsquery('simple',nullif($9,''))) DESC, part, created_at DESC LIMIT 32"),params.to_vec())).await.map_err(backend)?;
    tx.commit().await.map_err(backend)?;
    let mut inputs = question
        .map(|topic| vec![format!("task: search result | query: {topic}")])
        .unwrap_or_default();
    if rows.is_empty() && question.is_none() {
        return Ok((None, false));
    }
    for row in &rows {
        inputs.push(format!(
            "title: {} | text: {}",
            column::<String>(row, "title")?,
            column::<String>(row, "body")?
        ));
    }
    if let Some(vectors) = embed(client, key, inputs).await {
        let mut vectors = vectors.into_iter();
        let vector = question.and_then(|_| vectors.next());
        if rows.is_empty() {
            return Ok((vector, false));
        }
        let (tx, _) = scope.read_resource(RESOURCE).await?;
        let mut updates = vec![];
        for (row, value) in rows.iter().zip(vectors) {
            updates.push(json!({"id":column::<Uuid>(row,"meeting_id")?,"revision":column::<i64>(row,"revision")?,
                    "projection":column::<String>(row,"projection")?,"part":column::<i32>(row,"part")?,"title":column::<String>(row,"title")?,"v":value}));
        }
        tx.execute(stmt(format!("UPDATE {INDEX} p SET embedding=u.v::extensions.vector FROM jsonb_to_recordset($3) AS u(id uuid,revision bigint,projection text,part integer,title text,v text)
                    WHERE p.tenant_id=$1 AND p.instance_id=$2 AND p.meeting_id=u.id AND p.revision=u.revision AND p.title=u.title AND p.projection=u.projection AND p.part=u.part"),
                    [tenant.into(),instance.into(),json!(updates).into()])).await.map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        return Ok((vector, rows.len() == 32));
    }
    Ok((None, false))
}

fn backfill(scope: ScopedStorage, client: reqwest::Client, key: String, access: MeetingAccess) {
    tokio::spawn(async move {
        let params = vec![
            scope.tenant.into(),
            scope.instance_id().into(),
            access.summary.into(),
            access.transcript.into(),
            "".into(),
            Option::<chrono::NaiveDate>::None.into(),
            Option::<chrono::NaiveDate>::None.into(),
            "UTC".into(),
            "".into(),
        ];
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if !matches!(
                embed_batch(&scope, &client, &key, &params, None).await,
                Ok((_, true))
            ) {
                break;
            }
        }
    });
}

impl ConnectionService {
    pub fn schedule_meeting_index(self: &std::sync::Arc<Self>, tenant: Uuid) {
        let Some(key) = embedding_key() else { return };
        let service = self.clone();
        tokio::spawn(async move {
            let Ok(access) = service.meeting_access(tenant).await else {
                return;
            };
            if !access.summary && !access.transcript {
                return;
            }
            let meetings = service.meetings();
            let Ok(scope) = meetings.scope(tenant).await else {
                return;
            };
            if meetings
                .refresh_index(tenant, &scope, access)
                .await
                .is_err()
            {
                return;
            }
            if let Ok(client) = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
            {
                backfill(scope, client, key, access);
            }
        });
    }
}

impl Search {
    pub(crate) async fn run(
        &self,
        service: &ConnectionService,
        tenant: Uuid,
        q: &Query,
        zone: &str,
        client: &reqwest::Client,
    ) -> crate::connections::Result<Vec<Hit>> {
        let access = service.meeting_access(tenant).await?;
        if !access.summary && !access.transcript {
            return Err(StorageError::Denied.into());
        }
        if q.topic.len() > 400
            || q.source.as_ref().is_some_and(|s| s.len() > 60)
            || matches!((q.from,q.until),(Some(a),Some(b)) if a>=b)
        {
            return Err(StorageError::Invalid("invalid meeting filters".into()).into());
        }
        let meetings = service.meetings();
        let scope = meetings.scope(tenant).await?;

        let instance = scope.instance_id();
        let topic = keywords(&q.topic);
        let source = q.source.as_deref().unwrap_or("").trim().to_lowercase();
        let source = match source.as_str() {
            "gmeet" | "meet" => "google meet",
            other => other,
        };
        let params = vec![
            tenant.into(),
            instance.into(),
            access.summary.into(),
            access.transcript.into(),
            source.to_owned().into(),
            q.from.into(),
            q.until.into(),
            zone.to_owned().into(),
            topic.clone().into(),
        ];
        // Read the current index without taking the per-tenant writer lock. A missing
        // first passage means a capture, rename or access change still needs indexing.
        let filters = FILTERS;
        let (tx, table) = scope.read_resource(RESOURCE).await?;
        let mut lookup = params[..8].to_vec();
        lookup.push(q.topic.trim().to_owned().into());
        let quick=tx.query_all(stmt(format!(r#"
          WITH missing AS (
            SELECT 1 FROM {table} r
            CROSS JOIN (VALUES ('summary',$3::boolean),('transcript',$4::boolean)) v(kind,allowed)
            WHERE r.tenant_id=$1 AND r.instance_id=$2 AND r.deleted_at IS NULL AND v.allowed
              AND NOT EXISTS (SELECT 1 FROM {INDEX} p WHERE p.tenant_id=r.tenant_id
                AND p.instance_id=r.instance_id AND p.meeting_id::text=r.provider_key
                AND p.projection=v.kind AND p.part=0 AND p.revision=(r.f_listing::jsonb->>'revision')::bigint
                AND p.title=r.f_listing::jsonb->>'title') LIMIT 1
          ), candidates AS (
            SELECT p.meeting_id,p.title,p.created_at,p.start_ms,p.projection,p.body,p.part
            FROM {INDEX} p JOIN {table} r ON r.tenant_id=p.tenant_id AND r.instance_id=p.instance_id
              AND r.provider_key=p.meeting_id::text AND r.deleted_at IS NULL
              AND (r.f_listing::jsonb->>'revision')::bigint=p.revision AND r.f_listing::jsonb->>'title'=p.title
            WHERE {filters} AND (($9='' AND p.part=0) OR
              ($9<>'' AND p.part<3 AND (lower(p.title)=lower($9)
              OR lower(regexp_replace(p.title,'^[^:]+:[[:space:]]*',''))=lower($9))))
            ORDER BY p.part,p.created_at DESC,p.meeting_id,p.projection LIMIT 18
          )
          SELECT EXISTS(SELECT FROM missing) AS stale,c.* FROM (SELECT 1) dummy LEFT JOIN candidates c ON true
          ORDER BY c.part,c.created_at DESC,c.meeting_id,c.projection"#),lookup)).await.map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        let stale = column::<bool>(&quick[0], "stale")?;
        let matched = column::<Option<Uuid>>(&quick[0], "meeting_id")?.is_some();
        if !stale && (matched || q.topic.trim().is_empty()) {
            return Self::checked_hits(service, tenant, access, if matched { &quick } else { &[] })
                .await;
        }
        if stale {
            meetings.refresh_index(tenant, &scope, access).await?;
        }
        let vector = if !topic.is_empty()
            && let Some(key) = embedding_key()
        {
            if !stale {
                embed(
                    client,
                    &key,
                    vec![format!("task: search result | query: {}", q.topic)],
                )
                .await
                .and_then(|vs| vs.into_iter().next())
            } else {
                let (vector, more) =
                    embed_batch(&scope, client, &key, &params, Some(&q.topic)).await?;
                if more {
                    backfill(scope.clone(), client.clone(), key, access);
                }
                vector
            }
        } else {
            None
        };
        let (tx, table) = scope.read_resource(RESOURCE).await?;
        let mut args = params;
        args.push(vector.into());
        let rows=tx.query_all(stmt(format!("WITH ranked AS (
            SELECT p.*, CASE WHEN $9='' THEN 0 ELSE ts_rank_cd(words,to_tsquery('simple',$9)) END AS lexical,
            1-(embedding OPERATOR(extensions.<=>) $10::text::extensions.vector) AS similarity
            FROM {INDEX} p JOIN {table} r ON r.tenant_id=p.tenant_id AND r.instance_id=p.instance_id AND r.provider_key=p.meeting_id::text
            AND r.deleted_at IS NULL AND (r.f_listing::jsonb->>'revision')::bigint=p.revision AND r.f_listing::jsonb->>'title'=p.title
            WHERE {filters} AND ($9<>'' OR part=0)),
            scored AS (SELECT *,coalesce(similarity,0)+least(lexical,1)*0.45 AS score FROM ranked
               WHERE $9='' OR lexical>0 OR similarity>=0.62),
            hits AS (SELECT *,row_number() OVER(PARTITION BY meeting_id ORDER BY score DESC,projection,part) AS rn FROM scored)
            SELECT meeting_id,title,created_at,start_ms,projection,body FROM hits WHERE rn<=3 ORDER BY rn,score DESC,created_at DESC LIMIT 18"),args)).await.map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        Self::checked_hits(service, tenant, access, &rows).await
    }

    async fn checked_hits(
        service: &ConnectionService,
        tenant: Uuid,
        access: MeetingAccess,
        rows: &[sea_orm::QueryResult],
    ) -> crate::connections::Result<Vec<Hit>> {
        let current = service.meeting_access(tenant).await?;
        if (access.summary && !current.summary) || (access.transcript && !current.transcript) {
            return Err(StorageError::Denied.into());
        }
        rows.iter()
            .map(|row| {
                Ok(Hit {
                    reference: Reference {
                        meeting_id: column(row, "meeting_id")?,
                        title: column(row, "title")?,
                        created_ms: column::<DateTime<Utc>>(row, "created_at")?.timestamp_millis(),
                        start_ms: column(row, "start_ms")?,
                        projection: column(row, "projection")?,
                    },
                    text: column(row, "body")?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn passage_uses_corrected_speaker_but_preserves_quote_and_time() {
        let tracks = json!([{"source":"mic","segments":[{"start_ms":500,"speaker":"Priya","text":"hello"}]}]);
        let chunks = passages("", &tracks);
        assert_eq!(chunks[0].body, "Priya: hello");
        assert_eq!(chunks[0].start_ms, Some(500));
    }

    #[test]
    fn interleaves_sources_without_losing_hinglish_or_unicode_boundaries() {
        let long = "हिंदी ".repeat(180);
        let tracks = json!([{"source":"mic","segments":[{"start_ms":500,"text":"kal deploy karenge"}]},
          {"source":"system","segments":[{"start_ms":100,"text":"When?"},{"start_ms":1000,"text":long}]}]);
        let chunks = passages("ignored", &tracks);
        assert_eq!(chunks[0].start_ms, Some(100));
        assert!(
            chunks[0]
                .body
                .starts_with("Computer audio: When?\nMicrophone: kal deploy karenge")
        );
        assert!(chunks.iter().all(|c| c.body.len() <= 1500));
        assert_eq!(
            keywords("pricing & (API) ! billing"),
            "pricing | API | billing"
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated Supabase and an explicitly enabled synthetic Gemini test"]
    async fn bilingual_meeting_questions() {
        if std::env::var("VOX_DISCOVERY_SMOKE").as_deref() != Ok("1") {
            return;
        }
        use crate::{
            agent::{Agent, ConnectorTurn},
            connections::meeting_access::MeetingAccessUpdate,
            policy::Rule,
        };
        let storage = StorageHost::connect(
            &std::env::var("VOX_TEST_ADMIN_URL").unwrap(),
            &std::env::var("VOX_TEST_RUNTIME_URL").unwrap(),
        )
        .await
        .unwrap();
        Meetings::initialize(&storage).await.unwrap();
        crate::timeline::Timeline::initialize(&storage)
            .await
            .unwrap();
        let owner = Uuid::new_v4();
        storage
            .admin
            .execute(stmt(
                "INSERT INTO auth.users (id) VALUES ($1)",
                [owner.into()],
            ))
            .await
            .unwrap();
        let service =
            std::sync::Arc::new(ConnectionService::new(storage, &[3; 32], None, None).unwrap());
        let id = Uuid::new_v4();
        for (mid, title, words) in [
            (
                id,
                "Slack: Checkout",
                "The team agreed to repair the billing failure by Friday.",
            ),
            (
                Uuid::new_v4(),
                "Zoom: Travel",
                "Travel for the annual office event was booked for Tuesday.",
            ),
        ] {
            service.meetings().save(owner,Capture{meeting:json!({
            "id":mid,"title":title,"state":"captured","revision":1,"created_ms":1700000000000_i64,"updated_ms":1700000100000_i64,
            "mic_frames":480000,"system_frames":160000,"tracks":[{"source":"system","segments":[{"start_ms":2500,"text":words}]}]
            }),summary:"".into(),transcript:words.into()}).await.unwrap();
        }
        service
            .set_meeting_access(
                owner,
                MeetingAccessUpdate {
                    summary: Some(false),
                    transcript: Some(true),
                },
            )
            .await
            .unwrap();
        let lookup = Query {
            topic: "payment ka issue".into(),
            source: None,
            from: None,
            until: None,
        };
        let semantic = Search
            .run(
                &service,
                owner,
                &lookup,
                "Asia/Kolkata",
                &reqwest::Client::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            semantic.first().map(|hit| hit.reference.meeting_id),
            Some(id)
        );
        let agent = Agent::from_env().unwrap().unwrap();
        let spoken = agent
            .scoped_voice_reply(
                &Default::default(),
                &[],
                "Slack meeting mein payment ka issue kab tak fix karna tha?",
                Some((&service, owner)),
            )
            .await
            .unwrap();
        println!("Synthetic spoken answer: {spoken}");
        assert!(spoken.contains("Slack: Checkout"));
        for question in [
            "What deadline did we agree on in the Slack meeting for the billing fix?",
            "Last meeting mein payment ka issue kab tak fix karna tha?",
        ] {
            let turn = ConnectorTurn::new(&service, owner, None).await.unwrap();
            let reply = agent
                .chat(question, &Rule::agent_dispatch(), Some(&turn), |_| {})
                .await
                .unwrap();
            println!("Synthetic: {reply} {}", turn.references());
            assert_eq!(turn.references()[0]["meeting_id"], id.to_string());
            assert_eq!(turn.references()[0]["start_ms"], 2500);
            assert!(reply.to_lowercase().contains("friday"));
        }
    }
}

impl ConnectionService {
    pub async fn search_meeting_passages(
        &self,
        tenant: Uuid,
        args: Value,
        zone: &str,
    ) -> crate::connections::Result<Value> {
        let query = serde_json::from_value(args)
            .map_err(|_| StorageError::Invalid("invalid meeting query".into()))?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| StorageError::Backend)?;
        let hits = crate::modules::spec(MODULE)
            .ok_or(StorageError::NotFound)?
            .function::<Search>()?
            .run(self, tenant, &query, zone, &client)
            .await?;
        Ok(json!({"passages":hits}))
    }
}

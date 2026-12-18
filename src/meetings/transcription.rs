//! Recorded meeting speech recognition. Audio is streamed to the provider without storing it in Core.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Body, Client, Method, StatusCode, header};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;

pub mod gemini;
mod timed;
mod translation;
use translation::Translator;
use uuid::Uuid;

use vox_connections::{ConnectorFunction, FunctionOperation, ModelAccess, ModuleFunction};

pub struct TranscribeTrack;

impl ModuleFunction for TranscribeTrack {
    const MODULE: &'static str = super::MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "transcribe_track",
        label: "Transcribe meeting audio",
        icon: "audio-lines",
        purpose: "Convert a captured audio track into timed transcript segments",
        operation: FunctionOperation::Import,
        resource: None,
        input_schema: "meetings.audio.wav.v1",
        output_schema: "meetings.transcription.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}

pub struct TranslateTranscript;

impl ModuleFunction for TranslateTranscript {
    const MODULE: &'static str = super::MODULE;
    const FUNCTION: ConnectorFunction = ConnectorFunction {
        id: "translate_meeting_transcript",
        label: "Translate meeting transcript",
        icon: "languages",
        purpose: "Render Hindi in Latin script and other languages in English across a completed meeting",
        operation: FunctionOperation::Import,
        resource: None,
        input_schema: "meetings.transcription_tickets.v1",
        output_schema: "meetings.translated_tracks.v1",
        event_export: None,
        export_id: None,
        model_access: ModelAccess::None,
    };
}

pub const MAX_TRACK_BYTES: u64 = 16_000 * 2 * 7_200 + 44;
const TICKET_LIFETIME_HOURS: i64 = 72;

pub struct Transcriber {
    client: Client,
    endpoint: String,
    api_key: String,
    ticket_key: hmac::Key,
    uploads: tokio::sync::Semaphore,
    translator: Option<Translator>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Unknown transcription")]
    InvalidTicket,
    #[error("Too many recordings are uploading")]
    Busy,
    #[error("The transcription service is unavailable")]
    Provider,
    #[error("Expected one or two distinct transcription tickets")]
    InvalidTracks,
}

#[derive(Deserialize)]
struct Upload {
    upload_url: String,
}

#[derive(Deserialize)]
struct Job {
    id: Uuid,
    status: String,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct Sentences {
    sentences: Vec<Sentence>,
}

#[derive(Deserialize)]
struct Sentence {
    #[serde(rename(deserialize = "start"))]
    start_ms: u64,
    #[serde(rename(deserialize = "end"))]
    end_ms: u64,
    text: String,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Progress {
    Pending,
    Complete { segments: Vec<Segment> },
    Failed,
    Expired,
}

#[derive(Serialize, Deserialize)]
pub struct Segment {
    start_ms: u64,
    end_ms: u64,
    text: String,
}

impl Transcriber {
    pub fn new(api_key: String, key: &[u8; 32]) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(12))
                .timeout(Duration::from_secs(30))
                .build()?,
            endpoint: "https://api.assemblyai.com/v2".into(),
            api_key,
            ticket_key: hmac::Key::new(hmac::HMAC_SHA256, key),
            uploads: tokio::sync::Semaphore::new(8),
            translator: None,
        })
    }

    pub fn with_translation(mut self, gemini_key: String) -> Self {
        if !gemini_key.trim().is_empty() {
            self.translator = Some(Translator::new(self.client.clone(), gemini_key));
        }
        self
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.endpoint))
            .header(header::AUTHORIZATION, &self.api_key)
    }

    fn signature_message(tenant: Uuid, id: Uuid, expires: i64) -> String {
        format!("vox-meetings-assemblyai-v1:{tenant}:{id}:{expires}")
    }

    fn ticket(&self, tenant: Uuid, id: Uuid, expires: i64) -> String {
        let message = Self::signature_message(tenant, id, expires);
        let tag = hmac::sign(&self.ticket_key, message.as_bytes());
        format!("{id}.{expires}.{}", URL_SAFE_NO_PAD.encode(tag.as_ref()))
    }

    fn authorization(&self, tenant: Uuid, ticket: &str) -> Result<(Uuid, i64), Error> {
        if ticket.len() > 128 {
            return Err(Error::InvalidTicket);
        }
        let mut fields = ticket.splitn(3, '.');
        let id = fields
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or(Error::InvalidTicket)?;
        let expires = fields
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or(Error::InvalidTicket)?;
        let signature = URL_SAFE_NO_PAD
            .decode(fields.next().ok_or(Error::InvalidTicket)?)
            .map_err(|_| Error::InvalidTicket)?;
        let message = Self::signature_message(tenant, id, expires);
        hmac::verify(&self.ticket_key, message.as_bytes(), &signature)
            .map_err(|_| Error::InvalidTicket)?;
        Ok((id, expires))
    }

    pub async fn submit(&self, tenant: Uuid, length: u64, body: Body) -> Result<String, Error> {
        let _permit = self.uploads.try_acquire().map_err(|_| Error::Busy)?;
        let upload: Upload = self
            .request(Method::POST, "/upload")
            .header(header::CONTENT_LENGTH, length)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .timeout(Duration::from_secs(300))
            .body(body)
            .send()
            .await
            .map_err(|_| Error::Provider)?
            .error_for_status()
            .map_err(|_| Error::Provider)?
            .json()
            .await
            .map_err(|_| Error::Provider)?;
        let job: Job = self
            .request(Method::POST, "/transcript")
            .json(&json!({
                "audio_url": upload.upload_url,
                "speech_models": ["assemblyai-stt-3-7", "universal-2"],
                "language_detection": true,
            }))
            .send()
            .await
            .map_err(|_| Error::Provider)?
            .error_for_status()
            .map_err(|_| Error::Provider)?
            .json()
            .await
            .map_err(|_| Error::Provider)?;
        let expires =
            (chrono::Utc::now() + chrono::Duration::hours(TICKET_LIFETIME_HOURS)).timestamp();
        Ok(self.ticket(tenant, job.id, expires))
    }

    pub async fn progress(&self, tenant: Uuid, ticket: &str) -> Result<Progress, Error> {
        let (id, expires) = self.authorization(tenant, ticket)?;
        if chrono::Utc::now().timestamp() > expires {
            let _ = self.remove(tenant, ticket).await;
            return Ok(Progress::Expired);
        }
        let path = format!("/transcript/{id}");
        let response = self
            .request(Method::GET, &path)
            .send()
            .await
            .map_err(|_| Error::Provider)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Progress::Expired);
        }
        let job: Job = response
            .error_for_status()
            .map_err(|_| Error::Provider)?
            .json()
            .await
            .map_err(|_| Error::Provider)?;
        match job.status.as_str() {
            "queued" | "processing" => Ok(Progress::Pending),
            "error" => Ok(Progress::Failed),
            "completed" if job.text.as_deref().unwrap_or_default().trim().is_empty() => {
                Ok(Progress::Complete { segments: vec![] })
            }
            "completed" => {
                let result: Sentences = self
                    .request(Method::GET, &format!("{path}/sentences"))
                    .send()
                    .await
                    .map_err(|_| Error::Provider)?
                    .error_for_status()
                    .map_err(|_| Error::Provider)?
                    .json()
                    .await
                    .map_err(|_| Error::Provider)?;
                let segments = result
                    .sentences
                    .into_iter()
                    .filter(|sentence| !sentence.text.trim().is_empty())
                    .map(|sentence| Segment {
                        start_ms: sentence.start_ms,
                        end_ms: sentence.end_ms,
                        text: sentence.text,
                    })
                    .collect();
                Ok(Progress::Complete { segments })
            }
            _ => Err(Error::Provider),
        }
    }

    pub async fn translate(
        &self,
        tenant: Uuid,
        tickets: &[String],
    ) -> Result<Option<Vec<Vec<Segment>>>, Error> {
        if !(1..=2).contains(&tickets.len()) {
            return Err(Error::InvalidTracks);
        }
        let ids = tickets
            .iter()
            .map(|ticket| self.authorization(tenant, ticket))
            .collect::<Result<Vec<_>, _>>()?;
        if ids.len() == 2 && ids[0].0 == ids[1].0 {
            return Err(Error::InvalidTracks);
        }
        let Some(translator) = &self.translator else {
            return Ok(None);
        };
        let mut tracks = Vec::with_capacity(tickets.len());
        for ticket in tickets {
            let Progress::Complete { segments } = self.progress(tenant, ticket).await? else {
                return Err(Error::Provider);
            };
            tracks.push(segments);
        }
        Ok(Some(translator.translate(tracks).await))
    }

    pub async fn remove(&self, tenant: Uuid, ticket: &str) -> Result<(), Error> {
        let (id, _) = self.authorization(tenant, ticket)?;
        let response = self
            .request(Method::DELETE, &format!("/transcript/{id}"))
            .send()
            .await
            .map_err(|_| Error::Provider)?;
        if response.status().is_success() || response.status() == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(Error::Provider)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn streams_a_track_and_returns_only_timed_text() {
        use axum::{
            Json, Router,
            body::Bytes,
            extract::Path,
            routing::{get, post},
        };

        let id = Uuid::new_v4();
        let app = Router::new()
            .route(
                "/upload",
                post(|headers: axum::http::HeaderMap, body: Bytes| async move {
                    assert_eq!(headers[header::AUTHORIZATION], "fixture");
                    assert_eq!(headers[header::CONTENT_LENGTH], "4");
                    assert_eq!(body.as_ref(), b"wave");
                    Json(json!({"upload_url":"https://cdn.assemblyai.com/upload/fixture"}))
                }),
            )
            .route(
                "/transcript",
                post(move |Json(body): Json<serde_json::Value>| async move {
                    assert_eq!(
                        body["speech_models"],
                        json!(["assemblyai-stt-3-7", "universal-2"])
                    );
                    assert_eq!(body["language_detection"], true);
                    Json(json!({"id":id,"status":"queued"}))
                }),
            )
            .route(
                "/transcript/{id}",
                get(|Path(id): Path<Uuid>| async move {
                    Json(json!({"id":id,"status":"completed","text":"नमस्ते, hello."}))
                })
                .delete(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/transcript/{id}/sentences",
                get(|| async {
                    Json(json!({"sentences":[{"start":400,"end":1250,"text":"नमस्ते, hello."}]}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = Transcriber::new("fixture".into(), &[7; 32]).unwrap();
        provider.endpoint = url;
        let tenant = Uuid::new_v4();
        let ticket = provider
            .submit(
                tenant,
                4,
                Body::wrap_stream(futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(Bytes::from_static(b"wave"))
                })),
            )
            .await
            .unwrap();
        let progress = provider.progress(tenant, &ticket).await.unwrap();
        assert_eq!(
            serde_json::to_value(progress).unwrap(),
            json!({
                "status": "complete",
                "segments": [{"start_ms":400,"end_ms":1250,"text":"नमस्ते, hello."}]
            })
        );
        assert!(provider.progress(Uuid::new_v4(), &ticket).await.is_err());
        provider.remove(tenant, &ticket).await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn combines_both_tracks_for_hinglish_and_translation_without_changing_timing() {
        use axum::{
            Json, Router,
            extract::Path,
            routing::{get, post},
        };
        let mic = Uuid::new_v4();
        let system = Uuid::new_v4();
        let app = Router::new()
            .route("/transcript/{id}", get(|Path(id): Path<Uuid>| async move {
                Json(json!({"id":id,"status":"completed","text":"fixture"}))
            }))
            .route("/transcript/{id}/sentences", get(move |Path(id): Path<Uuid>| async move {
                if id == mic {
                    Json(json!({"sentences":[
                        {"start":900,"end":1250,"text":"API-v2: कल तक ready होगा।"},
                        {"start":1800,"end":2100,"text":"Already Hinglish: kal tak. NEXT"}
                    ]}))
                } else {
                    Json(json!({"sentences":[{"start":400,"end":650,"text":"Merci pour votre aide, Alex!"}]}))
                }
            }))
            .route("/gemini-3.1-flash-lite:generateContent", post(|headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>| async move {
                assert_eq!(headers["x-goog-api-key"], "gemini-fixture");
                let transcript: serde_json::Value = serde_json::from_str(body["contents"][0]["parts"][0]["text"].as_str().unwrap()).unwrap();
                if transcript[1]["text"] == "API-v2: kal तक ready hoga।" {
                    assert_eq!(transcript[0]["text"], "Thank you for your help, Alex!");
                    assert_eq!(transcript[2]["text"], "Already Hinglish: kal tak. NEXT");
                    return Json(json!({"candidates":[{"finishReason":"STOP","content":{"parts":[
                        {"text":json!([
                            {"turn":1,"original":"तक","occurrence":0,"replacement":"tak","mode":"hinglish"},
                            {"turn":2,"original":"NEXT","occurrence":0,"replacement":"next up","mode":"english"}
                        ]).to_string()}
                    ]}}]}));
                }
                assert_eq!(transcript, json!([
                    {"id":0,"text":"Merci pour votre aide, Alex!"},
                    {"id":1,"text":"API-v2: कल तक ready होगा।"},
                    {"id":2,"text":"Already Hinglish: kal tak. NEXT"}
                ]));
                Json(json!({"candidates":[{"finishReason":"STOP","content":{"parts":[
                    {"text":json!([
                        {"turn":1,"original":"होगा","occurrence":0,"replacement":"hoga","mode":"hinglish"},
                        {"turn":0,"original":"Merci pour votre aide","occurrence":0,"replacement":"Thank you for your help","mode":"english"},
                        {"turn":1,"original":"कल","occurrence":0,"replacement":"kal","mode":"hinglish"},
                        {"turn":2,"original":"NEXT","occurrence":0,"replacement":"next up","mode":"hinglish"},
                        {"turn":0,"original":"Alex","occurrence":1,"replacement":"Al","mode":"english"}
                    ]).to_string()}
                ]}}]}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = Transcriber::new("assembly-fixture".into(), &[7; 32]).unwrap();
        provider.endpoint = url.clone();
        let mut translator = Translator::new(provider.client.clone(), "gemini-fixture".into());
        translator.endpoint = url;
        provider.translator = Some(translator);
        let tenant = Uuid::new_v4();
        let expires = chrono::Utc::now().timestamp() + 600;
        let tickets = [
            provider.ticket(tenant, mic, expires),
            provider.ticket(tenant, system, expires),
        ];
        assert!(provider.translate(Uuid::new_v4(), &tickets).await.is_err());
        let converted = provider.translate(tenant, &tickets).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(converted).unwrap(),
            json!([
                [
                    {"start_ms":900,"end_ms":1250,"text":"API-v2: kal tak ready hoga।"},
                    {"start_ms":1800,"end_ms":2100,"text":"Already Hinglish: kal tak. NEXT"}
                ],
                [{"start_ms":400,"end_ms":650,"text":"Thank you for your help, Alex!"}]
            ])
        );
        server.abort();
    }

    #[test]
    fn transcription_tickets_are_bound_to_the_owner_and_provider_job() {
        let provider = Transcriber::new("fixture".into(), &[7; 32]).unwrap();
        let (owner, another_user, id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let ticket = provider.ticket(owner, id, 1);
        assert_eq!(provider.authorization(owner, &ticket).unwrap(), (id, 1));
        assert!(provider.authorization(another_user, &ticket).is_err());
        assert!(
            provider
                .authorization(owner, &ticket.replace(".1.", ".2."))
                .is_err()
        );
    }
}

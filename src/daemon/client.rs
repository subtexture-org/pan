//! The model client: how pand calls a model server. Captions go as an
//! OpenAI chat-completions request to any server that speaks it; the
//! perception routes (embed, pose, segment, depth) are multipart with an
//! `image` file field. Pan knows nothing about what stands behind an
//! address.
//!
//! Outcomes are three-valued: a real result, a TERMINAL refusal (422 —
//! these bytes will never caption; stop asking), or a TRANSIENT failure
//! (4xx/5xx refusal, unreachable, timeout — ask again later). "200" is
//! never read as "worked" — the fields are: a pose answer without a
//! `keypoints` field is a failure, and `keypoints: []` is nobody found.

use anyhow::{anyhow, Context, Result};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use std::time::{Duration, Instant};

pub use super::calllog::{CallMeta, Meter};
pub use super::config::Target;

pub const CALL_TIMEOUT: Duration = Duration::from_secs(900);

/// Marks a refusal of pand itself (401, 403), so the stage holds.
pub const CALLER_REFUSED: &str = "caller refused";

/// Marks a call that never reached the server: the connection itself could
/// not be made. Only this means the server is down. A call that connected
/// and then failed (cut off mid-upload, or out of time) is about that one
/// call, and the stage's other calls go on.
pub const CANNOT_CONNECT: &str = "cannot connect";

/// The message for a request that got no answer, marked when it never
/// connected.
fn no_answer(url: &str, e: &reqwest::Error) -> String {
    if e.is_connect() {
        format!("{url}: {CANNOT_CONNECT}: {e}")
    } else {
        format!("{url}: {e}")
    }
}

#[derive(Debug)]
pub enum CallError {
    /// Retry later: the server is down, full, or timed out.
    Transient(String),
    /// The server refused the request itself (a 4xx), or pand could not
    /// build it. Waits the ordinary backoff and is asked again; it is never
    /// held for good.
    Terminal(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Transient(m) => write!(f, "transient: {m}"),
            CallError::Terminal(m) => write!(f, "terminal: {m}"),
        }
    }
}

impl std::error::Error for CallError {}

/// `POST /percept/embed`: the image's vector, and the caption fields when the node returns them.
#[derive(Debug, Clone, Deserialize)]
pub struct SeeEmbed {
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub vector: Vec<f32>,
    #[serde(default)]
    pub dim: usize,
    #[serde(rename = "sceneObjects", default)]
    pub scene_objects: Vec<String>,
    /// Everything else the server sent (scene* tags, model-keyed caption copy).
    /// Kept, not dropped — nothing is written from it until the vocabulary
    /// for it is declared.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Captions: image + prompt → `text`, and the
/// `model` / `provider` that answered. Unknown fields are kept, never dropped.
#[derive(Debug, Clone, Deserialize)]
pub struct Vlm {
    pub text: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    /// `choices[0].finish_reason` and `usage.*` as the server reported
    /// them; None when absent. Carried so a parse failure can say whether
    /// the answer was cut off (`length`) or complete (`stop`).
    #[serde(default)]
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// `POST /percept/pose`: one skeleton per detected person, 133 COCO-WholeBody
/// keypoints each as `[x, y, confidence]`, plus the drawn skeleton as PNG.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct SeePose {
    #[serde(default)]
    pub keypoints: Vec<Vec<[f32; 3]>>,
    #[serde(rename = "skeleton_png_b64", default)]
    pub skeleton_png_b64: Option<String>,
}

/// One `/segment` region.
#[derive(Debug, Clone, Deserialize)]
pub struct Region {
    pub prompt: String,
    #[serde(default)]
    pub score: f32,
    #[serde(default)]
    pub bbox: Vec<i64>,
    #[serde(default)]
    pub polygon: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct SegmentResponse {
    #[serde(default)]
    regions: Vec<Region>,
}

#[derive(Clone)]
pub struct ModelClient {
    client: reqwest::Client,
    /// pand's own token, sent to model servers on this machine that have
    /// no `auth` of their own in the config.
    token: std::sync::Arc<super::service_token::ServiceToken>,
}

impl ModelClient {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(CALL_TIMEOUT)
                .build()
                .expect("reqwest client"),
            token: std::sync::Arc::new(super::service_token::ServiceToken::pand()),
        }
    }

    fn image_part(bytes: &[u8], media_type: &str) -> Result<Part> {
        let ext = match media_type {
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "png",
        };
        Part::bytes(bytes.to_vec())
            .file_name(format!("image.{ext}"))
            .mime_str(media_type)
            .map_err(|e| anyhow!("multipart mime: {e}"))
    }

    /// The request, with the endpoint's own `auth` if the config gives one,
    /// else pand's service token for a server on this machine. Also, when
    /// the service token was used, what was sent (`Some(None)`: the mint
    /// failed), so a 401 can let it go.
    async fn request(&self, t: &Target) -> (reqwest::RequestBuilder, Option<Option<String>>) {
        let mut req = self.client.post(&t.url);
        if let Some(a) = &t.auth {
            return (req.header(reqwest::header::AUTHORIZATION, a), None);
        }
        if !super::service_token::on_this_machine(&t.url) {
            return (req, None);
        }
        // Minting runs git-lex, so it stays off the async threads.
        let token = self.token.clone();
        let tok = tokio::task::spawn_blocking(move || token.get()).await.ok().flatten();
        if let Some(tok) = &tok {
            req = req.bearer_auth(tok);
        }
        (req, Some(tok))
    }

    /// A 401 on a call that used pand's service token, or went without one
    /// because the mint failed: mint again next time. A grant made after
    /// pand started is picked up on the next call, not ten minutes later.
    fn note_refusal(&self, sent: Option<Option<&str>>, r: &std::result::Result<serde_json::Value, CallError>) {
        if let (Some(tok), Err(CallError::Transient(m))) = (sent, r) {
            if m.contains(&format!("401 Unauthorized {CALLER_REFUSED}")) {
                self.token.refused(tok);
            }
        }
    }

    /// `request_bytes` is the payload size the caller knows (image + text);
    /// the multipart framing is not counted. Every path out of here — an
    /// answer, a bad status, or no answer at all — leaves the measurement in
    /// `meter` for the call log.
    async fn post(
        &self,
        t: &Target,
        form: Form,
        request_bytes: u64,
        meter: &Meter,
    ) -> std::result::Result<serde_json::Value, CallError> {
        let url = &t.url;
        let start = Instant::now();
        let (req, sent) = self.request(t).await;
        let resp = req.multipart(form).send().await.map_err(|e| {
            meter.set(CallMeta {
                url: url.clone(),
                status: None,
                latency_ms: ms(start),
                request_bytes,
                response_bytes: 0,
                ..Default::default()
            });
            CallError::Transient(no_answer(url, &e))
        })?;
        let r = self.finish(url, resp, start, request_bytes, meter).await;
        self.note_refusal(sent.as_ref().map(|t| t.as_deref()), &r);
        r
    }

    /// `POST` a JSON body. Used where the server forwards Pan's bytes to a
    /// provider untouched and hands back the provider's own status + body.
    async fn post_json(
        &self,
        t: &Target,
        body: &serde_json::Value,
        meter: &Meter,
    ) -> std::result::Result<serde_json::Value, CallError> {
        let url = &t.url;
        let request_bytes = serde_json::to_vec(body)
            .map(|v| v.len() as u64)
            .unwrap_or(0);
        let start = Instant::now();
        let (req, sent) = self.request(t).await;
        let resp = req.json(body).send().await.map_err(|e| {
            meter.set(CallMeta {
                url: url.clone(),
                status: None,
                latency_ms: ms(start),
                request_bytes,
                response_bytes: 0,
                ..Default::default()
            });
            CallError::Transient(no_answer(url, &e))
        })?;
        let r = self.finish(url, resp, start, request_bytes, meter).await;
        self.note_refusal(sent.as_ref().map(|t| t.as_deref()), &r);
        r
    }

    async fn finish(
        &self,
        url: &str,
        resp: reqwest::Response,
        start: Instant,
        request_bytes: u64,
        meter: &Meter,
    ) -> std::result::Result<serde_json::Value, CallError> {
        let status = resp.status();
        let retry_after_secs = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let body = match resp.text().await {
            Ok(b) => b,
            Err(e) => {
                meter.set(CallMeta {
                    url: url.to_string(),
                    status: Some(status.as_u16()),
                    latency_ms: ms(start),
                    request_bytes,
                    response_bytes: 0,
                    ..Default::default()
                });
                return Err(CallError::Transient(format!("{url}: read body: {e}")));
            }
        };
        meter.set(CallMeta {
            url: url.to_string(),
            status: Some(status.as_u16()),
            latency_ms: ms(start),
            request_bytes,
            response_bytes: body.len() as u64,
            retry_after_secs,
            ..Default::default()
        });
        if status.as_u16() == 422 {
            return Err(CallError::Terminal(format!(
                "{url}: {}",
                body.chars().take(300).collect::<String>()
            )));
        }
        // The server is up and will not take the request now (429, 503): the
        // image is asked for again on a later pass. Pan reads nothing more
        // into it: send; if refused, send again later.
        if status.as_u16() == 429 || status.as_u16() == 503 {
            let short = body.chars().take(300).collect::<String>();
            return Err(CallError::Transient(format!("{url}: {status}: {short}")));
        }
        if status.as_u16() == 401 || status.as_u16() == 403 {
            // The server will not take calls from pand at all: a fact about
            // the caller, not the image. The stage holds, and every image
            // after this one stays where it is until the server lets pand in.
            return Err(CallError::Transient(format!(
                "{url}: {status} {CALLER_REFUSED}: {}",
                body.chars().take(300).collect::<String>()
            )));
        }
        if status.as_u16() == 402 {
            // The provider's account is out of credit. A fact about the
            // account, not the image: nothing about this image will change,
            // and nothing about the next one either. The stage holds.
            return Err(CallError::Transient(format!(
                "{url}: 402 quota exceeded (add credits): {}",
                body.chars().take(300).collect::<String>()
            )));
        }
        if status.is_server_error() || status.as_u16() == 429 {
            return Err(CallError::Transient(format!(
                "{url}: {status}: {}",
                body.chars().take(300).collect::<String>()
            )));
        }
        if !status.is_success() {
            return Err(CallError::Terminal(format!(
                "{url}: {status}: {}",
                body.chars().take(300).collect::<String>()
            )));
        }
        serde_json::from_str(&body)
            .map_err(|e| CallError::Transient(format!("{url}: response not JSON: {e}")))
    }

    /// `/percept/embed` on the server (:7406): the image as a file part and the
    /// text to embed WITH it as the `text` string part; ONE joint vector of
    /// pixels and text comes back. The text Pan sends is
    /// `Pan::embedding_text`: the two captions, nothing else (not the render
    /// request, not the whole XMP packet, and not the scene fields or scores).
    /// The node caps the input and truncates at the end; the model itself
    /// takes up to 32k tokens.
    pub async fn embed(
        &self,
        t: &Target,
        bytes: &[u8],
        media_type: &str,
        text: &str,
        meter: &Meter,
    ) -> std::result::Result<SeeEmbed, CallError> {
        let form = Form::new()
            .part(
                "image",
                Self::image_part(bytes, media_type)
                    .map_err(|e| CallError::Terminal(e.to_string()))?,
            )
            .text("text", text.to_string());
        let v = self
            .post(t, form, (bytes.len() + text.len()) as u64, meter)
            .await?;
        let out: SeeEmbed = serde_json::from_value(v)
            .map_err(|e| CallError::Transient(format!("embed shape: {e}")))?;
        if out.vector.is_empty() {
            return Err(CallError::Transient("embed returned no vector".into()));
        }
        if out.dim != 0 && out.dim != out.vector.len() {
            return Err(CallError::Transient(format!(
                "embed dim {} != vector length {}",
                out.dim,
                out.vector.len()
            )));
        }
        Ok(out)
    }

    /// `POST /percept/dino`: the image alone, a `vector` back (Iris).
    /// The answer's other fields (`model`, `weights`,
    /// `precision`, `provider`, `input_size`, `elapsed_seconds`) ride along
    /// in `extra`; the stage checks `model` before writing anything.
    pub async fn dino(
        &self,
        t: &Target,
        bytes: &[u8],
        media_type: &str,
        meter: &Meter,
    ) -> std::result::Result<SeeEmbed, CallError> {
        let form = Form::new().part(
            "image",
            Self::image_part(bytes, media_type).map_err(|e| CallError::Terminal(e.to_string()))?,
        );
        let v = self.post(t, form, bytes.len() as u64, meter).await?;
        let out: SeeEmbed = serde_json::from_value(v)
            .map_err(|e| CallError::Transient(format!("dino shape: {e}")))?;
        if out.vector.is_empty() {
            return Err(CallError::Transient("dino returned no vector".into()));
        }
        if out.dim != 0 && out.dim != out.vector.len() {
            return Err(CallError::Transient(format!(
                "dino dim {} != vector length {}",
                out.dim,
                out.vector.len()
            )));
        }
        Ok(out)
    }

    /// `POST /percept/rerank`: a text query and images, one relevance score
    /// per image back, in the order sent (Iris). The other fields of the
    /// answer (`model`, `precision`, …) come back as they are; the caller
    /// checks `model`.
    pub async fn rerank(
        &self,
        t: &Target,
        query: &str,
        instruction: Option<&str>,
        image_tokens: Option<u32>,
        documents: &[(Vec<u8>, String)],
        meter: &Meter,
    ) -> std::result::Result<(Vec<f32>, serde_json::Map<String, serde_json::Value>), CallError> {
        let mut form = Form::new().text("query", query.to_string());
        if let Some(i) = instruction {
            form = form.text("instruction", i.to_string());
        }
        if let Some(t) = image_tokens {
            form = form.text("max_image_tokens", t.to_string());
        }
        let mut size = query.len() as u64;
        for (bytes, media_type) in documents {
            size += bytes.len() as u64;
            form = form.part(
                "document",
                Self::image_part(bytes, media_type).map_err(|e| CallError::Terminal(e.to_string()))?,
            );
        }
        let v = self.post(t, form, size, meter).await?;
        let mut answer = match v {
            serde_json::Value::Object(o) => o,
            _ => return Err(CallError::Transient("rerank answer is not an object".into())),
        };
        let scores: Vec<f32> = answer
            .remove("scores")
            .and_then(|s| s.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|x| x.as_f64().map(|f| f as f32))
            .collect();
        if scores.len() != documents.len() {
            return Err(CallError::Transient(format!(
                "rerank returned {} scores for {} images",
                scores.len(),
                documents.len()
            )));
        }
        Ok((scores, answer))
    }

    /// A read-only SPARQL query to another service, sent with the caller's
    /// own `Authorization` header so the answer is only what that caller
    /// may read. JSON results back.
    pub async fn sparql_as(
        &self,
        url: &str,
        query: &str,
        authorization: Option<&str>,
    ) -> std::result::Result<serde_json::Value, CallError> {
        let mut req = self
            .client
            .post(url)
            .header(reqwest::header::ACCEPT, "application/sparql-results+json")
            .form(&[("query", query)]);
        if let Some(a) = authorization {
            req = req.header(reqwest::header::AUTHORIZATION, a);
        }
        let resp = req.send().await.map_err(|e| CallError::Transient(format!("{url}: {e}")))?;
        let status = resp.status();
        let body = resp.text().await.map_err(|e| CallError::Transient(format!("{url}: {e}")))?;
        if !status.is_success() {
            let msg = format!("{url}: {status}: {}", body.chars().take(300).collect::<String>());
            return Err(if status.is_client_error() { CallError::Terminal(msg) } else { CallError::Transient(msg) });
        }
        serde_json::from_str(&body).map_err(|e| CallError::Transient(format!("{url}: not JSON: {e}")))
    }

    /// `/percept/embed` with text and no image: the same model, the same
    /// space, so the vector can be searched against the images' index. The
    /// server embeds whichever of the two it is given (Iris `embed`, text
    /// first). Used for a search by text; nothing is written from it.
    pub async fn embed_text(
        &self,
        t: &Target,
        text: &str,
        meter: &Meter,
    ) -> std::result::Result<SeeEmbed, CallError> {
        let form = Form::new().text("text", text.to_string());
        let v = self.post(t, form, text.len() as u64, meter).await?;
        let out: SeeEmbed = serde_json::from_value(v)
            .map_err(|e| CallError::Transient(format!("embed shape: {e}")))?;
        if out.vector.is_empty() {
            return Err(CallError::Transient("embed returned no vector".into()));
        }
        if out.dim != 0 && out.dim != out.vector.len() {
            return Err(CallError::Transient(format!(
                "embed dim {} != vector length {}",
                out.dim,
                out.vector.len()
            )));
        }
        Ok(out)
    }

    /// `POST /percept/vlm`. The server must not massage anything: the body
    /// IS the OpenAI chat-completions request the provider should see. Pan
    /// builds it, the server adds the Authorization header, forwards the
    /// bytes, and returns
    /// the provider's response body and status as-is. Pan reads
    /// `choices[0].message.content` itself. `extra_body` (config) is merged
    /// into the top level verbatim — that is where `provider`,
    /// `chat_template_kwargs.enable_thinking`, `max_tokens` live.
    // Eight inputs because that is the chat request's contract with the server;
    // a struct would only rename them.
    #[allow(clippy::too_many_arguments)]
    pub async fn vlm(
        &self,
        t: &Target,
        model: &str,
        bytes: &[u8],
        media_type: &str,
        prompt: &str,
        extra_body: Option<&serde_json::Value>,
        meter: &Meter,
    ) -> std::result::Result<Vlm, CallError> {
        let body = build_chat_request(model, media_type, bytes, prompt, extra_body)
            .map_err(CallError::Terminal)?;
        let v = self.post_json(t, &body, meter).await?;
        let text = text_from_chat_response(&v).ok_or_else(|| {
            CallError::Transient(format!(
                "vlm: no choices[0].message.content in: {}",
                v.to_string().chars().take(300).collect::<String>()
            ))
        })?;
        let model = v.get("model").and_then(|m| m.as_str()).map(str::to_owned);
        let (finish_reason, prompt_tokens, completion_tokens) = chat_diagnostics(&v);
        // Put them on the call-log line too: the meter already holds this
        // call's measurements from `post_json`.
        if let Some(mut m) = meter.take() {
            m.finish_reason = finish_reason.clone();
            m.prompt_tokens = prompt_tokens;
            m.completion_tokens = completion_tokens;
            meter.set(m);
        }
        let extra = match v {
            serde_json::Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        Ok(Vlm {
            text,
            model,
            provider: None,
            finish_reason,
            prompt_tokens,
            completion_tokens,
            extra,
        })
    }

    pub async fn pose(
        &self,
        t: &Target,
        bytes: &[u8],
        media_type: &str,
        meter: &Meter,
    ) -> std::result::Result<SeePose, CallError> {
        let form = Form::new()
            .part(
                "image",
                Self::image_part(bytes, media_type)
                    .map_err(|e| CallError::Terminal(e.to_string()))?,
            )
            .text("with_keypoints", "true");
        let v = self.post(t, form, bytes.len() as u64, meter).await?;
        pose_from(v)
    }

    /// `depth`: image → one normalized 8-bit map plus its raw range
    /// (docs/perception-contract.md). The
    /// answer is handed back whole; `crate::depth` reads it.
    pub async fn depth(
        &self,
        t: &Target,
        bytes: &[u8],
        media_type: &str,
        meter: &Meter,
    ) -> std::result::Result<crate::depth::DepthAnswer, CallError> {
        let form = Form::new().part(
            "image",
            Self::image_part(bytes, media_type).map_err(|e| CallError::Terminal(e.to_string()))?,
        );
        let v = self.post(t, form, bytes.len() as u64, meter).await?;
        serde_json::from_value(v).map_err(|e| CallError::Transient(format!("depth shape: {e}")))
    }

    /// `face`: image → every face with box, landmarks, head pose and identity
    /// vector (docs/perception-contract.md). The parsed
    /// answer and the raw body come back together: `crate::face` reads the
    /// first and saves the second whole.
    pub async fn face(
        &self,
        t: &Target,
        bytes: &[u8],
        media_type: &str,
        meter: &Meter,
    ) -> std::result::Result<(crate::face::FaceAnswer, serde_json::Value), CallError> {
        let form = Form::new().part(
            "image",
            Self::image_part(bytes, media_type).map_err(|e| CallError::Terminal(e.to_string()))?,
        );
        let v = self.post(t, form, bytes.len() as u64, meter).await?;
        let parsed = serde_json::from_value(v.clone())
            .map_err(|e| CallError::Transient(format!("face shape: {e}")))?;
        Ok((parsed, v))
    }

    /// `ocr` (Apple Vision text recognition through Iris): image → every
    /// line with its text, confidence and box. The parsed answer and the raw
    /// body come back together: `crate::text` reads the first and saves the
    /// second whole.
    pub async fn text(
        &self,
        t: &Target,
        bytes: &[u8],
        media_type: &str,
        meter: &Meter,
    ) -> std::result::Result<(crate::text::TextAnswer, serde_json::Value), CallError> {
        let form = Form::new().part(
            "image",
            Self::image_part(bytes, media_type).map_err(|e| CallError::Terminal(e.to_string()))?,
        );
        let v = self.post(t, form, bytes.len() as u64, meter).await?;
        let parsed: crate::text::TextAnswer = serde_json::from_value(v.clone())
            .map_err(|e| CallError::Transient(format!("text shape: {e}")))?;
        if parsed.lines.is_none() {
            return Err(CallError::Transient("text: node answered without a lines list".into()));
        }
        Ok((parsed, v))
    }

    /// `video-embed`: a whole video → one vector for it (Iris
    /// `/percept/video-embed`). The answer comes back whole; the stage keeps
    /// all of it but the vector beside the record. 422 is a file the server
    /// cannot decode, a terminal refusal like any other.
    pub async fn video_embed(
        &self,
        t: &Target,
        bytes: &[u8],
        media_type: &str,
        meter: &Meter,
    ) -> std::result::Result<serde_json::Value, CallError> {
        let ext = media_type.strip_prefix("video/").filter(|e| !e.is_empty()).unwrap_or("mp4");
        let part = Part::bytes(bytes.to_vec())
            .file_name(format!("video.{ext}"))
            .mime_str(media_type)
            .map_err(|e| CallError::Terminal(format!("multipart mime: {e}")))?;
        let v = self.post(t, Form::new().part("video", part), bytes.len() as u64, meter).await?;
        if v.get("vector").and_then(|x| x.as_array()).is_none_or(|a| a.is_empty()) {
            return Err(CallError::Transient("video-embed: answer has no vector".into()));
        }
        Ok(v)
    }

    /// The same face route asked to read expressions (`affect=true`, Iris
    /// 0d7e6b3 or later): each face gains an `affect` object and
    /// the answer names `affect_model`. The answer comes back whole; the
    /// stage reads it (`signals::affect_vector`).
    pub async fn face_affect(
        &self,
        t: &Target,
        bytes: &[u8],
        media_type: &str,
        meter: &Meter,
    ) -> std::result::Result<serde_json::Value, CallError> {
        let form = Form::new()
            .part(
                "image",
                Self::image_part(bytes, media_type).map_err(|e| CallError::Terminal(e.to_string()))?,
            )
            .text("affect", "true");
        let v = self.post(t, form, bytes.len() as u64 + 11, meter).await?;
        if v.get("faces").and_then(|f| f.as_array()).is_none() {
            return Err(CallError::Transient("face: node answered without a faces list".into()));
        }
        Ok(v)
    }

    /// `segment` (docs/perception-contract.md): `prompts` is one
    /// comma-separated string of nouns. Returns the parsed regions AND the
    /// whole response as it came, so the caller can keep everything the
    /// server said (area, verts, provenance) beside the record.
    pub async fn segment(
        &self,
        t: &Target,
        bytes: &[u8],
        media_type: &str,
        request: &crate::enrich::SegmentRequest,
        meter: &Meter,
    ) -> std::result::Result<(Vec<Region>, serde_json::Value), CallError> {
        let crate::enrich::SegmentRequest {
            nouns,
            min_confidence,
            polygon_verts,
        } = request;
        if nouns.trim().is_empty() {
            return Err(CallError::Terminal(
                "segment needs at least one noun".into(),
            ));
        }
        let joined = nouns.clone();
        let request_bytes = (bytes.len() + joined.len()) as u64;
        let form = Form::new()
            .part(
                "image",
                Self::image_part(bytes, media_type)
                    .map_err(|e| CallError::Terminal(e.to_string()))?,
            )
            .text("prompts", joined)
            // Sent rather than left to the node's defaults, so the two numbers
            // that shaped the answer are the numbers on the record.
            .text("confidence", min_confidence.to_string())
            .text("polygon_verts", polygon_verts.to_string());
        let v = self.post(t, form, request_bytes, meter).await?;
        let out: SegmentResponse = serde_json::from_value(v.clone())
            .map_err(|e| CallError::Transient(format!("segment shape: {e}")))?;
        Ok((out.regions, v))
    }
}

impl Default for ModelClient {
    fn default() -> Self {
        Self::new()
    }
}

fn ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

/// Reads a pose answer. A server that found nobody sends `keypoints: []`;
/// an answer without a `keypoints` field is a failure, never "nobody here",
/// and is asked again later.
pub fn pose_from(v: serde_json::Value) -> std::result::Result<SeePose, CallError> {
    if v.get("keypoints").is_none() {
        return Err(CallError::Transient(
            "pose answer has no keypoints field: the server did not read this image".into(),
        ));
    }
    serde_json::from_value(v).map_err(|e| CallError::Transient(format!("pose shape: {e}")))
}

/// Keypoints → the `pan:keypoints` literal: `x,y,c;x,y,c;…` in the model's
/// own order, one Pose per person.
pub fn keypoints_literal(person: &[[f32; 3]]) -> String {
    person
        .iter()
        .map(|k| format!("{},{},{}", trim_f(k[0]), trim_f(k[1]), trim_f(k[2])))
        .collect::<Vec<_>>()
        .join(";")
}

fn trim_f(v: f32) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

pub fn bbox_literal(b: &[i64]) -> String {
    b.iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

impl SeePose {
    pub fn skeleton_png(&self) -> Result<Option<Vec<u8>>> {
        use base64::Engine;
        match &self.skeleton_png_b64 {
            Some(b) if !b.is_empty() => Ok(Some(
                base64::engine::general_purpose::STANDARD
                    .decode(b)
                    .context("decode skeleton png")?,
            )),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keypoints_literal_is_compact() {
        let p = vec![[1.0, 2.5, 0.9], [3.25, 4.0, 0.0]];
        assert_eq!(keypoints_literal(&p), "1,2.5,0.9;3.25,4,0");
    }

    #[test]
    fn embed_answer_keeps_unknown_fields() {
        let v: SeeEmbed = serde_json::from_str(
            r#"{"caption":"a cat","qwen35vl9bCaption":"a cat","sceneMood":"calm","sceneObjects":["cat"],"vector":[0.1,0.2],"dim":2}"#,
        )
        .unwrap();
        assert_eq!(v.caption.as_deref(), Some("a cat"));
        assert_eq!(v.scene_objects, vec!["cat"]);
        assert!(v.extra.contains_key("sceneMood"));
        assert!(v.extra.contains_key("qwen35vl9bCaption"));
    }

    #[test]
    fn a_pose_answer_without_keypoints_is_a_failure() {
        let e = pose_from(serde_json::json!({})).unwrap_err();
        assert!(matches!(e, CallError::Transient(_)));
    }

    #[test]
    fn an_empty_keypoints_list_means_nobody_found() {
        let p = pose_from(serde_json::json!({"keypoints": []})).unwrap();
        assert!(p.keypoints.is_empty());
        assert!(p.skeleton_png().unwrap().is_none());
    }
}

/// The OpenAI chat-completions request a caption provider sees, built by Pan
/// and forwarded by the server byte for byte. One user message: the image as a
/// data URL, then the prompt. `extra_body` keys land at the top level as
/// given; they may not override `model` or `messages`.
pub fn build_chat_request(
    model: &str,
    media_type: &str,
    bytes: &[u8],
    prompt: &str,
    extra_body: Option<&serde_json::Value>,
) -> std::result::Result<serde_json::Value, String> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut body = serde_json::json!({
        "model": model,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": format!("data:{media_type};base64,{b64}")}},
                {"type": "text", "text": prompt}
            ]
        }]
    });
    if let Some(eb) = extra_body {
        let serde_json::Value::Object(m) = eb else {
            return Err(format!(
                "caption extra_body must be a JSON object, got: {eb}"
            ));
        };
        let out = body.as_object_mut().expect("object");
        for (k, v) in m {
            if k == "model" || k == "messages" {
                return Err(format!(
                    "caption extra_body may not set `{k}`; that comes from the stage"
                ));
            }
            out.insert(k.clone(), v.clone());
        }
    }
    Ok(body)
}

/// `choices[0].message.content` from a chat-completions response. Content is
/// a string, or (some servers) a list of parts whose `text` fields are joined.
/// `choices[0].finish_reason`, `usage.prompt_tokens`, `usage.completion_tokens`
/// from a chat-completions reply; None for whatever the server left out.
pub fn chat_diagnostics(v: &serde_json::Value) -> (Option<String>, Option<u64>, Option<u64>) {
    let finish = v
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("finish_reason"))
        .and_then(|f| f.as_str())
        .map(str::to_owned);
    let usage = v.get("usage");
    let tok = |k: &str| usage.and_then(|u| u.get(k)).and_then(|n| n.as_u64());
    (finish, tok("prompt_tokens"), tok("completion_tokens"))
}

pub fn text_from_chat_response(v: &serde_json::Value) -> Option<String> {
    let content = v.get("choices")?.get(0)?.get("message")?.get("content")?;
    match content {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(parts) => {
            let s: Vec<&str> = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect();
            if s.is_empty() {
                None
            } else {
                Some(s.join(""))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod chat_tests {
    use super::*;

    #[test]
    fn chat_diagnostics_reads_finish_reason_and_usage_and_tolerates_their_absence() {
        let full = serde_json::json!({
            "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "The image shows"}}],
            "usage": {"prompt_tokens": 1811, "completion_tokens": 237, "total_tokens": 2048}
        });
        assert_eq!(
            chat_diagnostics(&full),
            (Some("length".to_string()), Some(1811), Some(237))
        );
        let bare = serde_json::json!({"choices": [{"message": {"content": "{}"}}]});
        assert_eq!(chat_diagnostics(&bare), (None, None, None));
    }

    #[test]
    fn request_is_the_openai_shape_with_extra_body_at_top_level() {
        let eb = serde_json::json!({"provider": {"aci_verified": true}, "chat_template_kwargs": {"enable_thinking": false}, "max_tokens": 512});
        let b = build_chat_request(
            "qwen/qwen3.8-27b",
            "image/jpeg",
            b"\xFF\xD8\xFF",
            "Describe.",
            Some(&eb),
        )
        .unwrap();
        assert_eq!(b["model"], "qwen/qwen3.8-27b");
        assert_eq!(b["messages"][0]["role"], "user");
        assert_eq!(b["messages"][0]["content"][0]["type"], "image_url");
        assert!(b["messages"][0]["content"][0]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,/9j/"));
        assert_eq!(b["messages"][0]["content"][1]["text"], "Describe.");
        assert_eq!(b["provider"]["aci_verified"], true);
        assert_eq!(b["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(b["max_tokens"], 512);
        assert!(
            b.get("prompt").is_none() && b.get("extra_body").is_none(),
            "no door-era fields"
        );
    }

    #[test]
    fn extra_body_cannot_hijack_model_or_messages() {
        let eb = serde_json::json!({"model": "other"});
        assert!(build_chat_request("m", "image/jpeg", b"x", "p", Some(&eb)).is_err());
        let eb = serde_json::json!(["not", "an", "object"]);
        assert!(build_chat_request("m", "image/jpeg", b"x", "p", Some(&eb)).is_err());
    }

    #[test]
    fn text_comes_from_choices_zero() {
        let v = serde_json::json!({"model": "qwen/qwen3.8-27b", "choices": [{"message": {"role": "assistant", "content": "A woman reads."}}]});
        assert_eq!(
            text_from_chat_response(&v).as_deref(),
            Some("A woman reads.")
        );
        let v = serde_json::json!({"choices": [{"message": {"content": [{"type": "text", "text": "A "}, {"type": "text", "text": "man."}]}}]});
        assert_eq!(text_from_chat_response(&v).as_deref(), Some("A man."));
        assert!(text_from_chat_response(&serde_json::json!({"error": "nope"})).is_none());
    }
}

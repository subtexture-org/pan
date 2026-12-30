//! pand's HTTP surface — Swagger-documented; the OpenAPI doc IS the spec.
//!
//! Every media call is a GRAPH call: nothing here reads the filesystem
//! except through the store, and `GET /media/{id}` serves bytes at the path
//! the graph declares.
//!
//! THE URL SHAPE: `/pan/{org}/{store}/…`. `pan` is the
//! program, the org is the squad (`default` on a machine with none), the
//! store is a soul's user name or a shared store's own name:
//! `/pan/mysquad/alice/sparql`. Calls that name no store are under
//! `/pan/` too: `/pan/health`, `/pan/media/{id}`. Never a hash or a cut of
//! one. Where a body or a query string names a store it is `org/store`; no
//! name = the configured default; an unknown name = 404, never a fallback.
//!
//! Ids on the wire are the angle-bracket form `<pan/Image/k7m2p9x4>`. Paths
//! accept that form (URL-encoded), the full IRI, or the bare id.

use axum::extract::{Path as AxPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use utoipa::{OpenApi, ToSchema};
use utoipa_swagger_ui::SwaggerUi;

use super::calllog::{CallLine, Meter};
use super::client::CallError;
use super::stages;
use super::access::{self, Need};
use super::Daemon;
use crate::{bare_id, MediaState, PAN_NS};

type Shared = Arc<Daemon>;

/// The store a `/pan/{org}/{store}/…` route names, as the id `org/store`.
struct StoreKey(String);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for StoreKey {
    type Rejection = axum::extract::rejection::PathRejection;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let AxPath(p) = AxPath::<HashMap<String, String>>::from_request_parts(parts, state).await?;
        let part = |k: &str| p.get(k).cloned().unwrap_or_default();
        Ok(StoreKey(format!("{}/{}", part("org"), part("store"))))
    }
}

// ── DTOs ────────────────────────────────────────────────────────────────────

/// `POST /pan/{org}/{store}/imagesets/{id}/add`: the media to put in the set.
#[derive(Deserialize, ToSchema)]
pub struct ImageSetMembersBody {
    /// Each `<pan/Image/x>`, full IRI, or bare id; at most 10,000 per call.
    pub media: Vec<String>,
}

/// What a store-scoped add did: counts, not the member list, so filling a
/// large set stays fast.
#[derive(Serialize, ToSchema)]
pub struct ImageSetAdded {
    pub id: String,
    pub store: String,
    pub added: usize,
    /// Already in the set; nothing written.
    pub already: usize,
    /// Not media in this store; nothing written for these.
    pub not_found: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct StoreInfo {
    /// The squad, or `default`: the `{org}` of `/pan/{org}/{store}/…`.
    pub org: String,
    /// A soul's user name, or a shared store's own name: the `{store}`.
    pub store: String,
    /// What every data address in the store starts with; a query is read
    /// with it as its `BASE`.
    pub base: String,
    /// The folder on this machine the store belongs to: a soul's repo, or a
    /// bare store's own folder. Left out for a caller who may not read the
    /// store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// How current the store is, as far as pand knows. Empty: pand is the
    /// store's only writer, so what it serves is always current.
    pub as_of: HashMap<String, String>,
    /// Retired in favour of `folder`, and kept for one release: the folder
    /// pand keeps the store's own files in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    pub is_default: bool,
    pub indexes: HashMap<String, IndexInfo>,
    /// The store's named graphs, and for each whose it is and who may read
    /// it. A router learns the access rules from here, with no query.
    pub graphs: Vec<GraphInfo>,
}

/// One named graph of a store and who may read it.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GraphInfo {
    /// The graph's name, a full IRI.
    pub graph: String,
    /// What the graph holds; `media` for a Pan store's one graph.
    pub kind: String,
    /// The soul the graph belongs to. Absent for a store outside any soul's
    /// repo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// `private`, `shared` or `public`.
    pub visibility: String,
    /// The souls and squads a shared graph is shared with.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub readable_by: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct IndexInfo {
    pub dim: usize,
    pub count: usize,
}

#[derive(Serialize, ToSchema)]
pub struct HealthResponse {
    pub ok: bool,
    pub version: String,
    pub uptime_secs: u64,
    pub stores: Vec<String>,
    pub default: String,
    /// Configured stages (model names; endpoints are config, not disclosed).
    pub stages: HashMap<String, String>,
    pub pid: u32,
    /// Since this process started.
    pub images_stored: u64,
    /// Calls made to model endpoints since this process started.
    pub model_calls: u64,
    /// Per store: images and how many of them have each derived record, as
    /// last counted in the background. A store not counted yet since the
    /// start is absent here and present in `stores`.
    pub counts: Vec<StoreCountsOut>,
    /// When this process started.
    #[serde(rename = "startedAt")]
    pub started_at: String,
    /// `permissive` or `enforced`: whether a caller with no token is served.
    #[serde(rename = "authMode")]
    pub auth_mode: String,
    /// Model calls of the last two hours in 24 five-minute buckets, oldest
    /// first, with the same numbers per stage under `byKind`. Kept in
    /// memory since the start; a restart begins it again at zero.
    #[schema(value_type = Object)]
    pub last2h: serde_json::Value,
    /// When a model call's result was last stored. Absent until one is.
    #[serde(rename = "lastCompletedAt", skip_serializing_if = "Option::is_none")]
    pub last_completed_at: Option<String>,
    /// The last answer from a model address: when, whether it was a
    /// success, and the stage and status. Absent until a call is made.
    #[serde(rename = "upstreamLastAnswer", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub upstream_last_answer: Option<serde_json::Value>,
}

#[derive(Serialize, ToSchema)]
pub struct StoreCountsOut {
    pub store: String,
    pub images: u64,
    pub thumbnails: u64,
    pub captions: u64,
    pub embeddings: u64,
    pub poses: u64,
    pub regions: u64,
    pub depths: u64,
    pub faces: u64,
}

/// What `POST /media/{id}/xmp` did.
#[derive(Debug, Serialize, ToSchema)]
pub struct XmpAdded {
    /// `<pan/Image/k7m2p9x4>` — the image, bracket form.
    pub id: String,
    /// Statements the body carried.
    pub statements: usize,
    /// Of those, how many the graph did not already have.
    pub inserted: usize,
    /// rdf:Description elements appended to the file's XMP.
    pub descriptions: usize,
    /// Sets made because the body named them.
    pub imagesets_made: Vec<String>,
    pub videosets_made: Vec<String>,
}

/// The receipt for one stored file.
#[derive(Serialize, ToSchema)]
pub struct Delivered {
    /// `<pan/Image/k7m2p9x4>` — the identity, bracket form.
    pub id: String,
    pub iri: String,
    pub store: String,
    pub media_path: String,
    pub created_date: String,
    pub thumbnail: bool,
    /// Statements read from the XMP the file arrived with and loaded into
    /// the graph. A producer that wrote a block into the image can assert
    /// this is non-zero.
    pub statements: usize,
    /// With `?if_new=true`: the store already held the same image, nothing
    /// was stored, and this is the one it holds (answered 200, not 201).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub already: bool,
}

#[derive(Deserialize, Default)]
pub struct DeliverQuery {
    /// Store the image only when the store does not hold the same one
    /// already (the same pan:imageSha256Hash, which leaves out Pan's XMP).
    #[serde(default)]
    pub if_new: bool,
}

#[derive(Serialize, ToSchema)]
pub struct FactsResponse {
    pub id: String,
    pub store: String,
    pub facts: HashMap<String, Vec<String>>,
}

#[derive(Serialize, ToSchema)]
pub struct StageStatus {
    /// done | pending | holding | off
    pub status: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<bool>,
}

#[derive(Serialize, ToSchema)]
pub struct StateResponse {
    pub id: String,
    pub iri: String,
    pub store: String,
    pub media_type: String,
    pub created_date: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enrichment_complete_date: Option<String>,
    pub thumbnail: bool,
    pub stages: HashMap<String, StageStatus>,
}

#[derive(Deserialize, ToSchema)]
pub struct QueryBody {
    #[serde(default, alias = "soul")]
    pub store: Option<String>,
    pub query: String,
}

#[derive(Deserialize, ToSchema)]
pub struct SearchBody {
    /// The store to search. Absent: the store holding `like`, else the default.
    #[serde(default, alias = "soul")]
    pub store: Option<String>,
    /// SPARQL group patterns constraining `?s`, the image or video: run
    /// first, then `?s a pan:Image` (or `pan:Video`); `pan:`, `copia:` and `git-lex:` are declared. Empty:
    /// no graph pass, nearest over the whole index.
    #[serde(default)]
    pub r#where: String,
    /// The query, exactly one of the three: a vector in the index's space …
    #[serde(default)]
    pub vector: Option<Vec<f32>>,
    /// … a stored image, `<pan/Image/x>` or bare id, whose own vector is the
    /// query (it is left out of the hits) …
    #[serde(default)]
    pub like: Option<String>,
    /// … or text, embedded by the configured embed endpoint with no image.
    #[serde(default)]
    pub text: Option<String>,
    /// How many hits; default 10.
    pub k: Option<usize>,
    /// Index (embedding model) name; default the configured embed model,
    /// or for `kind: video` the configured video-embed model.
    pub index: Option<String>,
    /// What to find: `image` (default), `video`, or `any`. Videos have an
    /// index of their own in the same space as the image embedding; `any`
    /// searches both and merges the hits by score.
    #[serde(default)]
    pub kind: Option<String>,
    /// Look again at the nearest hits with the reranker: it reads the text
    /// query against each image and orders them by its relevance score.
    /// Text queries only. Needs `rerank:` in config.yml.
    #[serde(default)]
    pub rerank: Option<RerankOpts>,
    /// Weigh in a Punctum judge's taste: the final score is
    /// `(1 - weight) * relevance + weight * preference`.
    #[serde(default)]
    pub prefer: Option<PreferOpts>,
}

#[derive(Deserialize, ToSchema, Default)]
pub struct RerankOpts {
    /// How many of the nearest hits to look at again; default 24, at most
    /// 100. The answer is still the best `k` of them. Each image costs the
    /// reranker about a second, so keep this small for a search someone is
    /// waiting on.
    pub candidates: Option<usize>,
    /// What the reranker is told it is looking for; the server's default
    /// when absent.
    pub instruction: Option<String>,
    /// How finely the reranker looks at each image, 64 to 1280 image
    /// tokens; the server's default (512) when absent. 256 is about twice
    /// as fast.
    pub image_tokens: Option<u32>,
}

#[derive(Deserialize, ToSchema)]
pub struct PreferOpts {
    /// The judge store, `org/store`, e.g. `squad/name-on-model`. Read with
    /// the caller's own token: a judge the caller may not read is refused.
    pub judge: String,
    /// The judge's axes to weigh in; the preference is the mean of the
    /// image's percentile on each. Default `punctum`.
    #[serde(default)]
    pub axes: Vec<String>,
    /// 0 to 1; default 0.3. 0 is relevance alone, 1 is taste alone.
    pub weight: Option<f32>,
    /// Without `rerank`, how many of the nearest hits to weigh; default
    /// 50, at most 1000.
    pub candidates: Option<usize>,
}

#[derive(Serialize, ToSchema)]
pub struct SearchResponse {
    pub hits: Vec<Hit>,
    /// The index searched, named by its model: the one asked for, or the
    /// default. With `kind: any`, the image index (the video index is
    /// searched beside it).
    pub index: String,
}

/// One face near the asked-for face.
#[derive(Serialize, ToSchema)]
pub struct FaceHit {
    /// `<pan/Face/x>` — the face found, bracket form.
    pub face: String,
    /// `<pan/Image/y>` — the image that face is in.
    pub image: String,
    /// Cosine similarity, 1 = the same vector. The model's own rough line
    /// for "same person" is about 0.4.
    pub score: f32,
}

#[derive(Serialize, ToSchema)]
pub struct SimilarFacesResponse {
    /// The face asked about, bracket form.
    pub face: String,
    /// The image it is in.
    pub image: String,
    pub store: String,
    /// The index searched: the face model's name.
    pub index: String,
    pub hits: Vec<FaceHit>,
}

#[derive(Serialize, ToSchema)]
pub struct Hit {
    pub id: String,
    /// Cosine similarity; with `rerank` or `prefer`, the final score.
    pub score: f32,
    /// With `rerank`: the reranker's score, 0 to 1. With `prefer` alone:
    /// the hit's place among the candidates, 1 for the nearest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relevance: Option<f32>,
    /// With `prefer`: the mean of the image's percentile on each axis, 0
    /// to 1; 0.5 when the judge has scored it on none of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preference: Option<f32>,
    /// With `prefer`: the image's percentile on each axis the judge has
    /// scored it on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axes: Option<std::collections::BTreeMap<String, f32>>,
    /// With `prefer`: true when the judge has no score for this image.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unscored: bool,
}

/// The candidates to look at again: rerank wins, then prefer, else `k`.
fn candidate_count(k: usize, rerank: Option<&RerankOpts>, prefer: Option<&PreferOpts>) -> usize {
    let n = if let Some(r) = rerank {
        r.candidates.unwrap_or(24).min(100)
    } else if let Some(p) = prefer {
        p.candidates.unwrap_or(50).min(1000)
    } else {
        k
    };
    n.max(k)
}

/// A hit's place among `n` candidates as a relevance between 0 and 1: the
/// nearest is 1, the last 0. Cosine is not on a 0..1 scale, and a mix with
/// a percentile needs both on one.
fn rank_relevance(i: usize, n: usize) -> f32 {
    if n <= 1 {
        1.0
    } else {
        1.0 - i as f32 / (n - 1) as f32
    }
}

/// The final score: `(1 - weight) * relevance + weight * preference`.
fn fuse(relevance: f32, preference: f32, weight: f32) -> f32 {
    (1.0 - weight) * relevance + weight * preference
}

/// An axis or judge name that may go into a query: letters, digits, `-`,
/// `_` and, for a judge, one `/`.
fn safe_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/'))
}

/// Each image's percentile on each axis, read from punctumd as the caller.
/// An image the judge has not scored on an axis has no entry for it.
async fn judge_percentiles(
    d: &Daemon,
    judge: &str,
    axes: &[String],
    iris: &[String],
    authorization: Option<&str>,
) -> Result<HashMap<String, std::collections::BTreeMap<String, f32>>, ApiError> {
    let url = format!("{}/punctum/{judge}/sparql", d.cfg.punctum_url);
    let values: String = iris.iter().map(|i| format!("<{i}> ")).collect();
    let mut out: HashMap<String, std::collections::BTreeMap<String, f32>> = HashMap::new();
    for axis in axes {
        let q = format!(
            "PREFIX punctum: <https://subtexture.org/ontology/punctum/>\n\
             SELECT ?s ?p WHERE {{ VALUES ?s {{ {values}}} \
             SERVICE punctum:score {{ ?s punctum:axis \"{axis}\" ; punctum:storePercentile ?p }} }}"
        );
        let v = d.client.sparql_as(&url, &q, authorization).await.map_err(|e| match e {
            CallError::Terminal(m) => ApiError::new(StatusCode::BAD_GATEWAY, format!("punctum refused the preference read: {m}")),
            CallError::Transient(m) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, format!("punctum did not answer: {m}")),
        })?;
        for b in v["results"]["bindings"].as_array().into_iter().flatten() {
            let (Some(s), Some(p)) = (b["s"]["value"].as_str(), b["p"]["value"].as_str()) else { continue };
            if let Ok(p) = p.parse::<f32>() {
                out.entry(s.to_string()).or_default().insert(axis.clone(), p);
            }
        }
    }
    Ok(out)
}

/// One imageset: its three facts and, when asked for by id, its members.
#[derive(Serialize, ToSchema)]
pub struct ImageSetResponse {
    /// The set class: `ImageSet` or `VideoSet`.
    pub class: String,
    /// `<pan/ImageSet/abcd2345>` — the identity, bracket form.
    pub id: String,
    pub iri: String,
    pub store: String,
    /// `pan:title`: the set's one-line name, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub created_date: String,
    /// `pan:updatedDate`: when the set's own file was last written. Absent on
    /// a set made before pan.ttl 0.4.20.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_date: Option<String>,
    /// The media whose `pan:relatedToId` names this set, bracket form.
    /// Omitted from the list; present on one set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<Vec<String>>,
}

/// What `DELETE /imagesets/{id}` destroyed.
#[derive(Serialize, ToSchema)]
pub struct ImageSetDeleted {
    /// `<pan/ImageSet/abcd2345>`, the set that no longer exists.
    pub id: String,
    pub store: String,
    /// The members whose link to the set was removed, bracket form.
    pub unlinked: Vec<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct ImageSetCreateBody {
    /// The set's id, the readable name it is known by everywhere:
    /// `20261104-harbor-at-dawn` makes
    /// `<pan/VideoSet/20261104-harbor-at-dawn>` (the identifier itself is
    /// the clear name, for both kinds).
    /// `[A-Za-z0-9_-]`, 1 to 200 characters, not already a media id or a set
    /// of either kind; refused with 400 or 409 otherwise. Left out, pand
    /// makes a random eight-character id.
    #[serde(default)]
    pub id: Option<String>,
    /// The set's one-line name (`pan:title`, pan.ttl 0.4.28). Free text, any
    /// characters, one line. Left out, the set has no title.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// `POST /imagesets/{id}/set` and `/videosets/{id}/set`: the facts of a set a
/// person may change. Keys are the property names, as on `/media/{id}/set`.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageSetSetBody {
    /// When the grouping was made, RFC3339 with a zone
    /// (`2026-11-04T18:30:00-08:00`). The members are not touched.
    #[serde(default, rename = "createdDate")]
    pub created_date: Option<String>,
    /// The set's one-line name. An empty string removes it.
    #[serde(default)]
    pub title: Option<String>,
    /// The set's free text. An empty string removes it.
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct ImageSetMemberBody {
    /// `<pan/Image/x>`, the full IRI, or the bare id.
    pub media: String,
}

/// `GET /stores/{id}/images?since=`: the images whose file was written since
/// an instant, each with its current marks (pan.ttl 0.4.20).
#[derive(Serialize, ToSchema)]
pub struct ChangesResponse {
    /// pand's instant, taken before the read: send it back as the next `since`.
    pub snapshot: String,
    pub store: String,
    pub images: Vec<ChangedImageOut>,
}

#[derive(Serialize, ToSchema)]
pub struct ChangedImageOut {
    /// `<pan/Image/x>`, bracket form.
    pub id: String,
    /// `pan:updatedDate`: when the image's file was last written, by any route.
    pub updated_date: String,
    /// 0 when unrated.
    pub rating: u8,
    /// false when the flag is absent, so a cleared pick is a row.
    pub is_picked: bool,
    pub is_rejected: bool,
}

#[derive(Deserialize, ToSchema)]
pub struct RenameNamespaceBody {
    /// The namespace IRI the facts are under now, e.g. `https://subtexture.org/ontology/kit/copia/`.
    pub from: String,
    /// The namespace IRI they move to, e.g. `https://subtexture.org/ontology/copia/`.
    pub to: String,
}

#[derive(Serialize, ToSchema)]
pub struct RenameNamespaceResponse {
    pub store: String,
    pub from: String,
    pub to: String,
    /// Images whose XMP was rewritten.
    pub images: usize,
    /// Facts moved to the new namespace.
    pub quads: usize,
}

/// `POST /stores/{id}/retype-dates`: what happened to one date property.
#[derive(Serialize, ToSchema)]
pub struct RetypedDatesOut {
    /// The property's local name, e.g. `renderRequestDate`.
    pub property: String,
    /// Text values that are now `xsd:dateTime`.
    pub retyped: usize,
    /// Values that were `xsd:dateTime` already.
    pub already_typed: usize,
    /// Text values that are not an RFC3339 date with a zone, left as they
    /// were: the subject and the value, for a person to look at. The first 50.
    pub unreadable: Vec<String>,
    /// How many such values there are in all.
    pub unreadable_count: usize,
}

#[derive(Serialize, ToSchema)]
pub struct RetypeDatesResponse {
    pub store: String,
    pub properties: Vec<RetypedDatesOut>,
}

#[derive(Serialize, ToSchema)]
pub struct IndexRebuildResponse {
    pub store: String,
    /// The index name = the model label (`buffalo-l`, `qwen3-vl-embedding-2b`).
    pub index: String,
    pub dim: usize,
    /// Vectors now in the index: one per record in the graph whose `.npy` was on disk.
    pub vectors: usize,
    /// Records in the graph whose `.npy` was not on disk; left out.
    pub missing: usize,
    /// Up to twenty of the missing, by `pan:vectorPath`.
    pub missing_sample: Vec<String>,
    pub seconds: f64,
}

#[derive(Deserialize, ToSchema)]
pub struct RedoBody {
    /// The stage to run again for this image: one of the stage names under
    /// `models:` in config.yml (caption, embed, embed-8b, dino, siglip2, iqa,
    /// segment, pose, depth, face, color-light, pose-geo, face-primary, face-affect).
    pub stage: String,
}

#[derive(Serialize, ToSchema)]
pub struct RedoResponse {
    pub id: String,
    pub store: String,
    pub stage: String,
    /// Files of the old result removed beside the image.
    pub files_removed: usize,
    /// Facts of the old result removed from the graph.
    pub facts_removed: usize,
}

#[derive(Serialize, ToSchema)]
pub struct ErrorBody {
    pub error: String,
}

// ── Errors ──────────────────────────────────────────────────────────────────

pub struct ApiError {
    status: StatusCode,
    message: String,
    /// The `WWW-Authenticate` header a refusal carries (RFC 6750).
    challenge: Option<String>,
}

impl ApiError {
    fn new(status: StatusCode, message: String) -> Self {
        ApiError { status, message, challenge: None }
    }

    /// The answer to a caller the access rules turned away: 401 when no
    /// token was sent, 403 when the token's holder may not do this.
    fn refused(why: tessera::Denial) -> Self {
        ApiError {
            status: StatusCode::from_u16(why.http_status()).unwrap_or(StatusCode::FORBIDDEN),
            message: why.reason().to_string(),
            challenge: why.www_authenticate(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(ErrorBody { error: self.message });
        match self.challenge {
            Some(challenge) => (self.status, [(header::WWW_AUTHENTICATE, challenge)], body).into_response(),
            None => (self.status, body).into_response(),
        }
    }
}

/// Turn the caller of the request in hand away unless they may do `need` to
/// `store`.
fn gate(d: &Daemon, store: &super::StoreHandle, need: Need) -> Result<(), ApiError> {
    d.permits(access::caller().as_ref(), store, need).map_err(ApiError::refused)
}

/// The store a request names (the default when it names none), once the
/// caller is known to be allowed `need` on it.
fn store_named(d: &Daemon, named: Option<&str>, need: Need) -> Result<Arc<super::StoreHandle>, ApiError> {
    let store = d.store_for(named).map_err(map_err)?;
    gate(d, &store, need)?;
    Ok(store)
}

fn map_err(e: anyhow::Error) -> ApiError {
    let msg = format!("{e:#}");
    if msg.contains("not found") || msg.contains("there is no store named") {
        ApiError::new(StatusCode::NOT_FOUND, msg)
    } else if msg.contains("already exists") {
        // A set id the caller named is taken: the caller picks another.
        ApiError::new(StatusCode::CONFLICT, msg)
    } else if msg.contains("unknown prefix")
        || msg.contains("invalid")
        || msg.contains("SPARQL error")
        || msg.contains("does not match index")
        || msg.contains("no such index")
        || msg.contains("index name")
        || msg.contains("empty")
        || msg.contains("search where-clause")
        || msg.contains("XMP")
        || msg.contains("ambiguous")
        || msg.contains("not a property pan.ttl declares on an image")
        || msg.contains("namespaces must be given")
        || msg.contains("namespaces are the same")
        || msg.contains("is not a stage reference")
        || msg.contains("nothing to set")
        || msg.contains("nothing to unset")
        || msg.contains("set file")
        || msg.contains("takes images only")
        || msg.contains("takes videos only")
        || msg.contains("not a readable image")
        || msg.contains("pan:mediaCreatedDate")
        || msg.contains("could not be made")
        // Every relatedToId refusal on set/unset is the caller's to fix.
        || msg.contains("relatedToId")
        || msg.contains("Nothing was changed")
    {
        ApiError::new(StatusCode::BAD_REQUEST, msg)
    } else {
        tracing::error!("internal error: {msg}");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error".to_string(),
        )
    }
}

/// The short form of an address, relative to the root of the store it is in.
fn media_iri_bracket(pan: &crate::Pan, iri: &str) -> String {
    pan.addresses().bracket(iri)
}

// ── Handlers ────────────────────────────────────────────────────────────────

#[utoipa::path(get, path = "/pan/health", tag = "meta", responses((status = 200, body = HealthResponse)))]
async fn health(State(d): State<Shared>) -> Json<HealthResponse> {
    // Answered from memory only: the work list's counts as they stand,
    // or, while it is being built or held by a pass, the ones the
    // refresher last took. A store with neither is left out of `counts`
    // until it has one; building here would run long queries per store
    // on every call made just after a start.
    let counts: Vec<StoreCountsOut> = {
        let cache = crate::locked(&d.counts_cache);
        d.stores
            .iter()
            .filter_map(|s| {
                let c = match s.pan.counts_now() {
                    Some(c) => c,
                    None => cache.get(&s.entry.id)?.1.clone(),
                };
                Some(StoreCountsOut {
                    store: s.entry.id.clone(),
                    images: c.images,
                    thumbnails: c.thumbnails,
                    captions: c.captions,
                    embeddings: c.embeddings,
                    poses: c.poses,
                    regions: c.regions,
                    depths: c.depths,
                    faces: c.faces,
                })
            })
            .collect()
    };
    Json(HealthResponse {
        ok: true,
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_secs: d.started.elapsed().as_secs(),
        stores: d.stores.iter().map(|s| s.entry.id.clone()).collect(),
        default: d.default_id.clone(),
        stages: d
            .cfg
            .models
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    if v.enabled {
                        v.model.clone()
                    } else {
                        format!("{} (off)", v.model)
                    },
                )
            })
            .collect(),
        pid: std::process::id(),
        images_stored: d
            .counters
            .images_stored
            .load(std::sync::atomic::Ordering::Relaxed),
        model_calls: d
            .counters
            .model_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        counts,
        auth_mode: d.auth_mode().as_str().to_string(),
        started_at: d
            .started_at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        last2h: d.telemetry.last2h(super::telemetry::now_secs()),
        last_completed_at: d.telemetry.last_completed_at(),
        upstream_last_answer: d.telemetry.upstream_last_answer(),
    })
}

/// What pand knows about whoever sent this request.
#[derive(Serialize, ToSchema)]
pub struct WhoAmI {
    /// The identity provider this pand is configured with: `off` when there
    /// is none, otherwise its name (`subtexture`).
    pub identity: String,
    /// Who the request is for, when it carried a token that checked out:
    /// for `subtexture`, the identity's IRI. Absent when no token was sent
    /// or nothing on this machine could check it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// The service acting for the caller, by name, when the token was a
    /// service's. Absent when the caller acts for itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

tokio::task_local! {
    /// The `store=` the request's query names, if any: which store a media
    /// id is in, when the same id is in more than one.
    static STORE_HINT: Option<String>;
}

/// `store=org/name` from a query string, `%2F` and other escapes decoded.
fn store_hint_of(query: Option<&str>) -> Option<String> {
    let raw = query?.split('&').find_map(|kv| kv.strip_prefix("store="))?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Every request passes here once, before its handler.
/// The configured provider reads the `Authorization` header; the answer is
/// left on the request for any handler that asks. A token that fails its
/// check is answered 401 (RFC 6750). Nobody is refused for who they are:
/// when access rules are decided, this is where they go.
async fn identify(
    State(d): State<Shared>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let authorization = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match d.cfg.identity.identify(authorization, now) {
        Ok(caller) => {
            req.extensions_mut().insert(super::identity::Seen(caller.clone()));
            let hint = store_hint_of(req.uri().query());
            STORE_HINT.scope(hint, access::as_caller(caller, next.run(req))).await
        }
        Err(why) => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, tessera::www_authenticate_invalid_token(&why))],
            Json(ErrorBody {
                error: format!(
                    "the token in the Authorization header was not accepted: {why}. \
                     Send a current token, or no Authorization header at all."
                ),
            }),
        )
            .into_response(),
    }
}

#[utoipa::path(get, path = "/pan/whoami", tag = "meta", responses((status = 200, body = WhoAmI), (status = 401, body = ErrorBody)))]
async fn whoami(
    State(d): State<Shared>,
    axum::Extension(seen): axum::Extension<super::identity::Seen>,
) -> Json<WhoAmI> {
    Json(WhoAmI {
        identity: d.cfg.identity.name().to_string(),
        caller: seen.0.as_ref().map(|c| c.subject.clone()),
        actor: seen.0.and_then(|c| c.actor),
    })
}

#[utoipa::path(get, path = "/pan/stores", tag = "meta", responses((status = 200, body = Vec<StoreInfo>)))]
async fn stores(State(d): State<Shared>) -> Json<Vec<StoreInfo>> {
    Json(
        d.stores
            .iter()
            .map(|s| {
                // Where a store sits on disk is told only to a caller who
                // may read it.
                let readable = d.may_read(s);
                StoreInfo {
                org: s.entry.org.clone(),
                store: s.entry.name.clone(),
                base: s.pan.addresses().root().to_string(),
                folder: readable.then(|| s.entry.declared.display().to_string()),
                as_of: HashMap::new(),
                root: readable.then(|| s.entry.root.display().to_string()),
                is_default: s.entry.id == d.default_id,
                graphs: s
                    .graphs()
                    .into_iter()
                    .map(|g| GraphInfo {
                        graph: g.graph,
                        kind: g.kind.unwrap_or_default(),
                        owner: g.owner,
                        visibility: g.visibility.as_str().to_string(),
                        readable_by: g.readable_by,
                    })
                    .collect(),
                indexes: s
                    .pan
                    .index_stats()
                    .into_iter()
                    .map(|(n, st)| {
                        (
                            n,
                            IndexInfo {
                                dim: st.dim,
                                count: st.count,
                            },
                        )
                    })
                    .collect(),
                }
            })
            .collect(),
    )
}

/// Store a media file in the default store. The request body IS the file:
/// raw bytes, media type in `Content-Type`. Nothing else is sent — whatever
/// XMP the file carries is its metadata (a producer writes its block into the
/// image before handing it over). Pan reads that XMP into
/// the graph, appends its own block, and never touches the rest. An image
/// (PNG, JPEG, WebP, GIF, TIFF) becomes a pan:Image; an MP4 or MOV
/// (`video/mp4`, `video/quicktime`) a pan:Video, stored as delivered with
/// its XMP as the file's last box (pan.ttl 0.4.22).
#[utoipa::path(post, path = "/pan/media", tag = "media",
    request_body(content = Vec<u8>, content_type = "image/png", description = "The media file, raw bytes: an image, or an MP4/MOV with Content-Type video/mp4 or video/quicktime. Content-Type names the media type."),
    responses((status = 201, body = Delivered), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn deliver(
    State(d): State<Shared>,
    Query(q): Query<DeliverQuery>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Delivered>), ApiError> {
    ingest(&d, None, &headers, body, q.if_new).await
}

/// Store a media file in one named store. Same body as `POST /media`.
#[utoipa::path(post, path = "/pan/{org}/{store}/media", tag = "media", params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both")),
    request_body(content = Vec<u8>, content_type = "image/png", description = "The media file, raw bytes: an image, or an MP4/MOV with Content-Type video/mp4 or video/quicktime. Content-Type names the media type."),
    responses((status = 201, body = Delivered), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn deliver_to(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    Query(q): Query<DeliverQuery>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Delivered>), ApiError> {
    ingest(&d, Some(&store_id), &headers, body, q.if_new).await
}

async fn ingest(
    d: &Daemon,
    store_id: Option<&str>,
    headers: &axum::http::HeaderMap,
    body: axum::body::Bytes,
    if_new: bool,
) -> Result<(StatusCode, Json<Delivered>), ApiError> {
    let store = store_named(&d, store_id, Need::Write)?;
    if body.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "empty body: the request body must be the media file's bytes".into(),
        ));
    }
    // Media type: the Content-Type header, parameters stripped. A PNG is
    // recognisable without one; anything else must say what it is.
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|s| !s.is_empty() && s != "application/octet-stream");
    let content_type = match declared {
        Some(ct) => ct,
        None if crate::xmp::is_png(&body) => "image/png".to_string(),
        None => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "Content-Type required: the bytes are not a PNG and no media type was given".into(),
            ))
        }
    };
    // Pan stores media. A JSON or form body here is a caller speaking
    // some other wire; say so instead of filing its JSON as an image.
    if !(content_type.starts_with("image/")
        || content_type.starts_with("video/")
        || content_type.starts_with("audio/"))
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("Content-Type {content_type} is not media. The request body must be the file itself (raw bytes, Content-Type image/png etc.); metadata travels inside the file's XMP."),
        ));
    }
    let s = store.clone();
    let bytes = body.to_vec();
    let res = tokio::task::spawn_blocking(move || s.pan.put_inner_for_http(&bytes, Some(&content_type), if_new))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    let res = match res {
        Ok(r) => r,
        Err(existing) => {
            let facts = store.pan.facts_for(&existing).map_err(map_err)?;
            let one = |local: &str| {
                facts
                    .iter()
                    .find(|(p, _)| p.ends_with(&format!("/{local}")))
                    .and_then(|(_, v)| v.first().cloned())
                    .unwrap_or_default()
            };
            let iri = store.pan.subject_for(&existing).map_err(map_err)?.map(|n| n.into_string()).unwrap_or_default();
            return Ok((
                StatusCode::OK,
                Json(Delivered {
                    id: media_iri_bracket(&store.pan, &iri),
                    iri,
                    store: store.entry.id.clone(),
                    media_path: one("mediaPath"),
                    created_date: one("createdDate"),
                    thumbnail: !one("thumbnail").is_empty(),
                    statements: 0,
                    already: true,
                }),
            ));
        }
    };
    d.counters
        .images_stored
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tracing::info!(store = %store.entry.id, id = %res.id, statements = res.statements, "stored");
    Ok((
        StatusCode::CREATED,
        Json(Delivered {
            id: media_iri_bracket(&store.pan, &res.iri),
            iri: res.iri,
            store: store.entry.id.clone(),
            media_path: res.media_path,
            created_date: res.created_date,
            thumbnail: res.thumbnail,
            statements: res.statements,
            already: false,
        }),
    ))
}

#[utoipa::path(post, path = "/pan/media/{id}/set", tag = "media", params(("id" = String, Path)),
    request_body(content = HashMap<String, serde_json::Value>, description = "One JSON object keyed by property local name: any datatype property pan.ttl declares on an image (rating, isPicked, isRejected, the caption fields, the ingest fields); the value is checked against the declared type and replaces the old one. relatedToId is the one link: its value (a string or a list of strings) is <pan/ImageSet/id>, <pan/Image/id> or <pan/Video/id> in the same store, and it is ADDED to the links already there (a set link follows the ImageSet rules: the set exists, the media is an image). A reference outside Pan, such as <copia/Moment/id>, is refused here; it is written with POST /media/{id}/xmp."),
    responses((status = 200, body = FactsResponse), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn set_fields(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    Json(body): Json<HashMap<String, serde_json::Value>>,
) -> Result<Json<FactsResponse>, ApiError> {
    let (store, id) = locate(&d, &given, Need::Write)?;
    let mut fields: Vec<(String, serde_json::Value)> = body.into_iter().collect();
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    let s2 = store.clone();
    let id2 = id.clone();
    tokio::task::spawn_blocking(move || s2.pan.set_fields(&id2, &fields))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    facts_response(&store, &id).map(Json)
}

#[utoipa::path(post, path = "/pan/media/{id}/unset", tag = "media", params(("id" = String, Path)),
    request_body(content = Vec<String>, description = "The property local names to remove. A link comes off one at a time, named: relatedToId=<pan/ImageSet/id>; bare relatedToId is refused."),
    responses((status = 200, body = FactsResponse), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn unset_fields(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    Json(body): Json<Vec<String>>,
) -> Result<Json<FactsResponse>, ApiError> {
    let (store, id) = locate(&d, &given, Need::Write)?;
    let s2 = store.clone();
    let id2 = id.clone();
    tokio::task::spawn_blocking(move || s2.pan.unset_fields(&id2, &body))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    facts_response(&store, &id).map(Json)
}

/// Add a producer's statements to a stored image: RDF/XML, one or more
/// `<rdf:Description>` elements, exactly what the producer would have
/// written into the file before delivery. They are appended to the file's
/// XMP as written and loaded into the graph with an arriving file's rules.
#[utoipa::path(post, path = "/pan/media/{id}/xmp", tag = "media", params(("id" = String, Path)),
    request_body(content = String, content_type = "application/rdf+xml", description = "One or more rdf:Description elements (or a whole rdf:RDF), the producer's own namespaces declared on them; rdf:about=\"\" is this image. The only pan: fields a producer may write are pan:relatedToId, pan:mediaCreatedDate and pan:renderRequestDate."),
    responses((status = 200, body = XmpAdded), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn add_xmp(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<XmpAdded>, ApiError> {
    let (store, id) = locate(&d, &given, Need::Write)?;
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !(declared.is_empty()
        || declared == "application/rdf+xml"
        || declared == "application/xml"
        || declared == "text/xml")
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("Content-Type {declared} is not RDF/XML. The body is the rdf:Description elements themselves, Content-Type application/rdf+xml."),
        ));
    }
    let fragment = String::from_utf8(body.to_vec())
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("XMP to add is not UTF-8: {e}")))?;
    if fragment.trim().is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "empty body: send the rdf:Description elements to add".into(),
        ));
    }
    let s2 = store.clone();
    let id2 = id.clone();
    let added = tokio::task::spawn_blocking(move || s2.pan.add_xmp(&id2, &fragment))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    tracing::info!(store = %store.entry.id, id = %id, statements = added.statements, inserted = added.inserted, "xmp added");
    Ok(Json(XmpAdded {
        id: media_iri_bracket(&store.pan, &added.iri),
        statements: added.statements,
        inserted: added.inserted,
        descriptions: added.descriptions,
        imagesets_made: added.imagesets_made,
        videosets_made: added.videosets_made,
    }))
}

#[utoipa::path(post, path = "/pan/media/{id}/redo", tag = "media", params(("id" = String, Path)),
    request_body(content = RedoBody, description = "Forget one stage's result for this image so the stage runs it again"),
    responses((status = 200, body = RedoResponse), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn redo(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    Json(body): Json<RedoBody>,
) -> Result<Json<RedoResponse>, ApiError> {
    let (store, id) = locate(&d, &given, Need::Write)?;
    let Some(link) = stages::link_for(&body.stage) else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("{} is not a stage; one of {}", body.stage, stages::STAGES.join(", ")),
        ));
    };
    // Several stages write vectorData (embed, dino and the signals): a redo
    // of one forgets only its own model's vector, so the others survive.
    let model = if link == "vectorData" {
        Some(d.cfg.models.get(body.stage.as_str()).map(|m| m.label()).ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("the {} stage is not in config.yml, so pand cannot tell which model's vector to forget", body.stage),
            )
        })?)
    } else {
        None
    };
    let s2 = store.clone();
    let id2 = id.clone();
    let r = tokio::task::spawn_blocking(move || s2.pan.forget_enrichment_of(&id2, link, model.as_deref()))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    Ok(Json(RedoResponse {
        id: media_iri_bracket(&store.pan, &store.pan.addresses().instance_iri("Image", &id)),
        store: store.entry.id.clone(),
        stage: body.stage,
        files_removed: r.files_removed,
        facts_removed: r.facts_removed,
    }))
}

fn facts_response(store: &Arc<super::StoreHandle>, id: &str) -> Result<FactsResponse, ApiError> {
    let facts = store.pan.facts_for(id).map_err(map_err)?;
    let iri = store
        .pan
        .subject_for(id)
        .map_err(map_err)?
        .map(|n| n.into_string())
        .unwrap_or_default();
    Ok(FactsResponse {
        id: media_iri_bracket(&store.pan, &iri),
        store: store.entry.id.clone(),
        facts: facts.into_iter().collect(),
    })
}

/// The store a media id is in, and the bare id. `?store=org/name` on the
/// request says which store; without it, the one store holding the id, or
/// for a full IRI the store whose addresses it carries.
fn locate(d: &Daemon, given: &str, need: Need) -> Result<(Arc<super::StoreHandle>, String), ApiError> {
    let id = bare_id(given);
    let store = match STORE_HINT.try_with(|h| h.clone()).ok().flatten() {
        Some(named) => {
            let s = d.store_for(Some(&named)).map_err(map_err)?;
            if s.pan.subject_for(&id).map_err(map_err)?.is_none() {
                return Err(ApiError::new(StatusCode::NOT_FOUND, format!("id not found in {named}: {given}")));
            }
            s
        }
        None => d
            .locate_given(given)
            .map_err(map_err)?
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("id not found: {given}")))?,
    };
    gate(d, &store, need)?;
    Ok((store, id))
}

#[utoipa::path(get, path = "/pan/media/{id}", tag = "media",
    params(("id" = String, Path, description = "<pan/Image/x>, <pan/Video/x>, full IRI, or bare id"),
           ("Range" = Option<String>, Header, description = "bytes=start-end: one part of the file, answered 206 with Content-Range; how a browser plays a video")),
    responses((status = 200, description = "The media bytes, Accept-Ranges: bytes"), (status = 206, description = "The requested part"),
        (status = 416, description = "The range starts past the end of the file"), (status = 404, body = ErrorBody)))]
/// The file itself, streamed from disk. A `Range` header gets that part of
/// it (RFC 9110 single range), which is what a browser's video player sends
/// to seek; without one, the whole file.
async fn get_media(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let (store, id) = locate(&d, &given, Need::Read)?;
    let (abs, media_type) = store.pan.media_file(&id).map_err(map_err)?;
    let mut file = tokio::fs::File::open(&abs).await.map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("read media {}: {e}", abs.display()),
        )
    })?;
    let len = file
        .metadata()
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("stat media: {e}")))?
        .len();
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|r| byte_range(r, len));
    let mut response_headers = vec![
        (header::CONTENT_TYPE, media_type),
        (header::ACCEPT_RANGES, "bytes".to_string()),
    ];
    let (status, start, count) = match range {
        None => (StatusCode::OK, 0, len),
        Some(Some((start, end))) => {
            response_headers.push((
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{len}"),
            ));
            (StatusCode::PARTIAL_CONTENT, start, end - start + 1)
        }
        Some(None) => {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            )
                .into_response());
        }
    };
    response_headers.push((header::CONTENT_LENGTH, count.to_string()));
    use tokio::io::AsyncSeekExt;
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start)).await.map_err(|e| {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("seek media: {e}"))
        })?;
    }
    use tokio::io::AsyncReadExt;
    let stream = tokio_util::io::ReaderStream::new(file.take(count));
    let mut resp = axum::body::Body::from_stream(stream).into_response();
    *resp.status_mut() = status;
    for (k, v) in response_headers {
        resp.headers_mut().insert(k, v.parse().expect("header value"));
    }
    Ok(resp)
}

/// One `bytes=` range against a file of `len` bytes: `Some((first, last))`
/// inclusive when it can be satisfied, `None` when it starts past the end.
/// `bytes=a-b`, `bytes=a-` and `bytes=-n` (the last n bytes); anything else
/// is read as "no range".
fn byte_range(header: &str, len: u64) -> Option<(u64, u64)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    if len == 0 {
        return None;
    }
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 {
            return None;
        }
        return Some((len.saturating_sub(n), len - 1));
    }
    let start: u64 = a.parse().ok()?;
    if start >= len {
        return None;
    }
    let end: u64 = if b.is_empty() {
        len - 1
    } else {
        b.parse::<u64>().ok()?.min(len - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

#[utoipa::path(get, path = "/pan/media/{id}/thumbnail", tag = "media", params(("id" = String, Path)),
    responses((status = 200, description = "JPEG thumbnail"), (status = 404, body = ErrorBody)))]
async fn get_thumbnail(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
) -> Result<Response, ApiError> {
    let (store, id) = locate(&d, &given, Need::Read)?;
    let facts = store.pan.facts_for(&id).map_err(map_err)?;
    let node = facts
        .iter()
        .find(|(p, _)| p == &format!("{PAN_NS}thumbnail"))
        .and_then(|(_, v)| v.first().cloned())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("no thumbnail for {given}")))?;
    let path = store
        .pan
        .node_field(&node, "path")
        .map_err(map_err)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "thumbnail node has no path".into()))?;
    let abs = store.pan.layout.abs(&path);
    let bytes = tokio::fs::read(&abs).await.map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("read thumbnail: {e}"),
        )
    })?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response())
}

#[utoipa::path(get, path = "/pan/media/{id}/embedding", tag = "media",
    params(("id" = String, Path, description = "<pan/Image/x>, full IRI, or bare id"),
           ("index" = Option<String>, Query, description = "Index (embedding model) name; default the configured embed model")),
    responses((status = 200, description = "The stored vector, the .npy file pand wrote: float32, shape (dim,)"),
              (status = 404, body = ErrorBody)))]
async fn get_embedding(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let (store, id) = locate(&d, &given, Need::Read)?;
    let index = q
        .get("index")
        .cloned()
        .unwrap_or_else(|| default_index(&d, &store));
    let rel = store
        .pan
        .enrichment_file(&id, crate::PanLayout::STAGE_EMBED, &index, "npy")
        .map_err(map_err)?;
    let abs = store.pan.layout.abs(&rel);
    let bytes = tokio::fs::read(&abs).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("no embedding for {given} in index {index} yet"),
            )
        } else {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("read embedding: {e}"),
            )
        }
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("inline; filename=\"{id}.{index}.npy\""),
            ),
        ],
        bytes,
    )
        .into_response())
}

/// A media object in a store's trash, or about to be.
#[derive(Serialize, ToSchema)]
pub struct TrashedOut {
    /// `<pan/Image/k7m2p9x4>`.
    pub id: String,
    pub store: String,
    /// `Image` or `Video`.
    pub class: String,
    /// When it was deleted, RFC3339 local time.
    pub trashed_date: String,
    /// Who asked, when pand knew who was calling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trashed_by: Option<String>,
    /// The service that asked for them, when the request came through one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trashed_through: Option<String>,
    /// When pand will remove it for good unless it is restored first.
    pub removed_after: String,
    /// Every file moved, relative to the media root; the file it arrived as
    /// included, when Pan converted it.
    pub files: Vec<String>,
    pub bytes: u64,
    /// Statements that left the graph, and the nodes they describe.
    pub statements: usize,
    pub records: usize,
    /// The sets it was a member of.
    pub sets: Vec<String>,
    /// Search index entries taken out, as `index/key`.
    pub vectors: Vec<String>,
}

fn trashed_out(d: &Daemon, store: &str, t: crate::trash::Trashed) -> TrashedOut {
    let removed_after = chrono::DateTime::parse_from_rfc3339(&t.trashed_date)
        .map(|w| {
            (w + chrono::Duration::days(i64::from(d.cfg.trash_keep_days)))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
        })
        .unwrap_or_default();
    TrashedOut {
        id: t.id,
        store: store.to_string(),
        class: t.class,
        trashed_date: t.trashed_date,
        trashed_by: t.trashed_by,
        trashed_through: t.trashed_through,
        removed_after,
        files: t.files,
        bytes: t.bytes,
        statements: t.statements,
        records: t.records,
        sets: t.sets,
        vectors: t.vectors.into_iter().map(|v| format!("{}/{}", v.index, v.key)).collect(),
    }
}

/// What came back from the trash.
#[derive(Serialize, ToSchema)]
pub struct RestoredOut {
    pub id: String,
    pub store: String,
    pub files: usize,
    pub statements: usize,
    pub vectors: usize,
    /// Sets it says it belongs to that no longer exist.
    pub missing_sets: Vec<String>,
}

#[utoipa::path(delete, path = "/pan/media/{id}", tag = "media", params(("id" = String, Path)),
    responses((status = 200, body = TrashedOut, description = "Deleted: gone from the graph, the search indexes and every route, and moved to the store's trash, where it stays for trash_keep_days (30) and can be restored. After that every file is removed for good; `pand purge` removes the whole trash at once."), (status = 404, body = ErrorBody)))]
async fn delete_media(
    State(d): State<Shared>,
    axum::Extension(seen): axum::Extension<super::identity::Seen>,
    AxPath(given): AxPath<String>,
) -> Result<Json<TrashedOut>, ApiError> {
    let (store, id) = locate(&d, &given, Need::Write)?;
    let s2 = store.clone();
    let (by, through) = seen.0.map(|c| (Some(c.subject), c.actor)).unwrap_or_default();
    let trashed = tokio::task::spawn_blocking(move || {
        let t = s2.pan.delete_by(&id, by.as_deref(), through.as_deref())?;
        s2.pan.flush()?;
        Ok::<_, anyhow::Error>(t)
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_err)?;
    Ok(Json(trashed_out(&d, &store.entry.id, trashed)))
}

#[utoipa::path(get, path = "/pan/media/{id}/delete-plan", tag = "media", params(("id" = String, Path)),
    responses((status = 200, body = TrashedOut, description = "What DELETE /media/{id} would move to the trash. Nothing is changed."), (status = 404, body = ErrorBody)))]
async fn delete_plan(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
) -> Result<Json<TrashedOut>, ApiError> {
    let (store, id) = locate(&d, &given, Need::Read)?;
    let s2 = store.clone();
    let plan = tokio::task::spawn_blocking(move || s2.pan.delete_plan(&id))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    Ok(Json(trashed_out(&d, &store.entry.id, plan)))
}

#[utoipa::path(get, path = "/pan/{org}/{store}/trash", tag = "media", params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both")),
    responses((status = 200, body = Vec<TrashedOut>, description = "What is in this store's trash, oldest first."), (status = 404, body = ErrorBody)))]
async fn store_trash(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
) -> Result<Json<Vec<TrashedOut>>, ApiError> {
    let store = store_named(&d, Some(&store_id), Need::Read)?;
    let list = store.pan.trash_list().map_err(map_err)?;
    Ok(Json(list.into_iter().map(|t| trashed_out(&d, &store.entry.id, t)).collect()))
}

#[utoipa::path(post, path = "/pan/trash/{id}/restore", tag = "media", params(("id" = String, Path, description = "<pan/Image/x>, <pan/Video/x> or the bare id of something in a store's trash")),
    responses((status = 200, body = RestoredOut, description = "Restored: its files, its statements and its search entries are back as they were. Links to sets that no longer exist are listed, not repaired."), (status = 404, body = ErrorBody), (status = 400, body = ErrorBody)))]
async fn restore_trashed(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
) -> Result<Json<RestoredOut>, ApiError> {
    let id = bare_id(&given);
    let mut holders = Vec::new();
    for s in &d.stores {
        if s.pan.trash_get(&id).map_err(map_err)?.is_some() {
            holders.push(s.clone());
        }
    }
    let store = match holders.len() {
        0 => return Err(ApiError::new(StatusCode::NOT_FOUND, format!("not found in any store's trash: {given}"))),
        1 => holders.remove(0),
        n => return Err(ApiError::new(StatusCode::BAD_REQUEST, format!("{given} is in the trash of {n} stores — ambiguous"))),
    };
    gate(&d, &store, Need::Write)?;
    let s2 = store.clone();
    let r = tokio::task::spawn_blocking(move || {
        let r = s2.pan.trash_restore(&id)?;
        s2.pan.flush()?;
        Ok::<_, anyhow::Error>(r)
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_err)?;
    Ok(Json(RestoredOut {
        id: r.id,
        store: store.entry.id.clone(),
        files: r.files,
        statements: r.statements,
        vectors: r.vectors,
        missing_sets: r.missing_sets,
    }))
}

#[utoipa::path(get, path = "/pan/media/{id}/facts", tag = "media", params(("id" = String, Path)),
    responses((status = 200, body = FactsResponse), (status = 404, body = ErrorBody)))]
async fn get_facts(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
) -> Result<Json<FactsResponse>, ApiError> {
    let (store, id) = locate(&d, &given, Need::Read)?;
    let facts = store.pan.facts_for(&id).map_err(map_err)?;
    let iri = store
        .pan
        .subject_for(&id)
        .map_err(map_err)?
        .map(|n| n.into_string())
        .unwrap_or_default();
    Ok(Json(FactsResponse {
        id: media_iri_bracket(&store.pan, &iri),
        store: store.entry.id.clone(),
        facts: facts.into_iter().collect(),
    }))
}

#[utoipa::path(get, path = "/pan/media/{id}/state", tag = "media", params(("id" = String, Path)),
    responses((status = 200, body = StateResponse), (status = 404, body = ErrorBody)))]
async fn get_state(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
) -> Result<Json<StateResponse>, ApiError> {
    let (store, id) = locate(&d, &given, Need::Read)?;
    let st: MediaState = store
        .pan
        .state_for(&id)
        .map_err(map_err)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("id not found: {given}")))?;
    let present = |link: &str| -> Vec<String> {
        st.enrichment
            .iter()
            .find(|(l, _)| l == link)
            .map(|(_, m)| m.clone())
            .unwrap_or_default()
    };
    let mut stages_out = HashMap::new();
    for stage in stages::STAGES {
        let link = stages::link_for(stage).unwrap_or_default();
        let models = present(link);
        let status = match d.cfg.models.get(stage) {
            None => StageStatus {
                status: if models.is_empty() {
                    "off".into()
                } else {
                    "done".into()
                },
                models,
                error: None,
                terminal: None,
            },
            Some(ep) if !ep.enabled => StageStatus {
                status: if models.iter().any(|m| *m == ep.label()) {
                    "done".into()
                } else {
                    "off".into()
                },
                models,
                error: None,
                terminal: None,
            },
            Some(ep) => {
                if models.iter().any(|m| *m == ep.label()) {
                    StageStatus {
                        status: "done".into(),
                        models,
                        error: None,
                        terminal: None,
                    }
                } else if let Some(a) = d.last_attempt(&store.entry.id, &id, stage) {
                    StageStatus {
                        status: "holding".into(),
                        models,
                        error: Some(a.error),
                        terminal: Some(a.terminal),
                    }
                } else {
                    StageStatus {
                        status: "pending".into(),
                        models,
                        error: None,
                        terminal: None,
                    }
                }
            }
        };
        stages_out.insert(stage.to_string(), status);
    }
    Ok(Json(StateResponse {
        id: media_iri_bracket(&store.pan, &st.iri),
        iri: st.iri,
        store: store.entry.id.clone(),
        media_type: st.media_type,
        created_date: st.created_date,
        enrichment_complete_date: st.enrichment_complete_date,
        thumbnail: st.thumbnail,
        stages: stages_out,
    }))
}

#[utoipa::path(post, path = "/pan/query", tag = "query", request_body = QueryBody,
    responses((status = 200, description = "W3C sparql-results+json (SELECT/ASK) or N-Triples (CONSTRUCT/DESCRIBE)"), (status = 400, body = ErrorBody)))]
async fn query(State(d): State<Shared>, Json(body): Json<QueryBody>) -> Result<Response, ApiError> {
    let store = store_named(&d, body.store.as_deref(), Need::Read)?;
    run_sparql_on(store, &body.query).await
}

#[utoipa::path(get, path = "/pan/{org}/{store}/images", tag = "query",
    params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both"),
           ("since" = Option<String>, Query, description = "RFC3339 with a zone; the X-Pan-Snapshot / snapshot of the previous call. Absent: every image carrying pan:updatedDate.")),
    responses((status = 200, body = ChangesResponse, description = "Images whose file was written at or after since, oldest first, with current rating and flags. Cleared marks are rows with the defaults. gzip and zstd when Accept-Encoding asks."), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn store_images_changed(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let store = store_named(&d, Some(&store_id), Need::Read)?;
    let since = q.get("since").cloned();
    let s = store.clone();
    let (snapshot, rows) = tokio::task::spawn_blocking(move || s.pan.updated_since(since.as_deref()))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let body = ChangesResponse {
        snapshot: snapshot.clone(),
        store: store.entry.id.clone(),
        images: rows
            .into_iter()
            .map(|r| ChangedImageOut {
                id: media_iri_bracket(&store.pan, &r.iri),
                updated_date: r.updated_date,
                rating: r.rating,
                is_picked: r.is_picked,
                is_rejected: r.is_rejected,
            })
            .collect(),
    };
    let mut resp = Json(body).into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-pan-snapshot"),
        header::HeaderValue::from_str(&snapshot)
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
    );
    Ok(resp)
}

/// SPARQL 1.1 Protocol, per store — what git-lex and Syrinx federate to.
/// GET `?query=` · POST `application/sparql-query` (raw) ·
/// POST `application/x-www-form-urlencoded` (`query=`). Results as
/// `application/sparql-results+json` (SELECT/ASK) or N-Triples.
#[utoipa::path(post, path = "/pan/{org}/{store}/sparql", tag = "query",
    params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both")),
    request_body(content = String, content_type = "application/sparql-query"),
    responses((status = 200, description = "W3C sparql-results+json or N-Triples"), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn store_sparql_post(
    State(d): State<Shared>,
    StoreKey(id): StoreKey,
    headers: axum::http::HeaderMap,
    body: String,
) -> Result<Response, ApiError> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let sparql = if ct.starts_with("application/x-www-form-urlencoded") {
        form_query(&body).ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "form body has no query= field".into(),
            )
        })?
    } else {
        body
    };
    run_sparql(&d, &id, &sparql).await
}

#[utoipa::path(get, path = "/pan/{org}/{store}/sparql", tag = "query",
    params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both"), ("query" = String, Query, description = "the SPARQL query")),
    responses((status = 200, description = "W3C sparql-results+json or N-Triples"), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn store_sparql_get(
    State(d): State<Shared>,
    StoreKey(id): StoreKey,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let sparql = q
        .get("query")
        .cloned()
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "missing ?query=".into()))?;
    run_sparql(&d, &id, &sparql).await
}

fn form_query(body: &str) -> Option<String> {
    for pair in body.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == "query" {
            return urlencoding_decode(v);
        }
    }
    None
}

fn urlencoding_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let h = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
                out.push(u8::from_str_radix(h, 16).ok()?);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

async fn run_sparql(d: &Daemon, id: &str, sparql: &str) -> Result<Response, ApiError> {
    let store = d
        .store_for(Some(id))
        .map_err(|e| ApiError::new(StatusCode::NOT_FOUND, format!("{e:#}")))?;
    gate(d, &store, Need::Read)?;
    run_sparql_on(store, sparql).await
}

async fn run_sparql_on(store: Arc<super::StoreHandle>, sparql: &str) -> Result<Response, ApiError> {
    // The query runs on a blocking thread and this handler waits for it.
    // When the caller goes away the server drops this handler, the guard
    // drops with it, and the query stops at its next step. Run on the
    // handler's own thread, nothing could stop the query and it would
    // hold one of the server's workers.
    //
    // It waits its turn first (`QUERIES_AT_ONCE` per store). A caller that
    // goes away while waiting gives up its place the same way, and the turn
    // is held until the answer is serialized, since that is where the
    // memory is.
    let turn = store
        .queries
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let stop = oxigraph::sparql::CancellationToken::new();
    let _guard = CancelOnDrop(stop.clone());
    let sparql = sparql.to_string();
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        let (results, _left) = store.pan.ask(&sparql, Some(stop)).map_err(map_err)?;
        serialize_results(results)
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

/// Cancels a query when the handler waiting on it is dropped.
struct CancelOnDrop(oxigraph::sparql::CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn serialize_results(results: crate::QueryResults) -> Result<Response, ApiError> {
    use oxigraph::sparql::results::{QueryResultsFormat, QueryResultsSerializer};
    let ser = QueryResultsSerializer::from_format(QueryResultsFormat::Json);
    let internal = |e: String| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e);
    match results {
        crate::QueryResults::Solutions(solutions) => {
            let mut w = ser
                .serialize_solutions_to_writer(Vec::new(), solutions.variables().to_vec())
                .map_err(|e| internal(format!("serialize results: {e}")))?;
            for sol in solutions {
                let sol = sol.map_err(|e| internal(format!("read solution: {e}")))?;
                w.serialize(&sol)
                    .map_err(|e| internal(format!("serialize solution: {e}")))?;
            }
            let buf = w
                .finish()
                .map_err(|e| internal(format!("finish results: {e}")))?;
            Ok((
                [(header::CONTENT_TYPE, "application/sparql-results+json")],
                buf,
            )
                .into_response())
        }
        crate::QueryResults::Boolean(b) => {
            let buf = ser
                .serialize_boolean_to_writer(Vec::new(), b)
                .map_err(|e| internal(format!("serialize boolean: {e}")))?;
            Ok((
                [(header::CONTENT_TYPE, "application/sparql-results+json")],
                buf,
            )
                .into_response())
        }
        crate::QueryResults::Graph(triples) => {
            let mut w = oxigraph::io::RdfSerializer::from_format(oxigraph::io::RdfFormat::NTriples)
                .for_writer(Vec::new());
            for t in triples {
                let t = t.map_err(|e| internal(format!("read triple: {e}")))?;
                w.serialize_triple(t.as_ref())
                    .map_err(|e| internal(format!("serialize triple: {e}")))?;
            }
            let buf = w
                .finish()
                .map_err(|e| internal(format!("finish graph: {e}")))?;
            Ok(([(header::CONTENT_TYPE, "application/n-triples")], buf).into_response())
        }
    }
}

/// The joint-embedding stage search uses when no index is named: `embed`
/// while it is on, else `embed-8b` while that is on (per goodlux, the 8B
/// replaces the 2B once the 2B is switched off); with neither on, the first
/// of the two that is configured.
fn default_embed_stage(d: &Daemon) -> Option<&'static str> {
    default_embed_stage_of(&d.cfg.models)
}

fn default_embed_stage_of(
    models: &std::collections::BTreeMap<String, super::config::ModelEndpoint>,
) -> Option<&'static str> {
    let pair = [stages::STAGE_EMBED, stages::STAGE_EMBED_8B];
    pair.into_iter()
        .find(|s| models.get(*s).is_some_and(|m| m.enabled))
        .or_else(|| pair.into_iter().find(|s| models.contains_key(*s)))
}

/// The index a store searches when none is named: the default embedding
/// stage's model (indexes are named by model); the store's own index_id
/// when no embed stage is configured.
fn default_index(d: &Daemon, store: &super::StoreHandle) -> String {
    default_embed_stage(d)
        .and_then(|s| d.cfg.models.get(s))
        .map(|m| m.label())
        .unwrap_or_else(|| store.pan.cfg.index_id.clone())
}

/// The stages whose model embeds a text into the space its images are in.
const TEXT_STAGES: [&str; 3] = [stages::STAGE_EMBED, stages::STAGE_EMBED_8B, stages::STAGE_SIGLIP];

/// The query vector for a search by text: the text and no image, sent to
/// the endpoint whose model built `index`, so the query is in that index's
/// space. An index no text model built (pixels-only vectors, faces) is
/// refused, not searched with another model's vector. With no index named
/// it is the default embedding stage's endpoint ([`default_embed_stage`]).
/// One line in the call log, stage `search`.
async fn embed_text(
    d: &Daemon,
    store: &super::StoreHandle,
    text: &str,
    index: Option<&str>,
) -> Result<Vec<f32>, ApiError> {
    let stage = match index {
        None => default_embed_stage(d).unwrap_or(stages::STAGE_EMBED),
        Some(ix) => TEXT_STAGES
            .into_iter()
            .find(|s| d.cfg.models.get(*s).map(|m| m.label()).as_deref() == Some(ix))
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    format!("index {ix} has no text model in config.yml; search it by vector or like"),
                )
            })?,
    };
    let ep = d
        .cfg
        .models
        .get(stage)
        .filter(|m| m.enabled)
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("search by text needs the {stage} endpoint in config.yml, and it is not configured"),
            )
        })?;
    let meter = Meter::new();
    d.counters
        .model_calls
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let result = d.client.embed_text(&ep.target(), text, &meter).await;
    if let Some(m) = meter.take() {
        let error = result.as_ref().err().map(|e| e.to_string());
        d.calls.record(&CallLine {
            time: CallLine::now(),
            store: &store.entry.id,
            id: "",
            stage: "search",
            model: &ep.model,
            url: &m.url,
            request_bytes: m.request_bytes,
            status: m.status,
            latency_ms: m.latency_ms,
            response_bytes: m.response_bytes,
            outcome: if result.is_ok() { "answered" } else { "failed" },
            error: error.as_deref(),
            finish_reason: None,
            prompt_tokens: None,
            completion_tokens: None,
        });
    }
    match result {
        Ok(v) => Ok(v.vector),
        Err(CallError::Transient(m)) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("the embed server did not answer: {m}"),
        )),
        Err(CallError::Terminal(m)) => Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            format!("the embed server refused the text: {m}"),
        )),
    }
}

#[utoipa::path(post, path = "/pan/search", tag = "query", request_body = SearchBody,
    responses((status = 200, body = SearchResponse), (status = 400, body = ErrorBody),
              (status = 404, body = ErrorBody), (status = 503, body = ErrorBody)))]
async fn search(
    State(d): State<Shared>,
    headers: axum::http::HeaderMap,
    Json(body): Json<SearchBody>,
) -> Result<Json<SearchResponse>, ApiError> {
    let given = [body.vector.is_some(), body.like.is_some(), body.text.is_some()]
        .iter()
        .filter(|b| **b)
        .count();
    if given != 1 {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "send exactly one of vector, like (a stored image's id) or text".into(),
        ));
    }
    let like_id = body.like.as_deref().map(bare_id);
    let store = match (&body.store, &like_id) {
        (None, Some(id)) => {
            let store = d.locate(id).map_err(map_err)?.ok_or_else(|| {
                ApiError::new(
                    StatusCode::NOT_FOUND,
                    format!("id not found: {}", body.like.as_deref().unwrap_or("")),
                )
            })?;
            gate(&d, &store, Need::Read)?;
            store
        }
        _ => store_named(&d, body.store.as_deref(), Need::Read)?,
    };
    let video_index = || -> Result<String, ApiError> {
        d.cfg.models.get(stages::STAGE_VIDEO).map(|m| m.label()).ok_or_else(|| {
            ApiError::new(StatusCode::BAD_REQUEST, "no video-embed stage is configured, so there is no video index".into())
        })
    };
    // The indexes to search, in the order a `like` id's own vector is
    // looked for.
    let indexes: Vec<String> = match body.kind.as_deref().unwrap_or("image") {
        "image" => vec![body.index.clone().unwrap_or_else(|| default_index(&d, &store))],
        "video" => vec![match body.index.clone() {
            Some(ix) => ix,
            None => video_index()?,
        }],
        "any" => {
            if body.index.is_some() {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "kind any searches the image and the video index; leave index out".into(),
                ));
            }
            // The video index is in the 2B embedder's space; the image index
            // can be searched beside it only while that is the default.
            if default_embed_stage(&d) != Some(stages::STAGE_EMBED) {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "kind any needs the image index in the video index's space, and the default image index is {}; search kind image and kind video separately",
                        default_index(&d, &store)
                    ),
                ));
            }
            vec![default_index(&d, &store), video_index()?]
        }
        other => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("kind must be image, video or any, not {other}"),
            ))
        }
    };
    let k = body.k.unwrap_or(10);
    if body.rerank.is_some() && body.text.is_none() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "rerank needs a text query".into()));
    }
    if let Some(t) = body.rerank.as_ref().and_then(|r| r.image_tokens) {
        if !(64..=1280).contains(&t) {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "rerank image_tokens must be 64 to 1280".into()));
        }
    }
    let rerank_ep = match &body.rerank {
        Some(_) => Some(d.cfg.rerank.clone().ok_or_else(|| {
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "rerank needs a `rerank:` block in config.yml, and there is none".into())
        })?),
        None => None,
    };
    let prefer_axes: Vec<String> = match &body.prefer {
        Some(p) => {
            let axes = if p.axes.is_empty() { vec!["punctum".to_string()] } else { p.axes.clone() };
            let weight = p.weight.unwrap_or(0.3);
            if !(0.0..=1.0).contains(&weight) {
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "prefer.weight is 0 to 1".into()));
            }
            if !safe_name(&p.judge) || p.judge.matches('/').count() != 1 || !axes.iter().all(|a| safe_name(a) && !a.contains('/')) {
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "prefer.judge is org/store and each axis a plain name".into()));
            }
            axes
        }
        None => vec![],
    };
    let wanted = candidate_count(k, body.rerank.as_ref(), body.prefer.as_ref());
    let query_text = body.text.clone();
    let vector: Vec<f32> = if let Some(v) = body.vector {
        v
    } else if let Some(id) = &like_id {
        let s = store.clone();
        let (id2, ixs) = (id.clone(), indexes.clone());
        tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Vec<f32>>> {
            for ix in &ixs {
                if let Some(v) = s.pan.stored_vector(&id2, ix)? {
                    return Ok(Some(v));
                }
            }
            Ok(None)
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("{} has no vector in index {} yet", body.like.as_deref().unwrap_or(""), indexes.join(" or ")),
            )
        })?
    } else {
        // The image index decides the text model; a video index shares
        // the default embedder's space.
        let named = match body.kind.as_deref() {
            None | Some("image") => body.index.as_deref(),
            _ => None,
        };
        embed_text(&d, &store, body.text.as_deref().unwrap_or(""), named).await?
    };
    let searched = indexes[0].clone();
    let where_clause = body.r#where;
    let s = store.clone();
    let hits = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(String, String, Hit)>> {
        // One search per index; the spaces are the same, so the scores
        // compare and the best k of all of them are the answer.
        let mut hits = Vec::new();
        for index in &indexes {
            // Searching both, an index with no vectors yet (no video
            // embedded so far) has nothing to add; asked for alone, it is
            // the error it always was.
            if indexes.len() > 1 && !s.pan.has_index(index)? {
                continue;
            }
            hits.extend(s.pan.search(&where_clause, &vector, wanted, index, like_id.as_deref())?);
        }
        if indexes.len() > 1 {
            hits.sort_by(|a, b| b.score.total_cmp(&a.score));
            hits.truncate(wanted);
        }
        // (bare id, full IRI, hit)
        let mut out = Vec::with_capacity(hits.len());
        for h in hits {
            let iri = s
                .pan
                .subject_for(&h.id)?
                .map(|n| n.into_string())
                .unwrap_or(h.id.clone());
            out.push((
                h.id.clone(),
                iri.clone(),
                Hit {
                    id: media_iri_bracket(&s.pan, &iri),
                    score: h.score,
                    relevance: None,
                    preference: None,
                    axes: None,
                    unscored: false,
                },
            ));
        }
        Ok(out)
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_err)?;

    if rerank_ep.is_none() && body.prefer.is_none() {
        return Ok(Json(SearchResponse { hits: hits.into_iter().map(|(_, _, h)| h).collect(), index: searched }));
    }
    let mut hits = hits;
    let n = hits.len();
    for (i, (_, _, h)) in hits.iter_mut().enumerate() {
        h.relevance = Some(rank_relevance(i, n));
    }

    if let (Some(ep), Some(query)) = (&rerank_ep, &query_text) {
        let s = store.clone();
        let ids: Vec<String> = hits.iter().map(|(id, _, _)| id.clone()).collect();
        let docs = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(Vec<u8>, String)>> {
            ids.iter()
                .map(|id| {
                    let (path, media_type) = s.pan.media_file(id)?;
                    Ok((std::fs::read(&path)?, media_type))
                })
                .collect()
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
        let meter = Meter::new();
        d.counters.model_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let target = super::client::Target { url: ep.url.clone(), auth: None };
        let instruction = body.rerank.as_ref().and_then(|r| r.instruction.as_deref());
        let image_tokens = body.rerank.as_ref().and_then(|r| r.image_tokens);
        let result = d.client.rerank(&target, query, instruction, image_tokens, &docs, &meter).await;
        if let Some(m) = meter.take() {
            let error = result.as_ref().err().map(|e| e.to_string());
            d.calls.record(&CallLine {
                time: CallLine::now(),
                store: &store.entry.id,
                id: "",
                stage: "rerank",
                model: &ep.model,
                url: &m.url,
                request_bytes: m.request_bytes,
                status: m.status,
                latency_ms: m.latency_ms,
                response_bytes: m.response_bytes,
                outcome: if result.is_ok() { "answered" } else { "failed" },
                error: error.as_deref(),
                finish_reason: None,
                prompt_tokens: None,
                completion_tokens: None,
            });
        }
        let (scores, answer) = result.map_err(|e| match e {
            CallError::Transient(m) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, format!("the reranker did not answer: {m}")),
            CallError::Terminal(m) => ApiError::new(StatusCode::BAD_GATEWAY, format!("the reranker refused: {m}")),
        })?;
        if let Some(said) = answer.get("model").and_then(|m| m.as_str()) {
            if super::config::label_of(said) != super::config::label_of(&ep.model) {
                return Err(ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    format!("the reranker answered as {said}, config.yml names {}", ep.model),
                ));
            }
        }
        for ((_, _, h), sc) in hits.iter_mut().zip(scores) {
            h.relevance = Some(sc);
        }
    }

    if let Some(p) = &body.prefer {
        let weight = p.weight.unwrap_or(0.3);
        let authorization = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
        let iris: Vec<String> = hits.iter().map(|(_, iri, _)| iri.clone()).collect();
        let scores = judge_percentiles(&d, &p.judge, &prefer_axes, &iris, authorization).await?;
        for (_, iri, h) in hits.iter_mut() {
            let axes = scores.get(iri.as_str()).cloned().unwrap_or_default();
            let pref = if axes.is_empty() {
                h.unscored = true;
                0.5
            } else {
                axes.values().sum::<f32>() / axes.len() as f32
            };
            h.preference = Some(pref);
            h.axes = Some(axes);
            h.score = fuse(h.relevance.unwrap_or(0.0), pref, weight);
        }
    } else {
        for (_, _, h) in hits.iter_mut() {
            h.score = h.relevance.unwrap_or(h.score);
        }
    }
    let mut hits: Vec<Hit> = hits.into_iter().map(|(_, _, h)| h).collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits.truncate(k);
    Ok(Json(SearchResponse { hits, index: searched }))
}

/// Which face index to search when the caller names none: the configured
/// face stage's model label, else the one index that is not the embed index.
fn default_face_index(d: &Daemon) -> Option<String> {
    d.cfg.models.get(stages::STAGE_FACE).map(|m| m.label())
}

#[utoipa::path(get, path = "/pan/faces/{id}/similar", tag = "query",
    params(("id" = String, Path, description = "a Face record: <pan/Face/x> or bare id"),
           ("k" = Option<usize>, Query, description = "how many hits; default 10"),
           ("store" = Option<String>, Query, description = "the store holding the face; default: whichever store has it"),
           ("index" = Option<String>, Query, description = "face index name; default the configured face model")),
    responses((status = 200, body = SimilarFacesResponse), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn similar_faces(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<SimilarFacesResponse>, ApiError> {
    let face_id = bare_id(&given);
    let k: usize = match q.get("k") {
        None => 10,
        Some(v) => v.parse().map_err(|_| {
            ApiError::new(StatusCode::BAD_REQUEST, format!("k must be a number, not {v:?}"))
        })?,
    };
    let Some(index) = q
        .get("index")
        .cloned()
        .or_else(|| default_face_index(&d))
    else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "no face stage is configured and no index was named".into(),
        ));
    };
    // The store: named, or the one whose graph lists this face.
    let mut store = None;
    let candidates: Vec<Arc<super::StoreHandle>> = match q.get("store") {
        Some(name) => vec![store_named(&d, Some(name), Need::Read)?],
        None => d.stores.iter().filter(|s| d.may_read(s)).cloned().collect(),
    };
    let mut owner: Option<(String, String)> = None;
    for s in candidates {
        let s2 = s.clone();
        let fid = face_id.clone();
        if let Some(found) = tokio::task::spawn_blocking(move || s2.pan.image_of_face(&fid))
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(map_err)?
        {
            owner = Some(found);
            store = Some(s);
            break;
        }
    }
    let (Some(store), Some((image_iri, face_iri))) = (store, owner) else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("no face {given} in any store"),
        ));
    };
    let s = store.clone();
    let (fid, ix) = (face_id.clone(), index.clone());
    let hits = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Vec<FaceHit>>> {
        let Some(vector) = s.pan.stored_vector(&fid, &ix)? else {
            return Ok(None);
        };
        let found = s.pan.search("", &vector, k, &ix, Some(&fid))?;
        let mut out = Vec::with_capacity(found.len());
        for h in found {
            let Some((img, face)) = s.pan.image_of_face(&h.id)? else {
                continue;
            };
            out.push(FaceHit {
                face: media_iri_bracket(&s.pan, &face),
                image: media_iri_bracket(&s.pan, &img),
                score: h.score,
            });
        }
        Ok(Some(out))
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_err)?
    .ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("{given} has no vector in index {index}"),
        )
    })?;
    Ok(Json(SimilarFacesResponse {
        face: media_iri_bracket(&store.pan, &face_iri),
        image: media_iri_bracket(&store.pan, &image_iri),
        store: store.entry.id.clone(),
        index,
        hits,
    }))
}

// ── ImageSets (issue #4; pan.ttl 0.4.2) ─────────────────────────────────────

fn imageset_out(
    store: &Arc<super::StoreHandle>,
    p: crate::ImageSet,
    media: Option<Vec<String>>,
) -> ImageSetResponse {
    ImageSetResponse {
        class: p.class.clone(),
        id: media_iri_bracket(&store.pan, &p.iri),
        iri: p.iri,
        store: store.entry.id.clone(),
        title: p.title,
        description: p.description,
        created_date: p.created_date,
        updated_date: p.updated_date,
        media,
    }
}

#[utoipa::path(get, path = "/pan/imagesets", tag = "imageset",
    responses((status = 200, body = Vec<ImageSetResponse>)))]
async fn imagesets(State(d): State<Shared>) -> Result<Json<Vec<ImageSetResponse>>, ApiError> {
    imagesets_in(&d, None).await
}

#[utoipa::path(get, path = "/pan/{org}/{store}/imagesets", tag = "imageset", params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both")),
    responses((status = 200, body = Vec<ImageSetResponse>), (status = 404, body = ErrorBody)))]
async fn store_imagesets(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
) -> Result<Json<Vec<ImageSetResponse>>, ApiError> {
    imagesets_in(&d, Some(&store_id)).await
}

#[utoipa::path(get, path = "/pan/{org}/{store}/embeddings", tag = "query",
    params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both"),
           ("index" = Option<String>, Query, description = "Index (embedding model) name; default the configured embed model"),
           ("since" = Option<String>, Query, description = "RFC3339 with a zone: only images whose embedding record was produced at or after this instant"),
           ("format" = Option<String>, Query, description = "ndjson (default), f32 or f16: the two binary forms are a stream of records [u8 id length][bare id, UTF-8][dim little-endian floats]")),
    responses((status = 200, description = "ndjson: application/x-ndjson, one line per image {\"id\": \"<pan/Image/x>\", \"vector\": [floats]}. f32/f16: application/octet-stream, X-Pan-Dtype float32|float16. All forms: X-Pan-Dim, X-Pan-Count (records to follow), X-Pan-Snapshot (the server's RFC3339 instant the copy was taken; send it back as the next ?since=). gzip and zstd when Accept-Encoding asks."),
              (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn store_embeddings(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let store = store_named(&d, Some(&store_id), Need::Read)?;
    let index = q
        .get("index")
        .cloned()
        .unwrap_or_else(|| default_index(&d, &store));
    let since = q.get("since").cloned();
    let format = q.get("format").map(|f| f.as_str()).unwrap_or("ndjson").to_string();
    if !["ndjson", "f32", "f16"].contains(&format.as_str()) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("format must be ndjson, f32 or f16, not {format}"),
        ));
    }
    // The instant the client sends back as its next ?since=. Taken BEFORE
    // the copy: a vector that lands between this instant and the copy is in
    // the copy and comes again next time (harmless); taken after, a vector
    // landing between the copy and the instant would never come at all.
    let snapshot_at = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let s = store.clone();
    let ix = index.clone();
    // The snapshot is taken under the index lock and released before the
    // first byte goes out, so a reader on a slow link never stalls search.
    // With ?since=, only the vectors added since are read out of the index.
    let rows = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        match since.as_deref() {
            Some(c) => s.pan.vectors_since(&ix, c),
            None => s.pan.all_vectors(&ix),
        }
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| {
        let m = e.to_string();
        if m.contains("RFC3339") {
            ApiError::new(StatusCode::BAD_REQUEST, m)
        } else {
            map_err(e)
        }
    })?;
    let Some(rows) = rows else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("store {store_id} has no index {index} (no vectors yet)"),
        ));
    };
    let count = rows.ids.len();
    let dim = rows.dim;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(16);
    let s = store.clone();
    let fmt = format.clone();
    tokio::task::spawn_blocking(move || {
        #[derive(Serialize)]
        struct Row<'a> {
            id: String,
            vector: &'a [f32],
        }
        // Records are sent in chunks, not one by one: 64 rows is ~0.5 MB
        // of f32, a sensible write.
        const CHUNK_ROWS: usize = 64;
        let mut chunk: Vec<u8> = Vec::with_capacity(CHUNK_ROWS * (dim * 12 + 64));
        let mut in_chunk = 0usize;
        for (i, id) in rows.ids.iter().enumerate() {
            let vector = &rows.data[i * dim..(i + 1) * dim];
            match fmt.as_str() {
                "ndjson" => {
                    let iri = s
                        .pan
                        .subject_for(id)
                        .ok()
                        .flatten()
                        .map(|n| n.into_string())
                        .unwrap_or_else(|| id.clone());
                    // A typed row, not a json! value: the floats are written
                    // as f32 (nine digits), not widened to f64 (seventeen).
                    let row = Row {
                        id: media_iri_bracket(&s.pan, &iri),
                        vector,
                    };
                    if serde_json::to_writer(&mut chunk, &row).is_err() {
                        break;
                    }
                    chunk.push(b'\n');
                }
                "f32" => {
                    chunk.push(id.len() as u8);
                    chunk.extend_from_slice(id.as_bytes());
                    for v in vector {
                        chunk.extend_from_slice(&v.to_le_bytes());
                    }
                }
                _ => {
                    chunk.push(id.len() as u8);
                    chunk.extend_from_slice(id.as_bytes());
                    for v in vector {
                        chunk.extend_from_slice(&half::f16::from_f32(*v).to_le_bytes());
                    }
                }
            }
            in_chunk += 1;
            if in_chunk == CHUNK_ROWS {
                if tx
                    .blocking_send(Ok(axum::body::Bytes::copy_from_slice(&chunk)))
                    .is_err()
                {
                    return; // the reader went away
                }
                chunk.clear();
                in_chunk = 0;
            }
        }
        if !chunk.is_empty() {
            let _ = tx.blocking_send(Ok(axum::body::Bytes::copy_from_slice(&chunk)));
        }
    });
    let body = axum::body::Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    let (content_type, dtype) = match format.as_str() {
        "ndjson" => ("application/x-ndjson", "float32-as-text"),
        "f32" => ("application/octet-stream", "float32"),
        _ => ("application/octet-stream", "float16"),
    };
    Ok((
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::HeaderName::from_static("x-pan-dim"), dim.to_string()),
            (header::HeaderName::from_static("x-pan-count"), count.to_string()),
            (header::HeaderName::from_static("x-pan-dtype"), dtype.to_string()),
            (header::HeaderName::from_static("x-pan-snapshot"), snapshot_at),
        ],
        body,
    )
        .into_response())
}

/// The most ids one `POST /vectors` may ask for.
const VECTORS_MAX_IDS: usize = 10_000;

#[derive(Deserialize, ToSchema)]
pub struct VectorsBody {
    /// Index (embedding model) name; default the configured embed model.
    #[serde(default)]
    pub index: Option<String>,
    /// The images, `<pan/Image/x>` or bare ids; at most 10,000.
    pub ids: Vec<String>,
    /// ndjson, f32 or f16 (default f16), the same records as GET /embeddings.
    #[serde(default)]
    pub format: Option<String>,
}

#[utoipa::path(post, path = "/pan/{org}/{store}/vectors", tag = "query",
    params(("org" = String, Path, description = "the store's org"), ("store" = String, Path, description = "the store's name")),
    request_body = VectorsBody,
    responses((status = 200, description = "The vectors of the ids asked for, in the order asked, in GET /embeddings' record format. An id with no vector is left out: X-Pan-Count says how many records follow, X-Pan-Missing how many ids were left out."),
              (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn store_vectors(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    Json(body): Json<VectorsBody>,
) -> Result<Response, ApiError> {
    let store = store_named(&d, Some(&store_id), Need::Read)?;
    let index = body.index.clone().unwrap_or_else(|| default_index(&d, &store));
    let format = body.format.clone().unwrap_or_else(|| "f16".into());
    if !["ndjson", "f32", "f16"].contains(&format.as_str()) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, format!("format must be ndjson, f32 or f16, not {format}")));
    }
    if body.ids.len() > VECTORS_MAX_IDS {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("{} ids asked for; at most {VECTORS_MAX_IDS} per call. For the whole index, GET /embeddings.", body.ids.len()),
        ));
    }
    let s = store.clone();
    let ix = index.clone();
    let ids = body.ids;
    let found = tokio::task::spawn_blocking(move || s.pan.vectors_for(&ix, &ids))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    let Some((rows, missing)) = found else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, format!("store {store_id} has no index {index} (no vectors yet)")));
    };
    let dim = rows.dim;
    let mut out: Vec<u8> = Vec::with_capacity(rows.ids.len() * (dim * 4 + 16));
    for (i, id) in rows.ids.iter().enumerate() {
        let vector = &rows.data[i * dim..(i + 1) * dim];
        match format.as_str() {
            "ndjson" => {
                #[derive(Serialize)]
                struct Row<'a> {
                    id: String,
                    vector: &'a [f32],
                }
                let iri = store.pan.subject_for(id).ok().flatten().map(|n| n.into_string()).unwrap_or_else(|| id.clone());
                serde_json::to_writer(&mut out, &Row { id: media_iri_bracket(&store.pan, &iri), vector })
                    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                out.push(b'\n');
            }
            "f32" => {
                out.push(id.len() as u8);
                out.extend_from_slice(id.as_bytes());
                for v in vector {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            _ => {
                out.push(id.len() as u8);
                out.extend_from_slice(id.as_bytes());
                for v in vector {
                    out.extend_from_slice(&half::f16::from_f32(*v).to_le_bytes());
                }
            }
        }
    }
    let (content_type, dtype) = match format.as_str() {
        "ndjson" => ("application/x-ndjson", "float32-as-text"),
        "f32" => ("application/octet-stream", "float32"),
        _ => ("application/octet-stream", "float16"),
    };
    Ok((
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::HeaderName::from_static("x-pan-dim"), dim.to_string()),
            (header::HeaderName::from_static("x-pan-count"), rows.ids.len().to_string()),
            (header::HeaderName::from_static("x-pan-missing"), missing.to_string()),
            (header::HeaderName::from_static("x-pan-dtype"), dtype.to_string()),
        ],
        out,
    )
        .into_response())
}

#[derive(Deserialize, ToSchema, Default)]
pub struct ScoreWhere {
    /// Score only the members of this ImageSet (`<pan/ImageSet/x>` or bare id).
    #[serde(default)]
    pub set_id: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct ScoreSlices {
    /// The n images with the highest mean.
    #[serde(default)]
    pub top: usize,
    /// The n images whose mean is nearest 0.5, ties to the wider spread.
    #[serde(default)]
    pub gray_zone: usize,
    /// n images drawn uniformly from the rest.
    #[serde(default)]
    pub random: usize,
}

impl Default for ScoreSlices {
    fn default() -> Self {
        Self { top: 64, gray_zone: 128, random: 64 }
    }
}

#[derive(Deserialize, ToSchema)]
pub struct ScoreBody {
    /// One entry per index: its name and one weight row per head, each as
    /// long as the index's vectors. Every index has the same number of
    /// heads, in the same order.
    pub indexes: Vec<crate::ScoreIndex>,
    /// One bias per head.
    pub bias: Vec<f32>,
    /// Leave out images with pan:isRejected true. Default true.
    #[serde(default = "default_true")]
    pub exclude_rejected: bool,
    /// Further images to leave out (for example, ones already judged).
    #[serde(default)]
    pub exclude_ids: Vec<String>,
    #[serde(default)]
    pub r#where: ScoreWhere,
    /// Default top 64, gray_zone 128, random 64.
    #[serde(default)]
    pub slices: ScoreSlices,
    /// Also return every scored image as {id, mean, std, percentile}.
    #[serde(default)]
    pub include_all_scores: bool,
}

fn default_true() -> bool {
    true
}

#[utoipa::path(post, path = "/pan/{org}/{store}/score", tag = "query",
    params(("org" = String, Path, description = "the store's org"), ("store" = String, Path, description = "the store's name")),
    request_body = ScoreBody,
    responses((status = 200, body = crate::ScoreResult, description = "Every image scored by the caller's heads: head h is sigmoid(sum over indexes of weights·vector + bias[h]); each image gets the mean and population standard deviation of its heads and its percentile (rank of the mean among those scored, 0 to 1). Only the slices asked for come back, no image in two; nothing is stored."),
              (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn store_score(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    Json(body): Json<ScoreBody>,
) -> Result<Json<crate::ScoreResult>, ApiError> {
    let store = store_named(&d, Some(&store_id), Need::Read)?;
    let req = crate::ScoreRequest {
        indexes: body.indexes,
        bias: body.bias,
        exclude_rejected: body.exclude_rejected,
        exclude_ids: body.exclude_ids,
        set_id: body.r#where.set_id,
        top: body.slices.top,
        gray_zone: body.slices.gray_zone,
        random: body.slices.random,
        include_all_scores: body.include_all_scores,
    };
    let s = store.clone();
    let r = tokio::task::spawn_blocking(move || s.pan.score_store(&req))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| {
            let m = e.to_string();
            if m.starts_with("no such index") || m.contains("not found") {
                ApiError::new(StatusCode::NOT_FOUND, m)
            } else {
                ApiError::new(StatusCode::BAD_REQUEST, m)
            }
        })?;
    Ok(Json(r))
}

async fn imagesets_in(
    d: &Daemon,
    store_id: Option<&str>,
) -> Result<Json<Vec<ImageSetResponse>>, ApiError> {
    mediasets_in(d, &crate::imageset::IMAGESET, store_id).await
}

async fn mediasets_in(
    d: &Daemon,
    kind: &crate::imageset::SetKind,
    store_id: Option<&str>,
) -> Result<Json<Vec<ImageSetResponse>>, ApiError> {
    let store = store_named(&d, store_id, Need::Read)?;
    let sets = store.pan.mediaset_list(kind).map_err(map_err)?;
    Ok(Json(
        sets.into_iter()
            .map(|p| imageset_out(&store, p, None))
            .collect(),
    ))
}

#[utoipa::path(post, path = "/pan/imagesets", tag = "imageset",
    request_body(content = ImageSetCreateBody, description = "The set's description; nothing else is on a set"),
    responses((status = 201, body = ImageSetResponse), (status = 400, body = ErrorBody)))]
async fn create_imageset(
    State(d): State<Shared>,
    Json(body): Json<ImageSetCreateBody>,
) -> Result<(StatusCode, Json<ImageSetResponse>), ApiError> {
    create_imageset_in(&d, None, body).await
}

#[utoipa::path(post, path = "/pan/{org}/{store}/imagesets", tag = "imageset", params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both")),
    request_body(content = ImageSetCreateBody),
    responses((status = 201, body = ImageSetResponse), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn create_store_imageset(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    Json(body): Json<ImageSetCreateBody>,
) -> Result<(StatusCode, Json<ImageSetResponse>), ApiError> {
    create_imageset_in(&d, Some(&store_id), body).await
}

async fn create_imageset_in(
    d: &Daemon,
    store_id: Option<&str>,
    body: ImageSetCreateBody,
) -> Result<(StatusCode, Json<ImageSetResponse>), ApiError> {
    create_mediaset_in(d, &crate::imageset::IMAGESET, store_id, body).await
}

async fn create_mediaset_in(
    d: &Daemon,
    kind: &'static crate::imageset::SetKind,
    store_id: Option<&str>,
    body: ImageSetCreateBody,
) -> Result<(StatusCode, Json<ImageSetResponse>), ApiError> {
    let store = store_named(&d, store_id, Need::Write)?;
    let s2 = store.clone();
    let p = tokio::task::spawn_blocking(move || {
        let description = body.description.as_deref();
        // A caller that names the id gets that id; the
        // same checks as a file arriving with relatedToId=<pan/VideoSet/id>.
        let title = body.title.as_deref().map(str::trim).filter(|t| !t.is_empty());
        if title.is_some_and(|t| t.contains('\n') || t.contains('\r')) {
            return Err(anyhow::anyhow!(
                "invalid title: a title is one line. Put longer text in description. Nothing was created."
            ));
        }
        let made = match body.id.as_deref().map(str::trim).filter(|i| !i.is_empty()) {
            Some(id) => s2.pan.mediaset_create_with(kind, id, description),
            None => s2.pan.mediaset_create(kind, description),
        }?;
        match title {
            Some(t) => s2.pan.mediaset_set(kind, &made.id, None, Some(t), None),
            None => Ok(made),
        }
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_err)?;
    Ok((
        StatusCode::CREATED,
        Json(imageset_out(&store, p, Some(Vec::new()))),
    ))
}

#[utoipa::path(post, path = "/pan/{org}/{store}/rename-namespace", tag = "media", params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both")),
    request_body(content = RenameNamespaceBody, description = "Move every fact under one namespace IRI to another, in the graph and in each image's XMP"),
    responses((status = 200, body = RenameNamespaceResponse), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn rename_namespace(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    Json(body): Json<RenameNamespaceBody>,
) -> Result<Json<RenameNamespaceResponse>, ApiError> {
    let store = store_named(&d, Some(&store_id), Need::Write)?;
    let s2 = store.clone();
    let (from, to) = (body.from.clone(), body.to.clone());
    let r = tokio::task::spawn_blocking(move || s2.pan.rename_namespace(&from, &to))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    Ok(Json(RenameNamespaceResponse {
        store: store.entry.id.clone(),
        from: body.from,
        to: body.to,
        images: r.images,
        quads: r.quads,
    }))
}

#[utoipa::path(post, path = "/pan/{org}/{store}/retype-dates", tag = "media", params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both")),
    responses((status = 200, description = "Every date this store held as text is now xsd:dateTime, per property", body = RetypeDatesResponse), (status = 404, body = ErrorBody)))]
/// A date is an `xsd:dateTime` in the graph. A store written by an older
/// pand may hold a date read from a file's XMP as text while the same
/// date set through `/media/{id}/set` is typed, and the two sort apart.
/// This brings a store's existing values into line: the graph only, no file
/// is rewritten, and a second call changes nothing.
async fn retype_dates(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
) -> Result<Json<RetypeDatesResponse>, ApiError> {
    let store = store_named(&d, Some(&store_id), Need::Write)?;
    let s2 = store.clone();
    let r = tokio::task::spawn_blocking(move || s2.pan.retype_dates())
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    Ok(Json(RetypeDatesResponse {
        store: store.entry.id.clone(),
        properties: r
            .into_iter()
            .map(|p| RetypedDatesOut {
                property: p.property,
                retyped: p.retyped,
                already_typed: p.already_typed,
                unreadable: p.unreadable,
                unreadable_count: p.unreadable_count,
            })
            .collect(),
    }))
}

#[utoipa::path(post, path = "/pan/{org}/{store}/indexes/{name}/rebuild", tag = "query",
    params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both"), ("name" = String, Path, description = "Index name = the model label, e.g. buffalo-l or qwen3-vl-embedding-2b")),
    responses((status = 200, description = "The index was built again from the graph and the .npy files on disk and replaced the one in use", body = IndexRebuildResponse),
        (status = 400, description = "No such index name in the graph, or a vector file that cannot be read", body = ErrorBody),
        (status = 404, body = ErrorBody)))]
/// For an index file that is damaged (every write to it fails with "cannot be
/// read"): one call rebuilds it from the vectors that are already on disk.
/// Nothing is written to any index while it runs.
async fn rebuild_index(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    AxPath(parts): AxPath<HashMap<String, String>>,
) -> Result<Json<IndexRebuildResponse>, ApiError> {
    let name = parts.get("name").cloned().unwrap_or_default();
    let store = store_named(&d, Some(&store_id), Need::Write)?;
    let s2 = store.clone();
    let n2 = name.clone();
    let r = tokio::task::spawn_blocking(move || s2.pan.rebuild_index(&n2))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    Ok(Json(IndexRebuildResponse {
        store: store.entry.id.clone(),
        index: r.index,
        dim: r.dim,
        vectors: r.vectors,
        missing: r.missing,
        missing_sample: r.missing_sample,
        seconds: r.seconds,
    }))
}

fn locate_imageset(d: &Daemon, given: &str, need: Need) -> Result<(Arc<super::StoreHandle>, String), ApiError> {
    locate_mediaset(d, &crate::imageset::IMAGESET, given, need)
}

fn locate_mediaset(
    d: &Daemon,
    kind: &crate::imageset::SetKind,
    given: &str,
    need: Need,
) -> Result<(Arc<super::StoreHandle>, String), ApiError> {
    let id = bare_id(given);
    let store = d.locate_mediaset(kind, &id).map_err(map_err)?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("{} not found: {given}", kind.noun),
        )
    })?;
    gate(d, &store, need)?;
    Ok((store, id))
}

fn imageset_response(
    store: &Arc<super::StoreHandle>,
    id: &str,
) -> Result<ImageSetResponse, ApiError> {
    mediaset_response(store, &crate::imageset::IMAGESET, id)
}

fn mediaset_response(
    store: &Arc<super::StoreHandle>,
    kind: &crate::imageset::SetKind,
    id: &str,
) -> Result<ImageSetResponse, ApiError> {
    let p = store
        .pan
        .mediaset_get(kind, id)
        .map_err(map_err)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("{} not found: {id}", kind.noun)))?;
    let media = store
        .pan
        .mediaset_members(kind, id)
        .map_err(map_err)?
        .iter()
        .map(|iri| media_iri_bracket(&store.pan, iri))
        .collect();
    Ok(imageset_out(store, p, Some(media)))
}

#[utoipa::path(get, path = "/pan/imagesets/{id}", tag = "imageset", params(("id" = String, Path, description = "<pan/ImageSet/x>, full IRI, or bare id")),
    responses((status = 200, body = ImageSetResponse), (status = 404, body = ErrorBody)))]
async fn get_imageset(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
) -> Result<Json<ImageSetResponse>, ApiError> {
    let (store, id) = locate_imageset(&d, &given, Need::Read)?;
    imageset_response(&store, &id).map(Json)
}

#[utoipa::path(delete, path = "/pan/imagesets/{id}", tag = "imageset", params(("id" = String, Path, description = "<pan/ImageSet/x>, full IRI, or bare id")),
    responses((status = 200, body = ImageSetDeleted, description = "The set is gone: every member's pan:relatedToId to it removed from the graph and from the member's file, the set's node and file deleted. There is no undo."), (status = 404, body = ErrorBody)))]
async fn delete_imageset(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
) -> Result<Json<ImageSetDeleted>, ApiError> {
    delete_mediaset(&d, &crate::imageset::IMAGESET, &given).await
}

async fn delete_mediaset(
    d: &Daemon,
    kind: &'static crate::imageset::SetKind,
    given: &str,
) -> Result<Json<ImageSetDeleted>, ApiError> {
    let (store, id) = locate_mediaset(d, kind, given, Need::Write)?;
    let s2 = store.clone();
    let sid = id.clone();
    let unlinked = tokio::task::spawn_blocking(move || s2.pan.mediaset_delete(kind, &sid))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    Ok(Json(ImageSetDeleted {
        id: format!("<pan/{}/{id}>", kind.class),
        store: store.entry.id.clone(),
        unlinked: unlinked.iter().map(|iri| media_iri_bracket(&store.pan, iri)).collect(),
    }))
}

#[utoipa::path(post, path = "/pan/imagesets/{id}/add", tag = "imageset", params(("id" = String, Path)),
    request_body(content = ImageSetMemberBody, description = "The media to put in the set"),
    responses((status = 200, body = ImageSetResponse), (status = 404, body = ErrorBody)))]
async fn imageset_add(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    Json(body): Json<ImageSetMemberBody>,
) -> Result<Json<ImageSetResponse>, ApiError> {
    imageset_member(&d, &given, &body.media, true).await
}

#[utoipa::path(post, path = "/pan/imagesets/{id}/remove", tag = "imageset", params(("id" = String, Path)),
    request_body(content = ImageSetMemberBody, description = "The media to take out of the set"),
    responses((status = 200, body = ImageSetResponse), (status = 404, body = ErrorBody)))]
async fn imageset_remove(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    Json(body): Json<ImageSetMemberBody>,
) -> Result<Json<ImageSetResponse>, ApiError> {
    imageset_member(&d, &given, &body.media, false).await
}

async fn imageset_member(
    d: &Daemon,
    given: &str,
    media: &str,
    add: bool,
) -> Result<Json<ImageSetResponse>, ApiError> {
    mediaset_member(d, &crate::imageset::IMAGESET, given, media, add).await
}

async fn mediaset_member(
    d: &Daemon,
    kind: &'static crate::imageset::SetKind,
    given: &str,
    media: &str,
    add: bool,
) -> Result<Json<ImageSetResponse>, ApiError> {
    let (store, set_id) = locate_mediaset(d, kind, given, Need::Write)?;
    let media_id = bare_id(media);
    // The image must be in the SAME store as the set: a set never reaches
    // across stores.
    if store.pan.subject_for(&media_id).map_err(map_err)?.is_none() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("id not found in store {}: {media}", store.entry.id),
        ));
    }
    let s2 = store.clone();
    let sid = set_id.clone();
    tokio::task::spawn_blocking(move || {
        if add {
            s2.pan.mediaset_add(kind, &sid, &media_id)
        } else {
            s2.pan.mediaset_remove(kind, &sid, &media_id)
        }
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_err)?;
    mediaset_response(&store, kind, &set_id).map(Json)
}

// ── A set inside one named store. Two stores may each hold a set with the
// same id, so a bare set id can name several sets and the unscoped routes
// above answer "ambiguous"; these name the store. ──

#[utoipa::path(get, path = "/pan/{org}/{store}/imagesets/{id}", tag = "imageset", params(("org" = String, Path), ("store" = String, Path), ("id" = String, Path, description = "<pan/ImageSet/x>, full IRI, or bare id")),
    responses((status = 200, body = ImageSetResponse), (status = 404, body = ErrorBody)))]
async fn get_store_imageset(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    AxPath(path): AxPath<(String, String, String)>,
) -> Result<Json<ImageSetResponse>, ApiError> {
    let store = store_named(&d, Some(&store_id), Need::Read)?;
    imageset_response(&store, &bare_id(&path.2)).map(Json)
}

const SET_ADD_MAX: usize = 10_000;

#[utoipa::path(post, path = "/pan/{org}/{store}/imagesets/{id}/add", tag = "imageset", params(("org" = String, Path), ("store" = String, Path), ("id" = String, Path, description = "<pan/ImageSet/x>, full IRI, or bare id")),
    request_body(content = ImageSetMembersBody, description = "The images to put in the set, at most 10,000"),
    responses((status = 200, body = ImageSetAdded), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn store_imageset_add(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    AxPath(path): AxPath<(String, String, String)>,
    Json(body): Json<ImageSetMembersBody>,
) -> Result<Json<ImageSetAdded>, ApiError> {
    if body.media.len() > SET_ADD_MAX {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("{} images in one call; send at most {SET_ADD_MAX} and call again for the rest", body.media.len()),
        ));
    }
    let store = store_named(&d, Some(&store_id), Need::Write)?;
    let set_id = bare_id(&path.2);
    let s2 = store.clone();
    let sid = set_id.clone();
    let r = tokio::task::spawn_blocking(move || {
        s2.pan.mediaset_add_many(&crate::imageset::IMAGESET, &sid, &body.media)
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_err)?;
    Ok(Json(ImageSetAdded {
        id: format!("<pan/ImageSet/{set_id}>"),
        store: store.entry.id.clone(),
        added: r.added,
        already: r.already,
        not_found: r.not_found,
    }))
}

/// Most images one export call copies when the body does not say.
const EXPORT_DEFAULT_LIMIT: usize = 100;
const EXPORT_MAX_LIMIT: usize = 2_000;

#[derive(Deserialize, ToSchema)]
pub struct ExportBody {
    /// The store to copy into, `org/store`. The caller must be allowed to
    /// write there, and to read the store copied from.
    pub to: String,
    /// Most members to copy in this call; default 100, at most 2,000.
    /// Call again until `remaining` is 0: members already copied are
    /// passed over.
    pub limit: Option<usize>,
    /// Count what would be copied and write nothing.
    #[serde(default)]
    pub dry_run: bool,
}

#[utoipa::path(post, path = "/pan/{org}/{store}/imagesets/{id}/export", tag = "imageset", params(("org" = String, Path), ("store" = String, Path), ("id" = String, Path, description = "<pan/ImageSet/x>, full IRI, or bare id")),
    request_body(content = ExportBody, description = "Where to copy the set's members, and how many this call"),
    responses((status = 200, body = crate::export::Exported, description = "Each member copied whole: its files, its statements and records under the other store's addresses, and its vectors, so nothing is computed again. The other store gets the set (same id, title and description) when it has none; the member's other sets do not come along."), (status = 400, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn store_imageset_export(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    AxPath(path): AxPath<(String, String, String)>,
    Json(body): Json<ExportBody>,
) -> Result<Json<crate::export::Exported>, ApiError> {
    let limit = body.limit.unwrap_or(EXPORT_DEFAULT_LIMIT);
    if limit == 0 || limit > EXPORT_MAX_LIMIT {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, format!("limit must be 1 to {EXPORT_MAX_LIMIT}")));
    }
    let from = store_named(&d, Some(&store_id), Need::Read)?;
    let to = store_named(&d, Some(body.to.trim()), if body.dry_run { Need::Read } else { Need::Write })?;
    if from.entry.id == to.entry.id {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid export: the store to copy into is the store copied from".into()));
    }
    let set_id = bare_id(&path.2);
    let dry_run = body.dry_run;
    let r = tokio::task::spawn_blocking(move || from.pan.export_imageset(&set_id, &to.pan, limit, dry_run))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(map_err)?;
    Ok(Json(r))
}

// ── VideoSets (pan.ttl 0.4.26): the same routes, for clips ──

#[utoipa::path(get, path = "/pan/videosets", tag = "imageset",
    responses((status = 200, body = Vec<ImageSetResponse>)))]
async fn videosets(State(d): State<Shared>) -> Result<Json<Vec<ImageSetResponse>>, ApiError> {
    mediasets_in(&d, &crate::imageset::VIDEOSET, None).await
}

#[utoipa::path(get, path = "/pan/{org}/{store}/videosets", tag = "imageset", params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both")),
    responses((status = 200, body = Vec<ImageSetResponse>), (status = 404, body = ErrorBody)))]
async fn store_videosets(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
) -> Result<Json<Vec<ImageSetResponse>>, ApiError> {
    mediasets_in(&d, &crate::imageset::VIDEOSET, Some(&store_id)).await
}

#[utoipa::path(post, path = "/pan/videosets", tag = "imageset",
    request_body(content = ImageSetCreateBody, description = "The set's description; nothing else is on a set"),
    responses((status = 201, body = ImageSetResponse), (status = 400, body = ErrorBody)))]
async fn create_videoset(
    State(d): State<Shared>,
    Json(body): Json<ImageSetCreateBody>,
) -> Result<(StatusCode, Json<ImageSetResponse>), ApiError> {
    create_mediaset_in(&d, &crate::imageset::VIDEOSET, None, body).await
}

#[utoipa::path(post, path = "/pan/{org}/{store}/videosets", tag = "imageset", params(("org" = String, Path, description = "the store's org: the squad, or default"), ("store" = String, Path, description = "the store's name: a soul's user name, or a shared store's own name; GET /pan/stores lists both")),
    request_body(content = ImageSetCreateBody),
    responses((status = 201, body = ImageSetResponse), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn create_store_videoset(
    State(d): State<Shared>,
    StoreKey(store_id): StoreKey,
    Json(body): Json<ImageSetCreateBody>,
) -> Result<(StatusCode, Json<ImageSetResponse>), ApiError> {
    create_mediaset_in(&d, &crate::imageset::VIDEOSET, Some(&store_id), body).await
}

#[utoipa::path(get, path = "/pan/videosets/{id}", tag = "imageset", params(("id" = String, Path, description = "<pan/VideoSet/x>, full IRI, or bare id")),
    responses((status = 200, body = ImageSetResponse), (status = 404, body = ErrorBody)))]
async fn get_videoset(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
) -> Result<Json<ImageSetResponse>, ApiError> {
    let (store, id) = locate_mediaset(&d, &crate::imageset::VIDEOSET, &given, Need::Read)?;
    mediaset_response(&store, &crate::imageset::VIDEOSET, &id).map(Json)
}

#[utoipa::path(delete, path = "/pan/videosets/{id}", tag = "imageset", params(("id" = String, Path, description = "<pan/VideoSet/x>, full IRI, or bare id")),
    responses((status = 200, body = ImageSetDeleted, description = "The set is gone: every member's pan:relatedToId to it removed from the graph and from the member's file, the set's node and file deleted. There is no undo."), (status = 404, body = ErrorBody)))]
async fn delete_videoset(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
) -> Result<Json<ImageSetDeleted>, ApiError> {
    delete_mediaset(&d, &crate::imageset::VIDEOSET, &given).await
}

#[utoipa::path(post, path = "/pan/imagesets/{id}/set", tag = "imageset", params(("id" = String, Path, description = "<pan/ImageSet/x>, full IRI, or bare id")),
    request_body(content = ImageSetSetBody, description = "createdDate, description, or both"),
    responses((status = 200, body = ImageSetResponse), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn imageset_set(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    Json(body): Json<ImageSetSetBody>,
) -> Result<Json<ImageSetResponse>, ApiError> {
    set_mediaset(&d, &crate::imageset::IMAGESET, &given, body).await
}

#[utoipa::path(post, path = "/pan/videosets/{id}/set", tag = "imageset", params(("id" = String, Path, description = "<pan/VideoSet/x>, full IRI, or bare id")),
    request_body(content = ImageSetSetBody, description = "createdDate, description, or both"),
    responses((status = 200, body = ImageSetResponse), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn videoset_set(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    Json(body): Json<ImageSetSetBody>,
) -> Result<Json<ImageSetResponse>, ApiError> {
    set_mediaset(&d, &crate::imageset::VIDEOSET, &given, body).await
}

async fn set_mediaset(
    d: &Daemon,
    kind: &'static crate::imageset::SetKind,
    given: &str,
    body: ImageSetSetBody,
) -> Result<Json<ImageSetResponse>, ApiError> {
    let (store, id) = locate_mediaset(d, kind, given, Need::Write)?;
    let (s2, id2) = (store.clone(), id.clone());
    tokio::task::spawn_blocking(move || {
        s2.pan
            .mediaset_set(
                kind,
                &id2,
                body.created_date.as_deref(),
                body.title.as_deref(),
                body.description.as_deref(),
            )
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_err)?;
    mediaset_response(&store, kind, &id).map(Json)
}

#[utoipa::path(post, path = "/pan/videosets/{id}/add", tag = "imageset", params(("id" = String, Path)),
    request_body(content = ImageSetMemberBody, description = "The video to put in the set; an image is refused"),
    responses((status = 200, body = ImageSetResponse), (status = 404, body = ErrorBody)))]
async fn videoset_add(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    Json(body): Json<ImageSetMemberBody>,
) -> Result<Json<ImageSetResponse>, ApiError> {
    mediaset_member(&d, &crate::imageset::VIDEOSET, &given, &body.media, true).await
}

#[utoipa::path(post, path = "/pan/videosets/{id}/remove", tag = "imageset", params(("id" = String, Path)),
    request_body(content = ImageSetMemberBody, description = "The video to take out of the set"),
    responses((status = 200, body = ImageSetResponse), (status = 404, body = ErrorBody)))]
async fn videoset_remove(
    State(d): State<Shared>,
    AxPath(given): AxPath<String>,
    Json(body): Json<ImageSetMemberBody>,
) -> Result<Json<ImageSetResponse>, ApiError> {
    mediaset_member(&d, &crate::imageset::VIDEOSET, &given, &body.media, false).await
}

// ── Router ──────────────────────────────────────────────────────────────────

#[derive(OpenApi)]
#[openapi(
    info(title = "pand", description = "The Pan daemon: every media store on this machine, one door. This document IS the interface spec."),
    paths(health, whoami, stores, deliver, deliver_to, get_media, get_thumbnail, get_embedding, delete_media, delete_plan, store_trash, restore_trashed, get_facts, get_state, set_fields, unset_fields, query, search, similar_faces, rebuild_index, store_embeddings, store_vectors, store_score, store_images_changed, store_sparql_get, store_sparql_post,
          imagesets, store_imagesets, create_imageset, create_store_imageset, get_imageset, get_store_imageset, store_imageset_add, store_imageset_export, delete_imageset, imageset_add, imageset_remove,
          videosets, store_videosets, create_videoset, create_store_videoset, get_videoset, delete_videoset, videoset_add, videoset_remove, imageset_set, videoset_set, rename_namespace, retype_dates, redo, add_xmp),
    components(schemas(HealthResponse, WhoAmI, TrashedOut, RestoredOut, StoreInfo, IndexInfo, Delivered, FactsResponse, StageStatus, StateResponse, QueryBody, SearchBody, SearchResponse, Hit, FaceHit, SimilarFacesResponse, IndexRebuildResponse, ErrorBody,
                       ImageSetResponse, ImageSetDeleted, ImageSetCreateBody, ImageSetMemberBody, ImageSetMembersBody, ImageSetAdded, ExportBody, crate::export::Exported, crate::export::Skipped, ImageSetSetBody, RenameNamespaceBody, RenameNamespaceResponse, RetypeDatesResponse, RetypedDatesOut, RedoBody, RedoResponse, VectorsBody, ScoreBody, ScoreWhere, ScoreSlices, crate::ScoreIndex, crate::ScoreResult, crate::ScoredImage)),
    tags(
        (name = "meta", description = "Daemon + store status"),
        (name = "media", description = "Deliver, read, describe, delete"),
        (name = "imageset", description = "Sets a person curates, ImageSets of images and VideoSets of videos; membership is pan:relatedToId on the member"),
        (name = "query", description = "SPARQL and SPARQL+vector fusion, per store")
    )
)]
pub struct ApiDoc;

pub fn router(d: Shared) -> Router {
    let pan = Router::new()
        .route("/health", get(health))
        .route("/whoami", get(whoami))
        .route("/stores", get(stores))
        .route("/media", post(deliver))
        .route("/media/{id}", get(get_media).delete(delete_media))
        .route("/media/{id}/thumbnail", get(get_thumbnail))
        .route("/media/{id}/embedding", get(get_embedding))
        .route("/media/{id}/delete-plan", get(delete_plan))
        .route("/trash/{id}/restore", post(restore_trashed))
        .route("/{org}/{store}/trash", get(store_trash))
        .route("/media/{id}/facts", get(get_facts))
        .route("/media/{id}/state", get(get_state))
        .route("/media/{id}/set", post(set_fields))
        .route("/media/{id}/unset", post(unset_fields))
        .route("/media/{id}/redo", post(redo))
        .route("/media/{id}/xmp", post(add_xmp))
        .route("/query", post(query))
        .route("/search", post(search))
        .route("/faces/{id}/similar", get(similar_faces))
        .route("/imagesets", get(imagesets).post(create_imageset))
        .route("/imagesets/{id}", get(get_imageset).delete(delete_imageset))
        .route("/imagesets/{id}/add", post(imageset_add))
        .route("/imagesets/{id}/set", post(imageset_set))
        .route("/imagesets/{id}/remove", post(imageset_remove))
        .route("/videosets", get(videosets).post(create_videoset))
        .route("/videosets/{id}", get(get_videoset).delete(delete_videoset))
        .route("/videosets/{id}/add", post(videoset_add))
        .route("/videosets/{id}/set", post(videoset_set))
        .route("/videosets/{id}/remove", post(videoset_remove))
        .route(
            "/{org}/{store}/imagesets",
            get(store_imagesets).post(create_store_imageset),
        )
        .route("/{org}/{store}/imagesets/{id}", get(get_store_imageset))
        .route("/{org}/{store}/imagesets/{id}/add", post(store_imageset_add))
        .route("/{org}/{store}/imagesets/{id}/export", post(store_imageset_export))
        .route(
            "/{org}/{store}/videosets",
            get(store_videosets).post(create_store_videoset),
        )
        .route(
            "/{org}/{store}/embeddings",
            // gzip/zstd when the client asks; the text form shrinks ~3.5x,
            // the binary forms barely (floats do not compress).
            get(store_embeddings).layer(tower_http::compression::CompressionLayer::new()),
        )
        .route(
            "/{org}/{store}/vectors",
            post(store_vectors).layer(tower_http::compression::CompressionLayer::new()),
        )
        .route(
            "/{org}/{store}/score",
            post(store_score).layer(tower_http::compression::CompressionLayer::new()),
        )
        .route(
            "/{org}/{store}/images",
            get(store_images_changed).layer(tower_http::compression::CompressionLayer::new()),
        )
        .route("/{org}/{store}/media", post(deliver_to))
        .route("/{org}/{store}/rename-namespace", post(rename_namespace))
        .route("/{org}/{store}/retype-dates", post(retype_dates))
        .route("/{org}/{store}/indexes/{name}/rebuild", post(rebuild_index))
        .route(
            "/{org}/{store}/sparql",
            get(store_sparql_get).post(store_sparql_post),
        )
        ;
    // Everything pand answers is under /pan: the first
    // word of a URL says which program it is for, so Syrinx can pass
    // /pan/... straight through and a caller uses one shape for both.
    Router::new()
        .nest("/pan", pan)
        .merge(SwaggerUi::new("/pan/swagger-ui").url("/pan/api-docs/openapi.json", ApiDoc::openapi()))
        .layer(axum::extract::DefaultBodyLimit::max(256 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(d.clone(), identify))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(d)
}

/// Serve + run the stage ladder until ctrl-c or SIGTERM. Flushes every store
/// on the way out. SIGTERM is what `pand stop`, `pand restart` and a
/// terminal's task runner send; unhandled, it would kill pand at once,
/// mid-write of whatever it was writing.
pub async fn serve(d: Shared) -> anyhow::Result<()> {
    let app = router(d.clone());
    let addr = format!("{}:{}", d.cfg.bind, d.cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(
        "pand serving on http://{addr}/pan (swagger at /pan/swagger-ui); {} store(s), default {}",
        d.stores.len(),
        d.default_id
    );
    let ladder = tokio::spawn(stages::run(d.clone()));
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let ctrl_c = tokio::signal::ctrl_c();
            #[cfg(unix)]
            {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("install the SIGTERM handler");
                tokio::select! {
                    _ = ctrl_c => {}
                    _ = term.recv() => {}
                }
            }
            #[cfg(not(unix))]
            {
                let _ = ctrl_c.await;
            }
            tracing::info!("shutting down");
        })
        .await?;
    ladder.abort();
    for s in &d.stores {
        s.pan.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod search_rerank_tests {
    use super::*;

    #[test]
    fn candidates_come_from_rerank_then_prefer_and_never_fall_below_k() {
        let r = RerankOpts { candidates: Some(80), ..Default::default() };
        let p = PreferOpts { judge: "a/b".into(), axes: vec![], weight: None, candidates: Some(300) };
        assert_eq!(candidate_count(10, None, None), 10);
        assert_eq!(candidate_count(10, Some(&RerankOpts::default()), None), 24);
        assert_eq!(candidate_count(10, Some(&r), Some(&p)), 80);
        assert_eq!(candidate_count(10, None, Some(&p)), 300);
        assert_eq!(candidate_count(10, Some(&RerankOpts { candidates: Some(5000), ..Default::default() }), None), 100);
        assert_eq!(candidate_count(70, Some(&RerankOpts { candidates: Some(20), ..Default::default() }), None), 70);
    }

    #[test]
    fn relevance_by_place_runs_from_one_to_zero_and_the_blend_is_linear() {
        assert_eq!(rank_relevance(0, 1), 1.0);
        assert_eq!(rank_relevance(0, 5), 1.0);
        assert_eq!(rank_relevance(4, 5), 0.0);
        assert_eq!(rank_relevance(2, 5), 0.5);
        assert_eq!(fuse(0.8, 0.2, 0.0), 0.8);
        assert_eq!(fuse(0.8, 0.2, 1.0), 0.2);
        assert!((fuse(0.8, 0.2, 0.25) - 0.65).abs() < 1e-6);
    }

    #[test]
    fn only_plain_names_reach_the_punctum_query() {
        assert!(safe_name("7r1pl3f0rc3/w4r3z-on-claude-opus-5-5"));
        assert!(safe_name("emotional-intensity"));
        for bad in ["", "a\" } DROP", "a b", "x>", "a\\nb"] {
            assert!(!safe_name(bad), "{bad}");
        }
    }
}

#[cfg(test)]
mod default_index_tests {
    use super::*;

    fn models(yml: &str) -> std::collections::BTreeMap<String, super::super::config::ModelEndpoint> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(&p, format!("models:\n{yml}")).unwrap();
        super::super::config::DaemonConfig::load_from(&p).unwrap().models
    }

    const TWO_B: &str = "  embed:\n    url: http://127.0.0.1:1/e\n    model: qwen3-vl-embedding-2b\n";
    const EIGHT_B: &str = "  embed-8b:\n    url: http://127.0.0.1:1/e8\n    model: Qwen/Qwen3-VL-Embedding-8B\n";

    #[test]
    fn search_uses_the_2b_while_it_is_on_and_the_8b_once_it_is_off() {
        let both = models(&format!("{TWO_B}{EIGHT_B}"));
        assert_eq!(default_embed_stage_of(&both), Some(stages::STAGE_EMBED));
        let off = models(&format!("{TWO_B}    enabled: false\n{EIGHT_B}"));
        assert_eq!(default_embed_stage_of(&off), Some(stages::STAGE_EMBED_8B));
        let only_8b = models(EIGHT_B);
        assert_eq!(default_embed_stage_of(&only_8b), Some(stages::STAGE_EMBED_8B));
        let none_on = models(&format!("{TWO_B}    enabled: false\n{EIGHT_B}    enabled: false\n"));
        assert_eq!(default_embed_stage_of(&none_on), Some(stages::STAGE_EMBED));
        assert_eq!(default_embed_stage_of(&models("")), None);
    }
}

#[cfg(test)]
mod store_hint_tests {
    use super::store_hint_of;

    #[test]
    fn the_store_is_read_from_the_query_escaped_or_not() {
        assert_eq!(store_hint_of(Some("store=roland/corpus")).as_deref(), Some("roland/corpus"));
        assert_eq!(store_hint_of(Some("a=1&store=roland%2Fcorpus")).as_deref(), Some("roland/corpus"));
        assert_eq!(store_hint_of(Some("store=")), None);
        assert_eq!(store_hint_of(Some("thumbnail=1")), None);
        assert_eq!(store_hint_of(None), None);
        assert_eq!(store_hint_of(Some("store=a%2")).as_deref(), Some("a%2"));
    }
}

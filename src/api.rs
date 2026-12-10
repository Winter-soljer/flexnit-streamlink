use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::anyhow;
use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;
use tower_http::cors::CorsLayer;
use tracing::warn;

use crate::{
    catalog::{now_secs, Catalog, Source, KIND_EMBED, KIND_TORRENT, MEDIA_MOVIE, STATUS_APPROVED,
        STATUS_PENDING, STATUS_REJECTED},
    engine::{Engine, MediaStatus, RemoveOutcome},
    matcher::{self, Target},
    resolver::{Resolver, SearchQuery},
    stream::{parse_range, ByteRange},
    tmdb::{Tmdb, TmdbMeta},
};

/// Cheap, honest numbers for "what does this actually cost to run".
#[derive(Default)]
pub struct Metrics {
    pub bytes_streamed: AtomicU64,
    pub streams_started: AtomicU64,
    pub range_requests: AtomicU64,
}

#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<Engine>,
    pub catalog: Catalog,
    pub tmdb: Option<Tmdb>,
    /// Source discovery. `None` when started with `--no-resolver`.
    pub resolver: Option<Arc<dyn Resolver>>,
    pub metrics: Arc<Metrics>,
    pub api_key: Option<Arc<str>>,
    pub started_at: Instant,
    /// Abort a response if no body bytes arrive for this long.
    pub stall_timeout: Duration,
    /// Seed file, for the admin re-import endpoint.
    pub seed_path: PathBuf,
}

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/api/health", get(health))
        .route("/api/stats", get(stats))
        .route("/api/media", get(list_media))
        .route("/api/media/{key}", get(get_media).delete(remove_media))
        .route("/api/media/{key}/prepare", post(prepare_media))
        .route("/api/media/{key}/stream", get(stream_media))
        .route("/api/media/{key}/download", get(download_media))
        .route("/api/media/{key}/release", post(release_media))
        .route("/api/tmdb/{tmdb_id}", get(get_by_tmdb))
        .route("/api/tmdb/{tmdb_id}/sources", get(get_by_tmdb_sources))
        .route("/api/search", get(search_tmdb))
        .route("/api/resolve", post(resolve_playback))
        .route("/api/media/{key}/report", post(report_media))
        .route(
            "/api/admin/sources",
            get(admin_list_sources).post(admin_import_source),
        )
        .route(
            "/api/admin/sources/{key}",
            get(admin_get_source).patch(admin_update_source),
        )
        .route("/api/admin/sources/{key}/approve", post(admin_approve))
        .route("/api/admin/sources/{key}/reject", post(admin_reject))
        .route("/api/admin/sources/{key}/pending", post(admin_unapprove))
        .route("/api/admin/tmdb/{tmdb_id}", get(admin_by_tmdb))
        .route("/api/admin/candidates", get(admin_candidates))
        .route("/api/admin/import-seed", post(admin_import_seed))
        .route("/api/admin/stats", get(admin_stats))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_key));

    Router::new()
        .route("/", get(index))
        .route("/review", get(review_page))
        .merge(api)
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn require_key(
    State(st): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let Some(expected) = st.api_key.as_deref() else {
        return Ok(next.run(req).await);
    };

    let header_ok = req
        .headers()
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == expected)
        .unwrap_or(false);

    // `<video src>` cannot send headers, so query-string auth is allowed too.
    let query_ok = req
        .uri()
        .query()
        .map(|q| {
            q.split('&')
                .any(|pair| pair.strip_prefix("key=") == Some(expected))
        })
        .unwrap_or(false);

    if header_ok || query_ok {
        Ok(next.run(req).await)
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

// ---------------------------------------------------------------- errors

pub enum AppError {
    NotFound(String),
    BadRequest(String),
    Conflict(String),
    Upstream(String),
    /// The media exists but cannot be served right now (e.g. dead swarm).
    Unavailable(String),
    Internal(anyhow::Error),
}

impl AppError {
    fn internal(e: impl Into<anyhow::Error>) -> Self {
        AppError::Internal(e.into())
    }

    fn message(&self) -> String {
        match self {
            AppError::NotFound(m)
            | AppError::BadRequest(m)
            | AppError::Conflict(m)
            | AppError::Upstream(m)
            | AppError::Unavailable(m) => m.clone(),
            AppError::Internal(e) => format!("{e:#}"),
        }
    }
}

impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        AppError::Internal(e)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            AppError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            AppError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            AppError::Conflict(m) => (StatusCode::CONFLICT, m),
            AppError::Upstream(m) => (StatusCode::BAD_GATEWAY, m),
            AppError::Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m),
            AppError::Internal(e) => {
                warn!("internal error: {e:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
            }
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}

// ------------------------------------------------------------------- DTOs

/// Public source projection. `source_url` stays out (see `Source`).
#[derive(Serialize)]
struct SourceView {
    #[serde(flatten)]
    source: Source,
    prepared: bool,
    engine_status: Option<MediaStatus>,
}

/// Admin projection adds the magnet/`.torrent` URL and the raw review state.
#[derive(Serialize)]
struct AdminSourceView {
    #[serde(flatten)]
    source: Source,
    source_url: String,
    prepared: bool,
    engine_status: Option<MediaStatus>,
}

async fn public_view(st: &AppState, source: Source) -> SourceView {
    let status = st.engine.status(&source.media_key).await;
    SourceView {
        source,
        prepared: status.is_some(),
        engine_status: status,
    }
}

async fn admin_view(st: &AppState, source: Source) -> AdminSourceView {
    let status = st.engine.status(&source.media_key).await;
    AdminSourceView {
        source_url: source.source_url.clone(),
        source,
        prepared: status.is_some(),
        engine_status: status,
    }
}

/// Everything a client needs to either stream from this server *or* fetch the
/// same content itself later. `stream_url`/`download_url` are the server-side
/// paths; `manifest` is the escape hatch for a future peer-to-peer client.
#[derive(Serialize)]
struct PrepareResponse {
    media_key: String,
    title: String,
    mime: String,
    stream_url: String,
    download_url: String,
    manifest: Manifest,
    engine_status: Option<MediaStatus>,
}

#[derive(Serialize)]
struct Manifest {
    info_hash: String,
    magnet: String,
    file_id: usize,
    file_name: String,
    file_len: u64,
    mime: String,
}

#[derive(Serialize)]
struct TmdbResponse {
    tmdb_id: i64,
    metadata: Option<TmdbMeta>,
    metadata_error: Option<String>,
    sources: Vec<SourceView>,
}

// --------------------------------------------------------------- handlers

async fn index() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

async fn review_page() -> Html<&'static str> {
    Html(include_str!("../static/review.html"))
}

async fn health(State(st): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "engine": env!("CARGO_PKG_VERSION"),
        "active_media": st.engine.active_keys().await.len(),
        "tmdb": st.tmdb.is_some(),
        "resolver": st.resolver.as_ref().map(|r| r.name()),
    }))
}

async fn stats(State(st): State<AppState>) -> Json<serde_json::Value> {
    let bytes = st.metrics.bytes_streamed.load(Ordering::Relaxed);
    let streams = st.metrics.streams_started.load(Ordering::Relaxed);
    Json(json!({
        "uptime_secs": st.started_at.elapsed().as_secs(),
        "bytes_streamed": bytes,
        "bytes_streamed_human": human_bytes(bytes),
        "streams_started": streams,
        "range_requests": st.metrics.range_requests.load(Ordering::Relaxed),
        "active_media": st.engine.active_keys().await.len(),
        "active_readers": st.engine.reader_count().await,
        "cache_bytes": st.engine.cache_bytes(),
        "cache_bytes_human": human_bytes(st.engine.cache_bytes()),
    }))
}

async fn list_media(State(st): State<AppState>) -> Result<Json<Vec<SourceView>>, AppError> {
    let rows = st.catalog.list_approved().map_err(AppError::internal)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(public_view(&st, row).await);
    }
    Ok(Json(out))
}

async fn get_media(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
) -> Result<Json<SourceView>, AppError> {
    let source = approved_source(&st, &key)?;
    Ok(Json(public_view(&st, source).await))
}

fn approved_source(st: &AppState, key: &str) -> Result<Source, AppError> {
    let source = st
        .catalog
        .get(key)
        .map_err(AppError::internal)?
        .ok_or_else(|| AppError::NotFound(format!("unknown media key '{key}'")))?;
    if !source.is_approved() {
        return Err(AppError::NotFound(format!(
            "'{key}' is not approved for playback (status: {})",
            source.status
        )));
    }
    Ok(source)
}

/// A requested torrent source, with a clear error when the row is an embed.
fn torrent_source(st: &AppState, key: &str) -> Result<Source, AppError> {
    let source = approved_source(st, key)?;
    if !source.is_torrent() {
        return Err(AppError::BadRequest(format!(
            "'{key}' is a '{}' source; the engine only serves torrent rows",
            source.kind
        )));
    }
    Ok(source)
}

// ------------------------------------------------------------- TMDB lookup

#[derive(Deserialize)]
struct TmdbQuery {
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    episode: Option<i64>,
}

async fn get_by_tmdb(
    State(st): State<AppState>,
    AxumPath(tmdb_id): AxumPath<i64>,
    Query(q): Query<TmdbQuery>,
) -> Result<Json<TmdbResponse>, AppError> {
    let rows = st.catalog.by_tmdb(tmdb_id).map_err(AppError::internal)?;

    let mut metadata = None;
    let mut metadata_error = None;
    if let Some(tmdb) = st.tmdb.as_ref() {
        let media_type = q.media_type.as_deref().unwrap_or(MEDIA_MOVIE);
        match tmdb
            .lookup(media_type, tmdb_id, q.season, q.episode)
            .await
        {
            Ok(meta) => metadata = Some(meta),
            Err(e) => {
                warn!("tmdb lookup for {tmdb_id} failed: {e:#}");
                metadata_error = Some(format!("{e:#}"));
            }
        }
    }

    if rows.is_empty() && metadata.is_none() {
        return Err(AppError::NotFound(format!(
            "no approved sources or TMDB metadata for id {tmdb_id}"
        )));
    }

    let mut sources = Vec::with_capacity(rows.len());
    for row in rows {
        sources.push(public_view(&st, row).await);
    }

    Ok(Json(TmdbResponse {
        tmdb_id,
        metadata,
        metadata_error,
        sources,
    }))
}

async fn get_by_tmdb_sources(
    State(st): State<AppState>,
    AxumPath(tmdb_id): AxumPath<i64>,
) -> Result<Json<Vec<SourceView>>, AppError> {
    let rows = st.catalog.by_tmdb(tmdb_id).map_err(AppError::internal)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(public_view(&st, row).await);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct SearchParams {
    q: String,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    year: Option<i64>,
}

async fn search_tmdb(
    State(st): State<AppState>,
    Query(p): Query<SearchParams>,
) -> Result<Json<Vec<TmdbMeta>>, AppError> {
    let tmdb = st
        .tmdb
        .as_ref()
        .ok_or_else(|| AppError::Unavailable("TMDB is not configured on this server".into()))?;
    let media_type = p.media_type.as_deref().unwrap_or(MEDIA_MOVIE);
    let results = tmdb
        .search(media_type, &p.q, p.year)
        .await
        .map_err(|e| AppError::Upstream(format!("{e:#}")))?;
    Ok(Json(results))
}

// ---------------------------------------------------------------- playback

async fn prepare_media(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
) -> Result<Json<PrepareResponse>, AppError> {
    let source = torrent_source(&st, &key)?;
    Ok(Json(do_prepare(&st, &source).await?))
}

/// Shared by `prepare_media` and the auto-resolve flow.
async fn do_prepare(st: &AppState, source: &Source) -> Result<PrepareResponse, AppError> {
    let key = &source.media_key;
    let media = st
        .engine
        .prepare(source)
        .await
        .map_err(|e| AppError::Upstream(format!("{e:#}")))?;

    // Report playability as it will be when the player asks for bytes, not the
    // transient `initializing` snapshot immediately after the add.
    let status = st.engine.wait_playable(key).await;
    let magnet = format!(
        "magnet:?xt=urn:btih:{}&dn={}",
        media.info_hash,
        percent_encoding::utf8_percent_encode(&media.file_name, percent_encoding::NON_ALPHANUMERIC)
    );

    Ok(PrepareResponse {
        media_key: media.media_key.clone(),
        title: media.title.clone(),
        mime: media.mime.clone(),
        stream_url: format!("/api/media/{key}/stream"),
        download_url: format!("/api/media/{key}/download"),
        manifest: Manifest {
            info_hash: media.info_hash.clone(),
            magnet,
            file_id: media.file_id,
            file_name: media.file_name.clone(),
            file_len: media.file_len,
            mime: media.mime.clone(),
        },
        engine_status: status,
    })
}

// ------------------------------------------------------------- auto-resolve
//
// The client-driven playback path: the desktop client searches the index
// from its own (residential) IP — datacenter egress gets 403s from
// Cloudflare — and hands candidates to the cloud engine. The engine runs
// the matcher, auto-approves only strong matches with live seeders, and
// prepares playback. Weak matches land in the pending queue; a user
// "report mismatch" demotes an approved row back to pending. Human
// approval is the exception path, not the gate.

#[derive(Deserialize)]
#[allow(dead_code)] // size_bytes kept for API completeness / future pinning
struct ResolveCandidate {
    name: String,
    #[serde(default)]
    infohash: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
    #[serde(default)]
    size_bytes: Option<i64>,
    #[serde(default)]
    seeders: Option<u32>,
}

#[derive(Deserialize)]
struct ResolveRequest {
    #[serde(default)]
    tmdb_id: Option<i64>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    episode: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default)]
    preferred_quality: Option<String>,
    #[serde(default)]
    candidates: Vec<ResolveCandidate>,
}

#[derive(Serialize)]
struct ResolveResponse {
    /// `existing` | `auto_approved` | `pending` | `none`
    action: String,
    media_key: Option<String>,
    title: Option<String>,
    quality: Option<String>,
    seeders: Option<u32>,
    match_score: Option<f32>,
    match_verdict: Option<String>,
    match_note: Option<String>,
    prepare: Option<PrepareResponse>,
}

fn none_response() -> Json<ResolveResponse> {
    Json(ResolveResponse {
        action: "none".to_string(),
        media_key: None,
        title: None,
        quality: None,
        seeders: None,
        match_score: None,
        match_verdict: None,
        match_note: None,
        prepare: None,
    })
}

fn valid_infohash(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn candidate_infohash(c: &ResolveCandidate) -> Option<String> {
    if let Some(h) = c
        .infohash
        .as_deref()
        .map(str::trim)
        .filter(|h| valid_infohash(h))
    {
        return Some(h.to_ascii_lowercase());
    }
    let url = c.source_url.as_deref()?;
    let pos = url.to_ascii_lowercase().find("btih:")?;
    let hash: String = url[pos + 5..].chars().take(40).collect();
    valid_infohash(&hash).then(|| hash.to_ascii_lowercase())
}

fn candidate_source_url(c: &ResolveCandidate, infohash: &str) -> String {
    if let Some(u) = c
        .source_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        return u.to_string();
    }
    let mut magnet = format!(
        "magnet:?xt=urn:btih:{}&dn={}",
        infohash,
        percent_encoding::utf8_percent_encode(&c.name, percent_encoding::NON_ALPHANUMERIC)
    );
    for tr in crate::tpb::TRACKERS {
        magnet.push_str("&tr=");
        magnet.push_str(
            &percent_encoding::utf8_percent_encode(tr, percent_encoding::NON_ALPHANUMERIC)
                .to_string(),
        );
    }
    magnet
}

fn season_episode_matches(row: &Source, season: Option<i64>, episode: Option<i64>) -> bool {
    if let Some(s) = season {
        if row.season != Some(s) {
            return false;
        }
    }
    if let Some(e) = episode {
        // A season-pack row (episode None) does not guarantee the requested
        // file, so it does not count as an existing match for an episode.
        return row.episode == Some(e);
    }
    true
}

async fn resolve_playback(
    State(st): State<AppState>,
    Json(body): Json<ResolveRequest>,
) -> Result<Json<ResolveResponse>, AppError> {
    let mut media_type = body
        .media_type
        .clone()
        .unwrap_or_else(|| MEDIA_MOVIE.to_string());
    let mut season = body.season;
    let mut episode = body.episode;
    let mut title = body.title.clone().unwrap_or_default().trim().to_string();
    let mut year = body.year;
    let mut runtime = None;
    let pref = body
        .preferred_quality
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| p.to_ascii_lowercase());

    // 1) Already-approved row for this identity? Play it (preferred
    //    resolution first, then catalog priority).
    if let Some(id) = body.tmdb_id {
        if let Ok(rows) = st.catalog.by_tmdb(id) {
            let mut existing: Vec<Source> = rows
                .into_iter()
                .filter(|r| {
                    r.is_approved()
                        && r.is_torrent()
                        && r.media_type == media_type
                        && season_episode_matches(r, season, episode)
                })
                .collect();
            existing.sort_by(|a, b| {
                let rank = |q: &Option<String>| -> u8 {
                    match (&pref, q) {
                        (Some(p), Some(q)) if q.eq_ignore_ascii_case(p) => 1,
                        _ => 0,
                    }
                };
                let audio = |r: &Source| -> u8 {
                    matcher::audio_compatible(&matcher::name_from_source_url(&r.source_url))
                        .then_some(1)
                        .unwrap_or(0)
                };
                audio(b)
                    .cmp(&audio(a))
                    .then(rank(&b.quality).cmp(&rank(&a.quality)))
                    .then(a.priority.cmp(&b.priority))
            });
            for row in existing {
                if let Ok(prep) = do_prepare(&st, &row).await {
                    return Ok(Json(ResolveResponse {
                        action: "existing".to_string(),
                        media_key: Some(row.media_key.clone()),
                        title: Some(row.title.clone()),
                        quality: row.quality.clone(),
                        seeders: None,
                        match_score: row.match_score.map(|s| s as f32),
                        match_verdict: None,
                        match_note: row.match_note.clone(),
                        prepare: Some(prep),
                    }));
                }
            }
        }
    }

    // 2) Canonical identity from TMDB when available.
    if let (Some(id), Some(tmdb)) = (body.tmdb_id, st.tmdb.as_ref()) {
        if let Ok(meta) = tmdb.lookup(&media_type, id, season, episode).await {
            title = meta.title;
            year = meta.year.or(year);
            runtime = meta.runtime_secs;
            season = season.or(meta.season);
            episode = episode.or(meta.episode);
            media_type = meta.media_type;
        }
    }
    if title.is_empty() {
        return Err(AppError::BadRequest(
            "title or tmdb_id (with TMDB configured) is required".to_string(),
        ));
    }
    if body.candidates.is_empty() {
        return Ok(none_response());
    }

    // 3) Score + rank client-supplied candidates.
    let target = Target {
        title: title.clone(),
        year,
        season,
        episode,
        runtime_secs: runtime,
        preferred_quality: pref.clone(),
    };
    struct Ranked {
        audio_ok: bool,
        infohash: String,
        source_url: String,
        quality: Option<String>,
        seeders: Option<u32>,
        matched: matcher::Match,
    }
    let mut ranked: Vec<Ranked> = Vec::new();
    for c in &body.candidates {
        let Some(infohash) = candidate_infohash(c) else {
            continue;
        };
        // ApiBay answers an empty search with one "No results returned" row
        // carrying an all-zero infohash. It is not a torrent — skip it so it
        // never becomes a catalog row or a prepared (dead) swarm.
        if infohash.chars().all(|ch| ch == '0')
            || c.name.trim().eq_ignore_ascii_case("no results returned")
        {
            continue;
        }
        let matched = matcher::score(
            &target,
            &matcher::Candidate {
                name: c.name.clone(),
                year: None,
                season: None,
                episode: None,
                runtime_secs: None,
            },
        );
        ranked.push(Ranked {
            audio_ok: matcher::audio_compatible(&c.name),
            quality: matcher::quality_of(&c.name),
            source_url: candidate_source_url(c, &infohash),
            infohash,
            seeders: c.seeders,
            matched,
        });
    }
    ranked.sort_by(|a, b| {
        let exact = |q: &Option<String>| -> u8 {
            match (&pref, q) {
                (Some(p), Some(q)) if q.eq_ignore_ascii_case(p) => 1,
                _ => 0,
            }
        };
        b.audio_ok
            .cmp(&a.audio_ok)
            .then(exact(&b.quality).cmp(&exact(&a.quality)))
            .then(b.matched.score.total_cmp(&a.matched.score))
            .then(b.seeders.unwrap_or(0).cmp(&a.seeders.unwrap_or(0)))
    });

    // 4) Walk the ranking: first candidate whose derived key is free (or
    //    already catalogued as the same torrent) wins.
    for cand in ranked {
        // No pre-approval gate for plausible matches: auto-approve anything
        // without a hard identity contradiction (wrong year/season/episode,
        // a TV episode for a movie, an unrelated title) as long as the
        // candidate has live seeders. Human review is exception-only: a user
        // reports a mismatch and the row is demoted.
        let auto_ok = !cand.matched.hard_mismatch
            && cand.matched.score >= 0.55
            && cand.seeders.map(|s| s > 0).unwrap_or(false);
        let now = now_secs();
        let mut draft = Source {
            media_key: String::new(),
            tmdb_id: body.tmdb_id,
            media_type: media_type.clone(),
            season,
            episode,
            title: title.clone(),
            year,
            license: None,
            kind: KIND_TORRENT.to_string(),
            source_url: cand.source_url.clone(),
            quality: cand.quality.clone(),
            priority: 100,
            status: if auto_ok {
                STATUS_APPROVED.to_string()
            } else {
                STATUS_PENDING.to_string()
            },
            provenance: "auto-resolve".to_string(),
            expected_infohash: Some(cand.infohash.clone()),
            file_path_hint: None,
            // Deliberately unset: expected_size is verified against the
            // single selected file, and candidates only know torrent totals.
            expected_size: None,
            expected_runtime_secs: runtime,
            mime_hint: None,
            match_score: Some(cand.matched.score as f64),
            match_note: Some(cand.matched.note()),
            created_at: now,
            updated_at: now,
        };
        let media_key = draft
            .derive_key()
            .unwrap_or_else(|| format!("torrent:{}", cand.infohash));
        draft.media_key = media_key.clone();

        if let Some(existing) = st.catalog.get(&media_key).map_err(AppError::internal)? {
            let same = existing
                .expected_infohash
                .as_deref()
                .map(|h| h.eq_ignore_ascii_case(&cand.infohash))
                .unwrap_or(false)
                || existing
                    .source_url
                    .to_ascii_lowercase()
                    .contains(&cand.infohash);
            if !same {
                continue; // key taken by a different rip; try next candidate
            }
            if existing.is_approved() && existing.is_torrent() {
                if let Ok(prep) = do_prepare(&st, &existing).await {
                    return Ok(Json(ResolveResponse {
                        action: "existing".to_string(),
                        media_key: Some(media_key),
                        title: Some(title.clone()),
                        quality: cand.quality.clone(),
                        seeders: cand.seeders,
                        match_score: Some(cand.matched.score),
                        match_verdict: Some(cand.matched.verdict.to_string()),
                        match_note: Some(cand.matched.note()),
                        prepare: Some(prep),
                    }));
                }
                continue;
            }
            // Same torrent already catalogued as pending (e.g. an earlier
            // auto-approve whose prepare timed out): retry prepare now and
            // promote on success instead of being stuck pending forever.
            if auto_ok {
                if let Ok(prep) = do_prepare(&st, &existing).await {
                    let _ = st.catalog.set_status(&media_key, STATUS_APPROVED);
                    return Ok(Json(ResolveResponse {
                        action: "auto_approved".to_string(),
                        media_key: Some(media_key),
                        title: Some(title.clone()),
                        quality: cand.quality.clone(),
                        seeders: cand.seeders,
                        match_score: Some(cand.matched.score),
                        match_verdict: Some(cand.matched.verdict.to_string()),
                        match_note: Some(cand.matched.note()),
                        prepare: Some(prep),
                    }));
                }
            }
            return Ok(Json(ResolveResponse {
                action: "pending".to_string(),
                media_key: Some(media_key),
                title: Some(title.clone()),
                quality: cand.quality.clone(),
                seeders: cand.seeders,
                match_score: Some(cand.matched.score),
                match_verdict: Some(cand.matched.verdict.to_string()),
                match_note: Some(cand.matched.note()),
                prepare: None,
            }));
        }

        st.catalog.upsert(&draft).map_err(AppError::internal)?;
        if !auto_ok {
            return Ok(Json(ResolveResponse {
                action: "pending".to_string(),
                media_key: Some(media_key),
                title: Some(title.clone()),
                quality: cand.quality.clone(),
                seeders: cand.seeders,
                match_score: Some(cand.matched.score),
                match_verdict: Some(cand.matched.verdict.to_string()),
                match_note: Some(cand.matched.note()),
                prepare: None,
            }));
        }

        match do_prepare(&st, &draft).await {
            Ok(prep) => {
                return Ok(Json(ResolveResponse {
                    action: "auto_approved".to_string(),
                    media_key: Some(media_key),
                    title: Some(title.clone()),
                    quality: cand.quality.clone(),
                    seeders: cand.seeders,
                    match_score: Some(cand.matched.score),
                    match_verdict: Some(cand.matched.verdict.to_string()),
                    match_note: Some(cand.matched.note()),
                    prepare: Some(prep),
                }));
            }
            Err(e) => {
                // Verification failed at prepare: demote so it is never
                // served, persist why, and surface it in the review queue.
                draft.status = STATUS_PENDING.to_string();
                draft.match_note = Some(format!(
                    "{} | prepare failed: {}",
                    cand.matched.note(),
                    e.message()
                ));
                draft.updated_at = now_secs();
                let _ = st.catalog.upsert(&draft);
                return Ok(Json(ResolveResponse {
                    action: "pending".to_string(),
                    media_key: Some(media_key),
                    title: Some(title.clone()),
                    quality: cand.quality.clone(),
                    seeders: cand.seeders,
                    match_score: Some(cand.matched.score),
                    match_verdict: Some(cand.matched.verdict.to_string()),
                    match_note: Some(format!("{} | prepare failed: {}", cand.matched.note(), e.message())),
                    prepare: None,
                }));
            }
        }
    }

    Ok(none_response())
}

#[derive(Deserialize)]
struct ReportRequest {
    #[serde(default)]
    reason: Option<String>,
}

/// A user says this source is not what they asked for. Demote it to pending
/// (out of playback) with the reason attached — the exception path that
/// pulls a human in, via the review queue.
async fn report_media(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
    Json(body): Json<ReportRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut source = st
        .catalog
        .get(&key)
        .map_err(AppError::internal)?
        .ok_or_else(|| AppError::NotFound(format!("unknown media key '{key}'")))?;
    let reason = body
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or("mismatch reported by client");
    let note = format!("reported mismatch ({reason})");
    source.match_note = Some(match source.match_note.take() {
        Some(prev) if !prev.trim().is_empty() => format!("{note} | previously: {prev}"),
        _ => note,
    });
    source.status = STATUS_PENDING.to_string();
    source.updated_at = now_secs();
    st.catalog.upsert(&source).map_err(AppError::internal)?;
    Ok(Json(json!({
        "media_key": key,
        "status": STATUS_PENDING,
        "reported": true,
    })))
}

async fn remove_media(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    match st.engine.remove(&key).await.map_err(AppError::internal)? {
        RemoveOutcome::Removed => Ok(Json(json!({ "removed": key }))),
        RemoveOutcome::Busy(readers) => Err(AppError::Conflict(format!(
            "'{key}' is being streamed by {readers} active reader(s)"
        ))),
        RemoveOutcome::Missing => Err(AppError::NotFound(format!("'{key}' is not active"))),
    }
}

/// Client hint: "I finished (or abandoned) my download; free your copy."
/// Idempotent and safe on a shared engine: an entry still being read by
/// another client returns `busy` and stays alive.
async fn release_media(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let outcome = st.engine.release(&key).await.map_err(AppError::internal)?;
    Ok(Json(match outcome {
        RemoveOutcome::Removed => json!({ "removed": true, "media_key": key }),
        RemoveOutcome::Busy(readers) => {
            json!({ "removed": false, "reason": "busy", "readers": readers })
        }
        RemoveOutcome::Missing => json!({ "removed": false, "reason": "not_active" }),
    }))
}

async fn stream_media(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let (media, guard) = st.engine.acquire_reader(&key).await.ok_or_else(|| {
        AppError::NotFound(format!(
            "'{key}' is not prepared; POST /api/media/{key}/prepare first"
        ))
    })?;

    // Refuse to start a body that has no chance of filling. A dead swarm is
    // indistinguishable from a slow one once bytes are flowing, so decide here.
    let media_status = st
        .engine
        .wait_playable(&key)
        .await
        .ok_or_else(|| AppError::NotFound(format!("'{key}' is no longer active")))?;
    if !media_status.playable {
        return Err(AppError::Unavailable(format!(
            "'{key}' is not playable: {} peers, {} downloaded. The swarm is not responding.",
            media_status.peers, media_status.downloaded_bytes
        )));
    }

    serve_file(&st, &media, guard, headers, false).await
}

/// `download` is the same range-capable bytes with an attachment disposition.
/// It prepares on demand, because "download this catalog entry" is a single
/// user action, unlike a player which prepares first and then seeks.
async fn download_media(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let source = torrent_source(&st, &key)?;
    if st.engine.get(&key).await.is_none() {
        st.engine
            .prepare(&source)
            .await
            .map_err(|e| AppError::Upstream(format!("{e:#}")))?;
    }

    let (media, guard) = st
        .engine
        .acquire_reader(&key)
        .await
        .ok_or_else(|| AppError::Internal(anyhow!("'{key}' vanished after prepare")))?;
    let media_status = st
        .engine
        .wait_playable(&key)
        .await
        .ok_or_else(|| AppError::NotFound(format!("'{key}' is no longer active")))?;
    if !media_status.playable {
        return Err(AppError::Unavailable(format!(
            "'{key}' is not playable: {} peers, {} downloaded. The swarm is not responding.",
            media_status.peers, media_status.downloaded_bytes
        )));
    }

    serve_file(&st, &media, guard, headers, true).await
}

async fn serve_file(
    st: &AppState,
    media: &Arc<crate::engine::ActiveMedia>,
    guard: crate::engine::ReaderGuard,
    headers: HeaderMap,
    attachment: bool,
) -> Result<Response, AppError> {
    let requested = parse_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        media.file_len,
    );
    let partial = matches!(requested, ByteRange::Partial { .. });

    let (status, start, end) = match requested {
        ByteRange::Full => (StatusCode::OK, 0u64, media.file_len.saturating_sub(1)),
        ByteRange::Partial { start, end } => (StatusCode::PARTIAL_CONTENT, start, end),
        ByteRange::Unsatisfiable => {
            let mut h = HeaderMap::new();
            h.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{}", media.file_len))
                    .unwrap_or(HeaderValue::from_static("bytes */0")),
            );
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, h, Body::empty()).into_response());
        }
    };

    let body_len = if media.file_len == 0 {
        0
    } else {
        end - start + 1
    };

    let mut file = media
        .handle
        .clone()
        .stream(media.file_id)
        .await
        .map_err(AppError::internal)?;

    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .await
            .map_err(AppError::internal)?;
    }

    st.metrics.streams_started.fetch_add(1, Ordering::Relaxed);
    if partial {
        st.metrics.range_requests.fetch_add(1, Ordering::Relaxed);
    }

    // Count bytes as they actually leave the box, not as they were promised.
    let metrics = st.metrics.clone();
    let counted = ReaderStream::with_capacity(file.take(body_len), 256 * 1024).map(move |chunk| {
        if let Ok(bytes) = &chunk {
            metrics
                .bytes_streamed
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        chunk
    });
    // A peer can vanish mid-stream. Without this, the response hangs forever
    // holding the connection open; with it, the body errors and the player can
    // retry instead of buffering indefinitely.
    let counted = with_stall_timeout(counted, st.stall_timeout);

    // Pin the media for exactly as long as the body exists (including a client
    // abort). Tuple fields drop in order, so the byte stream closes before the
    // reader guard lets the idle reaper delete the files.
    let guarded = futures::stream::unfold(
        (Box::pin(counted), guard),
        |(mut inner, guard)| async move {
            let item = inner.next().await;
            item.map(|item| (item, (inner, guard)))
        },
    );

    let mut resp = HeaderMap::new();
    resp.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&media.mime)
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    resp.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp.insert(header::CONTENT_LENGTH, HeaderValue::from(body_len));
    resp.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if attachment {
        if let Ok(value) = HeaderValue::from_str(&content_disposition(&media.file_name)) {
            resp.insert(header::CONTENT_DISPOSITION, value);
        }
    }
    if partial {
        if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{}", media.file_len))
        {
            resp.insert(header::CONTENT_RANGE, value);
        }
    }

    Ok((status, resp, Body::from_stream(guarded)).into_response())
}

fn content_disposition(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\r' | '\n' => '_',
            c => c,
        })
        .collect();
    format!("attachment; filename=\"{safe}\"")
}

/// Wrap a byte stream so that a gap longer than `stall` becomes an error.
///
/// The error terminates the response body, which is the only signal a client
/// gets that the swarm stopped delivering. Without it the connection stays open
/// and the player buffers forever.
fn with_stall_timeout<S, T>(
    inner: S,
    stall: Duration,
) -> impl futures::Stream<Item = Result<T, std::io::Error>>
where
    S: futures::Stream<Item = Result<T, std::io::Error>> + Send + 'static,
    T: Send + 'static,
{
    futures::stream::unfold(
        (Box::pin(inner), false),
        move |(mut stream, done)| async move {
            if done {
                return None;
            }
            match tokio::time::timeout(stall, stream.as_mut().next()).await {
                Ok(Some(item)) => Some((item, (stream, false))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "stream stalled: no bytes arrived before the timeout",
                    )),
                    (stream, true),
                )),
            }
        },
    )
}

// ------------------------------------------------------------------- admin

#[derive(Deserialize)]
struct StatusFilter {
    #[serde(default)]
    status: Option<String>,
}

async fn admin_list_sources(
    State(st): State<AppState>,
    Query(q): Query<StatusFilter>,
) -> Result<Json<Vec<AdminSourceView>>, AppError> {
    let rows = match q.status.as_deref() {
        Some(status) => {
            validate_status(status)?;
            st.catalog.list_by_status(status).map_err(AppError::internal)?
        }
        None => st.catalog.list_all().map_err(AppError::internal)?,
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(admin_view(&st, row).await);
    }
    Ok(Json(out))
}

async fn admin_get_source(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
) -> Result<Json<AdminSourceView>, AppError> {
    let source = st
        .catalog
        .get(&key)
        .map_err(AppError::internal)?
        .ok_or_else(|| AppError::NotFound(format!("unknown source '{key}'")))?;
    Ok(Json(admin_view(&st, source).await))
}

#[derive(Deserialize)]
struct ImportSource {
    #[serde(default)]
    media_key: Option<String>,
    #[serde(default)]
    tmdb_id: Option<i64>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    episode: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    source_url: String,
    #[serde(default)]
    quality: Option<String>,
    #[serde(default)]
    priority: Option<i64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    expected_infohash: Option<String>,
    #[serde(default)]
    expected_size: Option<i64>,
    #[serde(default)]
    expected_runtime_secs: Option<i64>,
    #[serde(default)]
    file_path_hint: Option<String>,
    #[serde(default)]
    mime_hint: Option<String>,
}

async fn admin_import_source(
    State(st): State<AppState>,
    Json(body): Json<ImportSource>,
) -> Result<Json<AdminSourceView>, AppError> {
    let source_url = body.source_url.trim().to_string();
    if source_url.is_empty() {
        return Err(AppError::BadRequest("source_url is required".into()));
    }

    let kind = body.kind.unwrap_or_else(|| KIND_TORRENT.to_string());
    if kind != KIND_TORRENT && kind != KIND_EMBED {
        return Err(AppError::BadRequest(format!(
            "kind must be '{KIND_TORRENT}' or '{KIND_EMBED}', got '{kind}'"
        )));
    }

    let status = body
        .status
        .unwrap_or_else(|| STATUS_PENDING.to_string());
    validate_status(&status)?;

    let now = now_secs();
    let mut source = Source {
        media_key: body.media_key.unwrap_or_default().trim().to_string(),
        tmdb_id: body.tmdb_id,
        media_type: body.media_type.unwrap_or_else(|| MEDIA_MOVIE.to_string()),
        season: body.season,
        episode: body.episode,
        title: body.title.unwrap_or_default().trim().to_string(),
        year: body.year,
        license: body.license,
        kind,
        source_url,
        quality: body.quality,
        priority: body.priority.unwrap_or(100),
        status,
        provenance: "manual".to_string(),
        expected_infohash: body.expected_infohash,
        file_path_hint: body.file_path_hint,
        expected_size: body.expected_size,
        expected_runtime_secs: body.expected_runtime_secs,
        mime_hint: body.mime_hint,
        match_score: None,
        match_note: None,
        created_at: now,
        updated_at: now,
    };

    enrich_with_tmdb(&st, &mut source).await;

    if source.title.is_empty() {
        return Err(AppError::BadRequest(
            "title is required (set it, or supply tmdb_id with TMDB configured)".into(),
        ));
    }
    if source.media_key.is_empty() {
        source.media_key = source.derive_key().ok_or_else(|| {
            AppError::BadRequest(
                "media_key is required when the row has neither tmdb_id nor expected_infohash"
                    .into(),
            )
        })?;
    }
    if let Some(existing) = st
        .catalog
        .get(&source.media_key)
        .map_err(AppError::internal)?
    {
        // A rejected row is audit history, not a reservation. Re-importing the
        // same identity is how an admin retries with a better source, so it
        // replaces the row and returns it to the queue.
        if existing.status != STATUS_REJECTED {
            return Err(AppError::Conflict(format!(
                "'{}' already exists; use PATCH to correct it",
                source.media_key
            )));
        }
        source.created_at = existing.created_at;
        source.updated_at = now_secs();
        st.catalog.upsert(&source).map_err(AppError::internal)?;
        return Ok(Json(admin_view(&st, source).await));
    }

    st.catalog.upsert(&source).map_err(AppError::internal)?;
    Ok(Json(admin_view(&st, source).await))
}

#[derive(Deserialize)]
struct UpdateSource {
    #[serde(default)]
    tmdb_id: Option<i64>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    episode: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
    #[serde(default)]
    quality: Option<String>,
    #[serde(default)]
    priority: Option<i64>,
    #[serde(default)]
    expected_infohash: Option<String>,
    #[serde(default)]
    expected_size: Option<i64>,
    #[serde(default)]
    expected_runtime_secs: Option<i64>,
    #[serde(default)]
    file_path_hint: Option<String>,
    #[serde(default)]
    mime_hint: Option<String>,
}

async fn admin_update_source(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
    Json(body): Json<UpdateSource>,
) -> Result<Json<AdminSourceView>, AppError> {
    let mut source = st
        .catalog
        .get(&key)
        .map_err(AppError::internal)?
        .ok_or_else(|| AppError::NotFound(format!("unknown source '{key}'")))?;

    // Absent fields are left alone; Phase A cannot clear a field to NULL.
    if let Some(v) = body.tmdb_id {
        source.tmdb_id = Some(v);
    }
    if let Some(v) = body.media_type {
        source.media_type = v;
    }
    if let Some(v) = body.season {
        source.season = Some(v);
    }
    if let Some(v) = body.episode {
        source.episode = Some(v);
    }
    if let Some(v) = body.title {
        source.title = v;
    }
    if let Some(v) = body.year {
        source.year = Some(v);
    }
    if let Some(v) = body.license {
        source.license = Some(v);
    }
    if let Some(v) = body.kind {
        if v != KIND_TORRENT && v != KIND_EMBED {
            return Err(AppError::BadRequest(format!(
                "kind must be '{KIND_TORRENT}' or '{KIND_EMBED}'"
            )));
        }
        source.kind = v;
    }
    if let Some(v) = body.source_url {
        let v = v.trim().to_string();
        if v.is_empty() {
            return Err(AppError::BadRequest("source_url cannot be empty".into()));
        }
        source.source_url = v;
    }
    if let Some(v) = body.quality {
        source.quality = Some(v);
    }
    if let Some(v) = body.priority {
        source.priority = v;
    }
    if let Some(v) = body.expected_infohash {
        source.expected_infohash = Some(v);
    }
    if let Some(v) = body.expected_size {
        source.expected_size = Some(v);
    }
    if let Some(v) = body.expected_runtime_secs {
        source.expected_runtime_secs = Some(v);
    }
    if let Some(v) = body.file_path_hint {
        source.file_path_hint = Some(v);
    }
    if let Some(v) = body.mime_hint {
        source.mime_hint = Some(v);
    }
    if source.title.trim().is_empty() {
        return Err(AppError::BadRequest("title cannot be empty".into()));
    }

    source.updated_at = now_secs();
    enrich_with_tmdb(&st, &mut source).await;
    st.catalog.upsert(&source).map_err(AppError::internal)?;
    Ok(Json(admin_view(&st, source).await))
}

async fn admin_approve(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    set_review_status(&st, &key, STATUS_APPROVED).await
}

async fn admin_reject(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Rejected is terminal for playback: drop any active torrent and its files
    // so a rejected row cannot keep serving bytes.
    if st.engine.get(&key).await.is_some() {
        let _ = st.engine.remove(&key).await;
    }
    set_review_status(&st, &key, STATUS_REJECTED).await
}

async fn admin_unapprove(
    State(st): State<AppState>,
    AxumPath(key): AxumPath<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    if st.engine.get(&key).await.is_some() {
        let _ = st.engine.remove(&key).await;
    }
    set_review_status(&st, &key, STATUS_PENDING).await
}

async fn set_review_status(
    st: &AppState,
    key: &str,
    status: &str,
) -> Result<Json<serde_json::Value>, AppError> {
    let updated = st
        .catalog
        .set_status(key, status)
        .map_err(AppError::internal)?;
    if !updated {
        return Err(AppError::NotFound(format!("unknown source '{key}'")));
    }
    Ok(Json(json!({ "media_key": key, "status": status })))
}

async fn admin_by_tmdb(
    State(st): State<AppState>,
    AxumPath(tmdb_id): AxumPath<i64>,
) -> Result<Json<Vec<AdminSourceView>>, AppError> {
    let rows = st
        .catalog
        .by_tmdb_all(tmdb_id)
        .map_err(AppError::internal)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(admin_view(&st, row).await);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct CandidateParams {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    tmdb_id: Option<i64>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    episode: Option<i64>,
}

#[derive(Serialize)]
struct CandidateView {
    provenance: String,
    name: String,
    source_url: String,
    infohash: Option<String>,
    size_bytes: Option<i64>,
    seeders: Option<u32>,
    popularity: Option<u32>,
    quality: Option<String>,
    score: f32,
    verdict: &'static str,
    note: String,
}

/// Ask the configured resolver for sources that could satisfy a TMDB identity.
///
/// This is the "Use" button's other half: TMDB supplies the identity, this
/// supplies links. Results are scored by the same matcher used on import, and
/// the best match is only *offered* — approval is still a human action.
async fn admin_candidates(
    State(st): State<AppState>,
    Query(p): Query<CandidateParams>,
) -> Result<Json<Vec<CandidateView>>, AppError> {
    let resolver = st
        .resolver
        .as_ref()
        .ok_or_else(|| AppError::Unavailable("no source resolver configured".into()))?;

    let mut title = p.q.clone().unwrap_or_default().trim().to_string();
    let mut year = p.year;
    let mut media_type = p.media_type.clone().unwrap_or_else(|| MEDIA_MOVIE.to_string());
    let mut season = p.season;
    let mut episode = p.episode;
    let mut runtime = None;

    // Canonical identity when we have one: TMDB's title/year beat the query string.
    if let (Some(id), Some(tmdb)) = (p.tmdb_id, st.tmdb.as_ref()) {
        if let Ok(meta) = tmdb.lookup(&media_type, id, season, episode).await {
            title = meta.title;
            year = meta.year.or(year);
            runtime = meta.runtime_secs;
            season = meta.season.or(season);
            episode = meta.episode.or(episode);
            media_type = meta.media_type;
        }
    }

    if title.is_empty() {
        return Err(AppError::BadRequest(
            "provide q= or tmdb_id= to search for sources".into(),
        ));
    }

    let query = SearchQuery {
        tmdb_id: p.tmdb_id,
        media_type,
        title: title.clone(),
        year,
        season,
        episode,
    };
    let found = resolver
        .search(&query)
        .await
        .map_err(|e| AppError::Upstream(format!("{e:#}")))?;

    let target = Target {
        title,
        year,
        season,
        episode,
        runtime_secs: runtime,
        preferred_quality: None,
    };

    let mut views: Vec<CandidateView> = found
        .into_iter()
        .map(|c| {
            let scored = matcher::score(
                &target,
                &matcher::Candidate {
                    name: c.name.clone(),
                    year: None,
                    season: None,
                    episode: None,
                    runtime_secs: None,
                },
            );
            CandidateView {
                provenance: c.provenance,
                name: c.name,
                source_url: c.source_url,
                infohash: c.infohash,
                size_bytes: c.size_bytes,
                seeders: c.seeders,
                popularity: c.popularity,
                quality: c.quality,
                score: scored.score,
                verdict: scored.verdict,
                note: scored.note(),
            }
        })
        .collect();

    views.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(b.popularity.unwrap_or(0).cmp(&a.popularity.unwrap_or(0)))
            .then(b.seeders.unwrap_or(0).cmp(&a.seeders.unwrap_or(0)))
    });

    Ok(Json(views))
}

async fn admin_import_seed(State(st): State<AppState>) -> Result<Json<serde_json::Value>, AppError> {
    let count = st
        .catalog
        .import_seed(&st.seed_path)
        .map_err(AppError::internal)?;
    Ok(Json(json!({ "imported": count, "seed": st.seed_path.display().to_string() })))
}

async fn admin_stats(State(st): State<AppState>) -> Result<Json<serde_json::Value>, AppError> {
    Ok(Json(json!({
        "pending": st.catalog.count_by_status(STATUS_PENDING).map_err(AppError::internal)?,
        "approved": st.catalog.count_by_status(STATUS_APPROVED).map_err(AppError::internal)?,
        "rejected": st.catalog.count_by_status(STATUS_REJECTED).map_err(AppError::internal)?,
        "active": st.engine.active_keys().await.len(),
    })))
}

fn validate_status(status: &str) -> Result<(), AppError> {
    if [STATUS_PENDING, STATUS_APPROVED, STATUS_REJECTED].contains(&status) {
        Ok(())
    } else {
        Err(AppError::BadRequest(format!(
            "status must be pending, approved or rejected, got '{status}'"
        )))
    }
}

/// Fill missing metadata from TMDB and attach an advisory match score.
///
/// Never changes `status`: a strong score is a hint for the reviewer, not an
/// approval.
async fn enrich_with_tmdb(st: &AppState, source: &mut Source) {
    let Some(tmdb) = st.tmdb.as_ref() else {
        return;
    };
    let Some(tmdb_id) = source.tmdb_id else {
        return;
    };

    // Keep the admin-supplied values for scoring; TMDB is the target.
    let supplied_year = source.year;
    let supplied_runtime = source.expected_runtime_secs;

    match tmdb
        .lookup(&source.media_type, tmdb_id, source.season, source.episode)
        .await
    {
        Ok(meta) => {
            if source.title.trim().is_empty() {
                source.title = meta.title.clone();
            }
            if source.year.is_none() {
                source.year = meta.year;
            }
            if source.expected_runtime_secs.is_none() {
                source.expected_runtime_secs = meta.runtime_secs;
            }
            let candidate_name = {
                let name = matcher::name_from_source_url(&source.source_url);
                if name.trim().is_empty() {
                    source.title.clone()
                } else {
                    name
                }
            };
            let target = Target {
                title: meta.title.clone(),
                year: meta.year,
                season: source.season.or(meta.season),
                episode: source.episode.or(meta.episode),
                runtime_secs: meta.runtime_secs,
                preferred_quality: None,
            };
            let candidate = matcher::Candidate {
                name: candidate_name,
                year: supplied_year,
                season: source.season,
                episode: source.episode,
                runtime_secs: supplied_runtime,
            };
            let m = matcher::score(&target, &candidate);
            source.match_score = Some(m.score as f64);
            source.match_note = Some(m.note());
        }
        Err(e) => {
            warn!("tmdb enrichment for {} failed: {e:#}", source.media_key);
        }
    }
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

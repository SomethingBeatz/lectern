//! Lectern backend: document library, conversion, AI features and the web UI,
//! served over HTTP. Used by both the self-hosted server and the desktop app.

pub mod claude;
pub mod convert;
pub mod openai;
pub mod pdfimages;
pub mod pdfmath;
pub mod settings;
mod tts;
pub mod storage;
mod chats;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use futures::StreamExt;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::RwLock;

use claude::{ApiError, Chunk, Claude, DocInput};
use convert::Pandoc;
use openai::OpenAi;
use settings::{Active, AiSettings, Kind, PROVIDERS};
use storage::{Library, Meta, Progress};

const PAGES_PER_CHUNK: usize = 8;
const MAX_UPLOAD: usize = 512 * 1024 * 1024;

#[derive(RustEmbed)]
#[folder = "../../static"]
struct Assets;

pub struct Config {
    pub data_dir: PathBuf,
    /// Require this password (HTTP Basic, any username).
    pub password: Option<String>,
    /// Desktop app: require this random token, handed over once in the URL, then a cookie.
    pub local_token: Option<String>,
    /// Desktop app: lets the interface ask the app to check for updates.
    pub updates: Option<Updates>,
}

/// How the desktop app hooks its updater into the interface.
pub struct Updates {
    /// The installed version, shown in Settings.
    pub version: String,
    /// Each message asks the app to check for an update now (it answers in a native dialog).
    pub check: tokio::sync::mpsc::UnboundedSender<()>,
}

pub struct AppState {
    lib: Library,
    chats: chats::Chats,
    pandoc: Pandoc,
    claude: Claude,
    openai: OpenAi,
    tts: tts::Tts,
    /// AI service settings (keys from Settings, or environment variables when self-hosting).
    ai: RwLock<AiSettings>,
    data_dir: PathBuf,
    password: Option<String>,
    local_token: Option<String>,
    updates: Option<Updates>,
}

type Shared = Arc<AppState>;

pub fn kind_for(ext: &str) -> Option<&'static str> {
    match ext {
        "pdf" => Some("pdf"),
        "docx" => Some("docx"),
        "tex" => Some("tex"),
        "md" | "markdown" => Some("md"),
        "txt" => Some("txt"),
        _ => None,
    }
}

impl AppState {
    pub fn new(cfg: Config) -> Result<Shared> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        let state = Arc::new(AppState {
            lib: Library::open(cfg.data_dir.join("library"))?,
            chats: chats::Chats::open(cfg.data_dir.join("chats"))?,
            pandoc: Pandoc::new(&cfg.data_dir)?,
            claude: Claude::new(),
            openai: OpenAi::new(),
            tts: tts::Tts::new(),
            ai: RwLock::new(AiSettings::load(&cfg.data_dir)),
            data_dir: cfg.data_dir,
            password: cfg.password.filter(|p| !p.is_empty()),
            local_token: cfg.local_token,
            updates: cfg.updates,
        });
        if state.pandoc.path.is_none() {
            tracing::warn!("pandoc not found: Word and LaTeX import will fail");
        }
        Ok(state)
    }

    /// The AI service currently selected, if it's fully set up.
    async fn active_ai(&self) -> Option<Active> {
        self.ai.read().await.active()
    }
}

pub fn router(state: Shared) -> Router {
    resume_interrupted(&state);
    Router::new()
        .route("/", get(index))
        .route("/static/{*path}", get(static_file))
        .route("/healthz", get(|| async { Json(json!({"ok": true})) }))
        .route("/api/status", get(status))
        .route("/api/settings", get(get_settings).post(save_settings))
        .route("/api/settings/models", post(list_models))
        .route("/api/docs", get(list_docs).post(upload))
        .route("/api/docs/{id}", get(get_doc).patch(rename).delete(delete_doc))
        .route("/api/docs/{id}/original", get(get_original))
        .route("/api/docs/{id}/files/{*path}", get(get_media))
        .route("/api/docs/{id}/readalong", get(get_readalong))
        .route("/api/docs/{id}/pages/{page}", get(get_page_image))
        .route("/api/docs/{id}/enhance", post(start_enhance))
        .route("/api/chat", post(chat))
        .route("/api/update", post(check_for_update))
        .route("/api/tts", post(speak))
        .route("/api/chats", get(list_chats))
        .route("/api/chats/{id}", get(get_chat).put(save_chat).delete(delete_chat))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD))
        .layer(middleware::from_fn_with_state(state.clone(), gate))
        .layer(middleware::map_response(isolate))
        .with_state(state)
}

pub async fn serve(listener: tokio::net::TcpListener, state: Shared) -> Result<()> {
    axum::serve(listener, router(state)).await?;
    Ok(())
}

// ------------------------------------------------------------------ errors

struct AppError(StatusCode, String);

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"detail": self.1}))).into_response()
    }
}

impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
}

fn bad(msg: impl Into<String>) -> AppError {
    AppError(StatusCode::BAD_REQUEST, msg.into())
}

fn not_found() -> AppError {
    AppError(StatusCode::NOT_FOUND, "No such document".into())
}

type ApiResult<T> = Result<T, AppError>;

// ------------------------------------------------------------------ access control

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Cross-origin isolation lets the offline natural voice use several processor cores
/// (it's several times faster). Everything the page loads is either from Lectern itself
/// or fetched with CORS, so nothing else changes.
async fn isolate(mut res: Response) -> Response {
    let h = res.headers_mut();
    h.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    h.insert("cross-origin-embedder-policy", HeaderValue::from_static("require-corp"));
    res
}

async fn gate(State(st): State<Shared>, req: Request, next: Next) -> Response {
    if req.uri().path() == "/healthz" {
        return next.run(req).await;
    }
    if let Some(token) = &st.local_token {
        let cookie_ok = req
            .headers()
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .any(|c| c.trim().strip_prefix("lectern_token=").is_some_and(|v| ct_eq(v.as_bytes(), token.as_bytes())));
        if !cookie_ok {
            // First load from the desktop app: ?token=... sets the cookie, then redirect.
            let query_ok = req
                .uri()
                .query()
                .unwrap_or("")
                .split('&')
                .any(|kv| kv.strip_prefix("token=").is_some_and(|v| ct_eq(v.as_bytes(), token.as_bytes())));
            if !query_ok {
                return (StatusCode::UNAUTHORIZED, "Not authorised").into_response();
            }
            let mut resp = Response::builder()
                .status(StatusCode::SEE_OTHER)
                .header(header::LOCATION, req.uri().path())
                .body(Body::empty())
                .unwrap();
            resp.headers_mut().insert(
                header::SET_COOKIE,
                HeaderValue::from_str(&format!("lectern_token={token}; Path=/; HttpOnly; SameSite=Strict")).unwrap(),
            );
            return resp;
        }
    }
    if let Some(password) = &st.password {
        let given = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Basic ").or_else(|| v.strip_prefix("basic ")))
            .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b.trim()).ok())
            .and_then(|b| String::from_utf8(b).ok())
            .map(|s| s.split_once(':').map(|(_, p)| p.to_string()).unwrap_or_default());
        if !given.is_some_and(|g| ct_eq(g.as_bytes(), password.as_bytes())) {
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(header::WWW_AUTHENTICATE, r#"Basic realm="Lectern""#)
                .body(Body::from("Password required"))
                .unwrap();
        }
    }
    next.run(req).await
}

// ------------------------------------------------------------------ static UI

fn asset(path: &str) -> Response {
    match Assets::get(path) {
        Some(file) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            let cache = if path.starts_with("vendor/") { "public, max-age=604800" } else { "no-cache" };
            ([(header::CONTENT_TYPE, mime.as_ref().to_string()), (header::CACHE_CONTROL, cache.to_string())], file.data)
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn index() -> Response {
    asset("index.html")
}

async fn static_file(Path(path): Path<String>) -> Response {
    asset(&path)
}

// ------------------------------------------------------------------ background jobs

fn resume_interrupted(st: &Shared) {
    for meta in st.lib.list() {
        if meta.status == "converting" {
            tokio::spawn(convert_job(st.clone(), meta.id));
        } else if meta.enhancing {
            let _ = st.lib.update(&meta.id, |m| m.enhancing = false);
        }
    }
}

async fn convert_job(st: Shared, id: String) {
    let result = convert_doc(&st, &id).await;
    if let Err(e) = result {
        let _ = st.lib.update(&id, |m| {
            m.status = "error".into();
            m.error = Some(e.to_string());
        });
    }
}

async fn convert_doc(st: &Shared, id: &str) -> Result<()> {
    let meta = st.lib.read(id)?;
    let dir = st.lib.dir(id).ok_or_else(|| anyhow::anyhow!("missing"))?;
    let src = dir.join(&meta.file);
    if meta.kind == "pdf" {
        let bytes = tokio::fs::read(&src).await?;
        let (st2, dir2, id2) = (st.clone(), dir.clone(), id.to_string());
        let (html, md, pages, source) = tokio::task::spawn_blocking(move || -> Result<_> {
            let pages = convert::pdf_page_count(&bytes).ok();
            // Text with its pictures, and equations rebuilt offline where the PDF has them.
            if let Some(doc) = convert::pdf_layout(&bytes, &dir2) {
                match st2.pandoc.markdown_to_html(&doc.markdown, &dir2) {
                    Ok(html) => {
                        let manifest: Vec<_> = doc.pictures.iter().map(|(page, path)| json!({"page": page, "path": path})).collect();
                        std::fs::write(dir2.join(PICTURES_FILE), serde_json::to_vec(&manifest)?)?;
                        let source = if doc.has_maths { "pdf-maths" } else { "pdf-text" };
                        return Ok((convert::link_media(&html, &id2), doc.markdown, pages, source));
                    }
                    Err(e) => tracing::warn!("PDF layout couldn't be converted, using plain text: {e}"),
                }
            }
            let (html, md) = convert::pdf_text(&bytes)?;
            Ok((html, md, pages, "pdf-text"))
        })
        .await??;
        std::fs::write(dir.join("content.html"), html)?;
        std::fs::write(dir.join("content.md"), md)?;
        st.lib.update(id, |m| {
            m.status = "ready".into();
            m.source = Some(source.into());
            m.pages = pages;
        })?;
        if st.active_ai().await.is_some() {
            enhance_job(st.clone(), id.to_string()).await;
        }
    } else {
        let st2 = st.clone();
        let (kind, id2) = (meta.kind.clone(), id.to_string());
        let (html, md) = tokio::task::spawn_blocking(move || st2.pandoc.convert(&src, &kind, &id2)).await??;
        std::fs::write(dir.join("content.html"), html)?;
        std::fs::write(dir.join("content.md"), md)?;
        st.lib.update(id, |m| {
            m.status = "ready".into();
            m.source = Some("pandoc".into());
        })?;
    }
    Ok(())
}

/// Pictures cut out of a PDF on import, as JSON [{page, path}], for placing in AI transcripts.
const PICTURES_FILE: &str = "pdf-pictures.json";

/// Re-read a PDF with the AI service so its maths becomes real LaTeX.
async fn enhance_job(st: Shared, id: String) {
    if let Err(e) = enhance_doc(&st, &id).await {
        let _ = st.lib.update(&id, |m| {
            m.enhancing = false;
            m.enhance_error = Some(e.to_string());
        });
    }
}

/// A piece of the PDF to transcribe: pages `first..=last` as a PDF (Claude) or a page image.
struct Piece {
    first: usize,
    last: usize,
    data: Vec<u8>,
}

async fn enhance_doc(st: &Shared, id: &str) -> Result<()> {
    let ai = st.active_ai().await.ok_or_else(|| anyhow::anyhow!("no AI service is set up"))?;
    let meta = st.lib.read(id)?;
    let dir = st.lib.dir(id).ok_or_else(|| anyhow::anyhow!("missing"))?;
    let bytes = tokio::fs::read(dir.join(&meta.file)).await?;
    st.lib.update(id, |m| {
        m.enhancing = true;
        m.progress = Some(Progress::default());
        m.enhance_error = None;
    })?;
    // Claude reads PDFs directly, 8 pages per request. Other services get one page image
    // per request, fewer at a time because free tiers rate-limit.
    let (pieces, parallel) = tokio::task::spawn_blocking({
        let kind = ai.kind;
        move || -> Result<(Vec<Piece>, usize)> {
            Ok(match kind {
                Kind::Anthropic => (
                    convert::pdf_chunks(&bytes, PAGES_PER_CHUNK)?
                        .into_iter()
                        .map(|(first, last, data)| Piece { first, last, data })
                        .collect(),
                    4,
                ),
                Kind::OpenAiCompatible => (
                    convert::pdf_page_pngs(&bytes)?
                        .into_iter()
                        .enumerate()
                        .map(|(i, data)| Piece { first: i + 1, last: i + 1, data })
                        .collect(),
                    2,
                ),
            })
        }
    })
    .await??;
    let total = pieces.len();
    st.lib.update(id, |m| m.progress = Some(Progress { done: 0, total }))?;

    let done = Arc::new(AtomicUsize::new(0));
    // (first_page, last_page, transcription or error), in page order.
    let results: Vec<(usize, usize, Result<String, ApiError>)> = futures::stream::iter(pieces)
        .map(|piece| {
            let (st, ai, done, id) = (st.clone(), ai.clone(), done.clone(), id.to_string());
            async move {
                let r = match ai.kind {
                    Kind::Anthropic => st.claude.transcribe_pdf(&ai.api_key, &ai.model, &piece.data, piece.first, piece.last).await,
                    Kind::OpenAiCompatible => st.openai.transcribe_page(&ai, &piece.data, piece.first).await,
                };
                let n = done.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = st.lib.update(&id, |m| m.progress = Some(Progress { done: n, total }));
                (piece.first, piece.last, r)
            }
        })
        .buffered(parallel) // keeps page order
        .collect()
        .await;

    let page_label = |a: usize, b: usize| if a == b { format!("page {a}") } else { format!("pages {a}–{b}") };
    let failures: Vec<String> = results
        .iter()
        .filter_map(|(first, last, r)| r.as_ref().err().map(|e| format!("{}: {e}", page_label(*first, *last))))
        .collect();
    if failures.len() == results.len() {
        // Every request failed the same way most of the time; show one clear reason.
        let reason = results.iter().find_map(|(_, _, r)| r.as_ref().err()).map(|e| e.to_string());
        anyhow::bail!(reason.unwrap_or_else(|| "transcription failed".into()));
    }
    let md = results
        .iter()
        .map(|(first, last, r)| match r {
            Ok(text) => strip_code_fence(text),
            Err(_) => format!("[[PAGE {first}]]\n\n*[{} could not be transcribed.]*", page_label(*first, *last)),
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    // Keep the PDF's pictures: they go where the transcription describes a figure.
    let pictures: Vec<(usize, String)> = std::fs::read(dir.join(PICTURES_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<serde_json::Value>>(&b).ok())
        .unwrap_or_default()
        .iter()
        .filter_map(|v| Some((v["page"].as_u64()? as usize, v["path"].as_str()?.to_string())))
        .collect();
    let md = convert::add_pictures_to_transcript(&md, &pictures);
    let st2 = st.clone();
    let (md2, dir2) = (md.clone(), dir.clone());
    let html = tokio::task::spawn_blocking(move || st2.pandoc.markdown_to_html(&md2, &dir2)).await??;
    let html = convert::link_media(&html, id);
    std::fs::write(dir.join("content.md"), md)?;
    std::fs::write(dir.join("content.html"), html)?;
    st.lib.update(id, |m| {
        m.enhancing = false;
        m.source = Some("ai".into());
        m.enhance_error = (!failures.is_empty()).then(|| failures.join("; "));
    })?;
    Ok(())
}

/// Some models wrap their whole answer in ```markdown … ```; unwrap it.
fn strip_code_fence(text: &str) -> String {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix("```") {
        if let Some(body) = rest.strip_suffix("```") {
            return body.split_once('\n').map(|(_, b)| b).unwrap_or(body).trim().to_string();
        }
    }
    t.to_string()
}

// ------------------------------------------------------------------ API handlers

async fn status(State(st): State<Shared>) -> Json<serde_json::Value> {
    Json(match st.active_ai().await {
        Some(a) => json!({"ai": true, "provider": a.id, "provider_label": a.label, "model": a.model}),
        None => json!({"ai": false}),
    })
}

/// Services, whether each has a key saved, and the chosen model. Keys are never returned.
async fn get_settings(State(st): State<Shared>) -> Json<serde_json::Value> {
    let ai = st.ai.read().await;
    let providers: Vec<_> = PROVIDERS
        .iter()
        .map(|p| {
            let saved = ai.providers.get(p.id).cloned().unwrap_or_default();
            json!({
                "id": p.id, "label": p.label, "note": p.note, "key_url": p.key_url,
                "needs_base_url": p.base_url.is_none(),
                "has_key": saved.api_key.as_deref().is_some_and(|k| !k.trim().is_empty()),
                "model": saved.model.or(p.default_model.map(str::to_string)),
                "base_url": saved.base_url,
                "ready": ai.resolve(p.id).is_some(),
            })
        })
        .collect();
    let app = st.updates.as_ref().map(|u| json!({"version": u.version}));
    // Gemini voices need a Gemini key, whichever service the assistant uses.
    let speech = json!({"gemini": ai.key_for("gemini").is_some()});
    Json(json!({"active": ai.active, "providers": providers, "app": app, "speech": speech}))
}

/// Previous conversations, newest first.
async fn list_chats(State(st): State<Shared>) -> Json<Vec<chats::Summary>> {
    Json(st.chats.list().await)
}

async fn get_chat(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<Json<chats::Chat>> {
    st.chats.get(&id).await.map(Json).ok_or_else(|| AppError(StatusCode::NOT_FOUND, "That conversation no longer exists.".into()))
}

async fn save_chat(State(st): State<Shared>, Path(id): Path<String>, Json(chat): Json<chats::Chat>) -> ApiResult<Json<serde_json::Value>> {
    if !st.chats.save(&id, chat).await? {
        return Err(bad("Bad conversation id."));
    }
    Ok(Json(json!({"ok": true})))
}

async fn delete_chat(State(st): State<Shared>, Path(id): Path<String>) -> Json<serde_json::Value> {
    Json(json!({"ok": st.chats.delete(&id).await}))
}

#[derive(Deserialize)]
struct SpeakForm {
    text: String,
    voice: String,
}

/// Read a passage aloud in a Gemini voice (WAV). Saved clips are reused.
async fn speak(State(st): State<Shared>, Json(f): Json<SpeakForm>) -> ApiResult<Response> {
    let text = f.text.trim();
    if text.is_empty() || text.chars().count() > tts::MAX_CHARS {
        return Err(bad("Nothing to read, or too much at once."));
    }
    if f.voice.is_empty() || f.voice.len() > 32 || !f.voice.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err(bad("Unknown voice."));
    }
    let Some((key, base_url)) = st.ai.read().await.key_for("gemini") else {
        return Err(bad("Gemini voices need a Gemini API key. Add one in Settings (it's free)."));
    };
    let audio = st
        .tts
        .speak(&base_url, &key, &f.voice, text, &st.data_dir.join("speech"))
        .await
        .map_err(|e| match e {
            ApiError::Auth => bad("Your Gemini API key was not accepted. Update it in Settings."),
            other => bad(other.to_string()),
        })?;
    Ok(([(header::CONTENT_TYPE, "audio/wav"), (header::CACHE_CONTROL, "private, max-age=604800")], audio).into_response())
}

/// Desktop app: check for an update now. The app shows the result in a native dialog.
async fn check_for_update(State(st): State<Shared>) -> Response {
    match &st.updates {
        Some(u) if u.check.send(()).is_ok() => (StatusCode::ACCEPTED, Json(json!({"ok": true}))).into_response(),
        _ => (StatusCode::NOT_FOUND, Json(json!({"detail": "Updates are only available in the desktop app."}))).into_response(),
    }
}

#[derive(Deserialize)]
struct ProviderForm {
    provider: String,
    /// Omitted or empty: keep the saved key.
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

/// Combine what the form sent with what's saved, giving request details to test with.
async fn form_to_active(st: &Shared, f: &ProviderForm, need_model: bool) -> ApiResult<Active> {
    let info = settings::provider(&f.provider).ok_or_else(|| bad("Unknown AI service."))?;
    let mut ai = st.ai.read().await.clone();
    let entry = ai.providers.entry(info.id.into()).or_default();
    if let Some(k) = f.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
        entry.api_key = Some(k.to_string());
    }
    if let Some(u) = f.base_url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        if !(u.starts_with("http://") || u.starts_with("https://")) {
            return Err(bad("The address must start with http:// or https://"));
        }
        entry.base_url = Some(u.to_string());
    }
    // A placeholder model lets us list models before one is chosen.
    let placeholder = !need_model && entry.model.is_none() && info.default_model.is_none();
    if let Some(m) = f.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        entry.model = Some(m.to_string());
    } else if placeholder {
        entry.model = Some("-".into());
    }
    if entry.api_key.is_none() {
        return Err(bad("Enter an API key."));
    }
    if info.base_url.is_none() && entry.base_url.is_none() {
        return Err(bad("Enter the service's API address, e.g. https://api.example.com/v1"));
    }
    ai.resolve(info.id).ok_or_else(|| bad("Choose a model."))
}

async fn fetch_models(st: &Shared, a: &Active) -> ApiResult<Vec<openai::ModelInfo>> {
    let r = match a.kind {
        Kind::Anthropic => st.claude.list_models(&a.api_key).await,
        Kind::OpenAiCompatible => st.openai.list_models(a).await,
    };
    r.map_err(|e| match e {
        ApiError::Auth => bad("That API key was not accepted."),
        other => bad(other.to_string()),
    })
}

/// Check the key and list the models it can use.
async fn list_models(State(st): State<Shared>, Json(f): Json<ProviderForm>) -> ApiResult<Json<serde_json::Value>> {
    let a = form_to_active(&st, &f, false).await?;
    let models = fetch_models(&st, &a).await?;
    Ok(Json(json!({"models": models})))
}

/// Save a service's key/model/address and make it the active one.
async fn save_settings(State(st): State<Shared>, Json(f): Json<ProviderForm>) -> ApiResult<Json<serde_json::Value>> {
    let a = form_to_active(&st, &f, true).await?;
    fetch_models(&st, &a).await?; // proves the key and address work
    let mut ai = st.ai.write().await;
    let entry = ai.providers.entry(a.id.into()).or_default();
    entry.api_key = Some(a.api_key.clone());
    entry.model = Some(a.model.clone());
    if settings::provider(a.id).is_some_and(|p| p.base_url.is_none()) {
        entry.base_url = Some(a.base_url.clone());
    }
    ai.active = Some(a.id.to_string());
    ai.save(&st.data_dir)?;
    Ok(Json(json!({"ai": true, "provider": a.id, "provider_label": a.label, "model": a.model})))
}

async fn list_docs(State(st): State<Shared>) -> Json<Vec<Meta>> {
    Json(st.lib.list())
}

async fn upload(State(st): State<Shared>, mut form: Multipart) -> ApiResult<Json<Vec<Meta>>> {
    let mut files = Vec::new();
    while let Some(field) = form.next_field().await.map_err(|e| bad(e.to_string()))? {
        let raw = field.file_name().unwrap_or("document").to_string();
        let name = std::path::Path::new(&raw).file_name().and_then(|n| n.to_str()).unwrap_or("document").to_string();
        let data = field.bytes().await.map_err(|e| bad(e.to_string()))?;
        files.push((name, data));
    }
    // Check every file before importing any, so one bad file doesn't half-import a batch.
    for (name, _) in &files {
        let ext = std::path::Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
        if ext == "doc" {
            return Err(bad(format!("{name}: the old .doc format isn't supported. Open it in Word and save as .docx.")));
        }
        if kind_for(&ext).is_none() {
            return Err(bad(format!("{name}: unsupported file type. Use PDF, Word (.docx), LaTeX (.tex), Markdown or text.")));
        }
    }
    let mut created = Vec::new();
    for (name, data) in files {
        let path = std::path::Path::new(&name);
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let dir = st.lib.new_dir(&id)?;
        let file = format!("original.{ext}");
        std::fs::write(dir.join(&file), &data).map_err(anyhow::Error::from)?;
        let meta = Meta {
            id: id.clone(),
            name: path.file_stem().and_then(|s| s.to_str()).unwrap_or("document").to_string(),
            filename: name.clone(),
            file,
            kind: kind_for(&ext).unwrap().to_string(),
            status: "converting".into(),
            created: storage::now(),
            source: None,
            pages: None,
            error: None,
            enhancing: false,
            progress: None,
            enhance_error: None,
        };
        st.lib.create(&meta)?;
        tokio::spawn(convert_job(st.clone(), id));
        created.push(meta);
    }
    Ok(Json(created))
}

async fn get_doc(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    let dir = st.lib.dir(&id).ok_or_else(not_found)?;
    let meta = st.lib.read(&id)?;
    let html = std::fs::read_to_string(dir.join("content.html")).unwrap_or_default();
    let mut v = serde_json::to_value(meta).map_err(anyhow::Error::from)?;
    v["html"] = json!(html);
    Ok(Json(v))
}

fn file_response(path: &std::path::Path, download_name: Option<&str>) -> ApiResult<Response> {
    let data = std::fs::read(path).map_err(|_| not_found())?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_str(mime.as_ref()).unwrap());
    if let Some(name) = download_name {
        let safe: String = name.chars().filter(|c| !c.is_control() && *c != '"').collect();
        if let Ok(v) = HeaderValue::from_str(&format!("inline; filename=\"{}\"", safe.replace(|c: char| !c.is_ascii(), "_"))) {
            headers.insert(header::CONTENT_DISPOSITION, v);
        }
    }
    Ok((headers, data).into_response())
}

async fn get_original(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<Response> {
    let dir = st.lib.dir(&id).ok_or_else(not_found)?;
    let meta = st.lib.read(&id)?;
    file_response(&dir.join(&meta.file), Some(&meta.filename))
}

async fn get_media(State(st): State<Shared>, Path((id, path)): Path<(String, String)>) -> ApiResult<Response> {
    let dir = st.lib.dir(&id).ok_or_else(not_found)?;
    let media = dir.join("media").canonicalize().map_err(|_| not_found())?;
    let target = dir.join(&path).canonicalize().map_err(|_| not_found())?;
    if !target.starts_with(&media) || !target.is_file() {
        return Err(not_found());
    }
    file_response(&target, None)
}

/// Cached read-along data; the version in the name lets a better splitter replace old files.
const READALONG_FILE: &str = "readalong-v3.json";
/// Width of rendered page images, in pixels (sharp on high-resolution screens).
const PAGE_WIDTH: f64 = 1400.0;

/// Sentences and their positions on the original pages, built on first use.
async fn get_readalong(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<Response> {
    let dir = st.lib.dir(&id).ok_or_else(not_found)?;
    let meta = st.lib.read(&id)?;
    if meta.kind != "pdf" {
        return Err(not_found());
    }
    let cached = dir.join(READALONG_FILE);
    if !cached.is_file() {
        let src = dir.join(&meta.file);
        let data = tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>> {
            let bytes = std::fs::read(src)?;
            Ok(match convert::pdf_readalong(&bytes) {
                Some(v) => Some(serde_json::to_vec(&v)?),
                None => None,
            })
        })
        .await
        .map_err(anyhow::Error::from)??;
        let Some(data) = data else {
            return Err(AppError(StatusCode::NOT_FOUND, "This PDF has no text to read along with.".into()));
        };
        let tmp = dir.join(format!("{READALONG_FILE}.tmp"));
        std::fs::write(&tmp, &data).map_err(anyhow::Error::from)?;
        std::fs::rename(&tmp, &cached).map_err(anyhow::Error::from)?;
    }
    file_response(&cached, None)
}

/// One page of the original PDF as an image, rendered on first use and cached.
async fn get_page_image(State(st): State<Shared>, Path((id, page)): Path<(String, usize)>) -> ApiResult<Response> {
    let dir = st.lib.dir(&id).ok_or_else(not_found)?;
    let meta = st.lib.read(&id)?;
    if meta.kind != "pdf" || page == 0 || meta.pages.is_some_and(|n| page > n) {
        return Err(not_found());
    }
    let cached = dir.join("pages").join(format!("p{page}.png"));
    if !cached.is_file() {
        let src = dir.join(&meta.file);
        let png = tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>> {
            let bytes = std::fs::read(src)?;
            Ok(crate::pdfimages::render_page(&bytes, page, PAGE_WIDTH))
        })
        .await
        .map_err(anyhow::Error::from)??
        .ok_or_else(not_found)?;
        std::fs::create_dir_all(dir.join("pages")).map_err(anyhow::Error::from)?;
        let tmp = cached.with_extension("tmp");
        std::fs::write(&tmp, &png).map_err(anyhow::Error::from)?;
        std::fs::rename(&tmp, &cached).map_err(anyhow::Error::from)?;
    }
    let mut resp = file_response(&cached, None)?;
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=604800"));
    Ok(resp)
}

async fn start_enhance(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<Json<Meta>> {
    st.lib.dir(&id).ok_or_else(not_found)?;
    let meta = st.lib.read(&id)?;
    if meta.kind != "pdf" {
        return Err(bad("Only PDFs need AI maths transcription."));
    }
    if st.active_ai().await.is_none() {
        return Err(bad("Connect an AI service in Settings first."));
    }
    if meta.enhancing {
        return Ok(Json(meta));
    }
    let meta = st.lib.update(&id, |m| {
        m.enhancing = true;
        m.progress = Some(Progress::default());
    })?;
    tokio::spawn(enhance_job(st.clone(), id));
    Ok(Json(meta))
}

#[derive(Deserialize)]
struct Rename {
    name: String,
}

async fn rename(State(st): State<Shared>, Path(id): Path<String>, Json(r): Json<Rename>) -> ApiResult<Json<Meta>> {
    st.lib.dir(&id).ok_or_else(not_found)?;
    let name = r.name.trim().to_string();
    Ok(Json(st.lib.update(&id, |m| m.name = if name.is_empty() { "Untitled".into() } else { name })?))
}

async fn delete_doc(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    st.lib.dir(&id).ok_or_else(not_found)?;
    st.lib.delete(&id)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct Turn {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ChatRequest {
    doc_ids: Vec<String>,
    messages: Vec<Turn>,
}

async fn chat(State(st): State<Shared>, Json(req): Json<ChatRequest>) -> ApiResult<Response> {
    let ai = st
        .active_ai()
        .await
        .ok_or_else(|| bad("Connect an AI service in Settings to use the study assistant."))?;
    let mut docs = Vec::new();
    for id in &req.doc_ids {
        let dir = st.lib.dir(id).ok_or_else(not_found)?;
        let meta = st.lib.read(id)?;
        if meta.status != "ready" {
            continue;
        }
        // PDFs not yet transcribed: Claude reads the original PDF; other services get its text.
        if meta.kind == "pdf" && meta.source.as_deref() != Some("ai") {
            let text = std::fs::read_to_string(dir.join("content.md")).unwrap_or_default();
            let bytes = if ai.kind == Kind::Anthropic {
                std::fs::read(dir.join(&meta.file)).map_err(anyhow::Error::from)?
            } else {
                Vec::new()
            };
            docs.push(DocInput::Pdf { name: meta.name, bytes, text });
        } else {
            let markdown = std::fs::read_to_string(dir.join("content.md")).unwrap_or_default();
            docs.push(DocInput::Text { name: meta.name, markdown });
        }
    }
    let history = req
        .messages
        .into_iter()
        .filter(|t| t.role == "user" || t.role == "assistant")
        .map(|t| (t.role, t.content))
        .collect();

    let ev = |v: serde_json::Value| Ok::<_, std::convert::Infallible>(Event::default().data(v.to_string()));
    let stream = match ai.kind {
        Kind::Anthropic => st.claude.chat(&ai.api_key, &ai.model, docs, history).await.map(|s| s.boxed()),
        Kind::OpenAiCompatible => st.openai.chat(&ai, docs, history).await.map(|s| s.boxed()),
    };
    let events = match stream {
        Ok(stream) => stream
            .map(move |item| match item {
                Ok(Chunk::Text(t)) => ev(json!({"type": "text", "text": t})),
                Err(e) => ev(json!({"type": "error", "message": e.to_string()})),
            })
            .chain(futures::stream::once(async move { ev(json!({"type": "done"})) }))
            .boxed(),
        Err(e) => futures::stream::once(async move { ev(json!({"type": "error", "message": e.to_string()})) }).boxed(),
    };
    Ok(Sse::new(events).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use tower::ServiceExt;

    fn app(password: Option<&str>, token: Option<&str>) -> Router {
        let dir = std::env::temp_dir().join(format!("lectern-test-{}", uuid::Uuid::new_v4().simple()));
        router(
            AppState::new(Config {
                data_dir: dir,
                password: password.map(str::to_string),
                local_token: token.map(str::to_string),
                updates: None,
            })
            .unwrap(),
        )
    }

    async fn get(app: &Router, uri: &str, headers: &[(&str, &str)]) -> Response {
        let mut req = Request::get(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn desktop_token_is_exchanged_for_cookie() {
        let app = app(None, Some("abc123"));
        assert_eq!(get(&app, "/api/docs", &[]).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/?token=wrong", &[]).await.status(), StatusCode::UNAUTHORIZED);
        let first = get(&app, "/?token=abc123", &[]).await;
        assert_eq!(first.status(), StatusCode::SEE_OTHER);
        let cookie = first.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
        assert_eq!(cookie, "lectern_token=abc123");
        assert_eq!(get(&app, "/api/docs", &[("cookie", &cookie)]).await.status(), StatusCode::OK);
        assert_eq!(get(&app, "/healthz", &[]).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn update_button_reaches_the_desktop_app() {
        let post = |app: &Router| app.clone().oneshot(Request::post("/api/update").body(Body::empty()).unwrap());
        // Self-hosted: no updater, and Settings doesn't offer one.
        let server = app(None, None);
        assert_eq!(post(&server).await.unwrap().status(), StatusCode::NOT_FOUND);

        let (check, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let dir = std::env::temp_dir().join(format!("lectern-test-{}", uuid::Uuid::new_v4().simple()));
        let desktop = router(
            AppState::new(Config {
                data_dir: dir,
                password: None,
                local_token: None,
                updates: Some(Updates { version: "9.8.7".into(), check }),
            })
            .unwrap(),
        );
        let settings = get(&desktop, "/api/settings", &[]).await;
        let body = axum::body::to_bytes(settings.into_body(), usize::MAX).await.unwrap();
        let settings: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(settings["app"]["version"], "9.8.7");
        assert_eq!(post(&desktop).await.unwrap().status(), StatusCode::ACCEPTED);
        assert!(requests.try_recv().is_ok());
    }

    #[tokio::test]
    async fn gemini_voices_need_a_key_and_isolate_the_page() {
        let app = app(None, None);
        let post = |body: &str| {
            Request::post("/api/tts").header("content-type", "application/json").body(Body::from(body.to_string())).unwrap()
        };
        let res = app.clone().oneshot(post(r#"{"text":"Hello.","voice":"Kore"}"#)).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("Gemini API key"));
        let res = app.clone().oneshot(post(r#"{"text":"Hello.","voice":"../x"}"#)).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        let settings = get(&app, "/api/settings", &[]).await;
        assert_eq!(settings.headers()["cross-origin-embedder-policy"], "require-corp");
        let body = axum::body::to_bytes(settings.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["speech"]["gemini"], false);
    }

    #[tokio::test]
    async fn password_gate() {
        let app = app(Some("s3cret"), None);
        let ok = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("any:s3cret"));
        let bad = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("any:nope"));
        assert_eq!(get(&app, "/api/docs", &[]).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/api/docs", &[("authorization", &bad)]).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/api/docs", &[("authorization", &ok)]).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn serves_ui_and_rejects_bad_ids() {
        let app = app(None, None);
        let index = get(&app, "/", &[]).await;
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(get(&app, "/static/vendor/katex/katex.min.js", &[]).await.status(), StatusCode::OK);
        assert_eq!(get(&app, "/api/docs/../../etc", &[]).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(get(&app, "/api/docs/zzzz", &[]).await.status(), StatusCode::NOT_FOUND);
    }
}

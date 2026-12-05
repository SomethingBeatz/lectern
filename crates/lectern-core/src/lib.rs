//! Lectern backend: document library, conversion, Claude features and the web UI,
//! served over HTTP. Used by both the self-hosted server and the desktop app.

pub mod claude;
pub mod convert;
pub mod storage;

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
    /// API key from the environment; a key saved in Settings takes precedence.
    pub api_key: Option<String>,
}

pub struct AppState {
    lib: Library,
    pandoc: Pandoc,
    claude: Claude,
    key: RwLock<Option<String>>,
    settings_file: PathBuf,
    password: Option<String>,
    local_token: Option<String>,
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
        let settings_file = cfg.data_dir.join("settings.env");
        let saved_key = dotenvy::from_path_iter(&settings_file)
            .ok()
            .and_then(|it| it.flatten().find(|(k, _)| k == "ANTHROPIC_API_KEY").map(|(_, v)| v));
        let key = saved_key.or(cfg.api_key).filter(|k| !k.trim().is_empty());
        let state = Arc::new(AppState {
            lib: Library::open(cfg.data_dir.join("library"))?,
            pandoc: Pandoc::new(&cfg.data_dir)?,
            claude: Claude::new(),
            key: RwLock::new(key),
            settings_file,
            password: cfg.password.filter(|p| !p.is_empty()),
            local_token: cfg.local_token,
        });
        if state.pandoc.path.is_none() {
            tracing::warn!("pandoc not found: Word and LaTeX import will fail");
        }
        Ok(state)
    }

    async fn api_key(&self) -> Option<String> {
        self.key.read().await.clone()
    }
}

pub fn router(state: Shared) -> Router {
    resume_interrupted(&state);
    Router::new()
        .route("/", get(index))
        .route("/static/{*path}", get(static_file))
        .route("/healthz", get(|| async { Json(json!({"ok": true})) }))
        .route("/api/status", get(status))
        .route("/api/settings", post(save_settings))
        .route("/api/docs", get(list_docs).post(upload))
        .route("/api/docs/{id}", get(get_doc).patch(rename).delete(delete_doc))
        .route("/api/docs/{id}/original", get(get_original))
        .route("/api/docs/{id}/files/{*path}", get(get_media))
        .route("/api/docs/{id}/enhance", post(start_enhance))
        .route("/api/chat", post(chat))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD))
        .layer(middleware::from_fn_with_state(state.clone(), gate))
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
        let (html, md, pages) = tokio::task::spawn_blocking(move || -> Result<_> {
            let pages = convert::pdf_page_count(&bytes).ok();
            let (html, md) = convert::pdf_text(&bytes)?;
            Ok((html, md, pages))
        })
        .await??;
        std::fs::write(dir.join("content.html"), html)?;
        std::fs::write(dir.join("content.md"), md)?;
        st.lib.update(id, |m| {
            m.status = "ready".into();
            m.source = Some("pdf-text".into());
            m.pages = pages;
        })?;
        if st.api_key().await.is_some() {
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

/// Re-read a PDF with Claude so its maths becomes real LaTeX.
async fn enhance_job(st: Shared, id: String) {
    if let Err(e) = enhance_doc(&st, &id).await {
        let _ = st.lib.update(&id, |m| {
            m.enhancing = false;
            m.enhance_error = Some(e.to_string());
        });
    }
}

async fn enhance_doc(st: &Shared, id: &str) -> Result<()> {
    let key = st.api_key().await.ok_or_else(|| anyhow::anyhow!("no API key"))?;
    let meta = st.lib.read(id)?;
    let dir = st.lib.dir(id).ok_or_else(|| anyhow::anyhow!("missing"))?;
    let bytes = tokio::fs::read(dir.join(&meta.file)).await?;
    let chunks = tokio::task::spawn_blocking(move || convert::pdf_chunks(&bytes, PAGES_PER_CHUNK)).await??;
    let total = chunks.len();
    st.lib.update(id, |m| {
        m.enhancing = true;
        m.progress = Some(Progress { done: 0, total });
        m.enhance_error = None;
    })?;

    let done = Arc::new(AtomicUsize::new(0));
    // (first_page, last_page, transcription or error), in page order.
    let results: Vec<(usize, usize, Result<String, ApiError>)> = futures::stream::iter(chunks)
        .map(|(first, last, pdf)| {
            let (st, key, done, id) = (st.clone(), key.clone(), done.clone(), id.to_string());
            async move {
                let r = st.claude.transcribe_pdf(&key, &pdf, first, last).await;
                let n = done.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = st.lib.update(&id, |m| m.progress = Some(Progress { done: n, total }));
                (first, last, r)
            }
        })
        .buffered(4) // at most 4 requests at once; keeps page order
        .collect()
        .await;

    let failures: Vec<String> = results
        .iter()
        .filter_map(|(first, last, r)| r.as_ref().err().map(|e| format!("pages {first}–{last}: {e}")))
        .collect();
    if failures.len() == results.len() {
        anyhow::bail!(failures.first().cloned().unwrap_or_else(|| "transcription failed".into()));
    }
    let md = results
        .iter()
        .map(|(first, last, r)| match r {
            Ok(text) => text.clone(),
            Err(_) => format!("[[PAGE {first}]]\n\n*[Pages {first}–{last} could not be transcribed.]*"),
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let st2 = st.clone();
    let (md2, dir2) = (md.clone(), dir.clone());
    let html = tokio::task::spawn_blocking(move || st2.pandoc.markdown_to_html(&md2, &dir2)).await??;
    std::fs::write(dir.join("content.md"), md)?;
    std::fs::write(dir.join("content.html"), html)?;
    st.lib.update(id, |m| {
        m.enhancing = false;
        m.source = Some("ai".into());
        m.enhance_error = (!failures.is_empty()).then(|| failures.join("; "));
    })?;
    Ok(())
}

// ------------------------------------------------------------------ API handlers

async fn status(State(st): State<Shared>) -> Json<serde_json::Value> {
    Json(json!({"ai": st.api_key().await.is_some(), "model": claude::MODEL}))
}

#[derive(Deserialize)]
struct Settings {
    api_key: String,
}

async fn save_settings(State(st): State<Shared>, Json(s): Json<Settings>) -> ApiResult<Json<serde_json::Value>> {
    let key = s.api_key.trim().to_string();
    st.claude.check_key(&key).await.map_err(|e| match e {
        ApiError::Auth => bad("That API key was not accepted."),
        other => bad(other.to_string()),
    })?;
    std::fs::write(&st.settings_file, format!("ANTHROPIC_API_KEY={key}\n")).map_err(anyhow::Error::from)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&st.settings_file, std::fs::Permissions::from_mode(0o600));
    }
    *st.key.write().await = Some(key);
    Ok(Json(json!({"ai": true})))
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

async fn start_enhance(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<Json<Meta>> {
    st.lib.dir(&id).ok_or_else(not_found)?;
    let meta = st.lib.read(&id)?;
    if meta.kind != "pdf" {
        return Err(bad("Only PDFs need AI maths transcription."));
    }
    if st.api_key().await.is_none() {
        return Err(bad("Add a Claude API key in Settings first."));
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
    let key = st
        .api_key()
        .await
        .ok_or_else(|| bad("Add a Claude API key in Settings to use the study assistant."))?;
    let mut docs = Vec::new();
    for id in &req.doc_ids {
        let dir = st.lib.dir(id).ok_or_else(not_found)?;
        let meta = st.lib.read(id)?;
        if meta.status != "ready" {
            continue;
        }
        // PDFs not yet transcribed go to Claude as the original PDF, which it reads natively.
        if meta.kind == "pdf" && meta.source.as_deref() != Some("ai") {
            let bytes = std::fs::read(dir.join(&meta.file)).map_err(anyhow::Error::from)?;
            docs.push(DocInput::Pdf { name: meta.name, bytes });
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
    let events = match st.claude.chat(&key, docs, history).await {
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
                api_key: None,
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

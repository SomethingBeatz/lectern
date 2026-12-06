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
mod export;
pub mod accounts;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, Multipart, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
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
    /// Browser version: require signing in, with separate accounts.
    pub accounts: bool,
    /// APP_PASSWORD: may be used as the setup code for the first (admin) account.
    pub password: Option<String>,
    /// Desktop app: require this random token, handed over once in the URL, then a cookie.
    pub local_token: Option<String>,
    /// Desktop app: lets the interface ask the app to check for updates.
    pub updates: Option<Updates>,
}

/// How the desktop app hooks its updater into the interface.
#[derive(Clone)]
pub struct Updates {
    /// The installed version, shown in Settings.
    pub version: String,
    /// Each message asks the app to check for an update now (it answers in a native dialog).
    pub check: tokio::sync::mpsc::UnboundedSender<()>,
}

/// One library: its documents, conversations and AI settings. The desktop app has one;
/// the browser version has one per account.
pub struct AppState {
    lib: Library,
    chats: chats::Chats,
    pandoc: Arc<Pandoc>,
    claude: Claude,
    openai: OpenAi,
    tts: tts::Tts,
    /// AI service settings (keys from Settings, or environment variables when self-hosting).
    ai: RwLock<AiSettings>,
    data_dir: PathBuf,
    updates: Option<Updates>,
    /// Downloads prepared for the interface (see `export.rs`).
    exports: export::Exports,
}

type Shared = Arc<AppState>;

/// Everything the server shares: the gate, the accounts, and each account's library.
pub struct Hub {
    data_dir: PathBuf,
    local_token: Option<String>,
    pandoc: Arc<Pandoc>,
    /// Browser version: accounts. `None` in the desktop app.
    accounts: Option<accounts::Accounts>,
    /// The desktop app's (or an open test server's) one library.
    single: Option<Shared>,
    /// Browser version: each account's library, by account id.
    spaces: std::sync::Mutex<HashMap<String, Shared>>,
}

pub type App = Arc<Hub>;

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
    /// Open a library in `dir`, and pick up conversions that were interrupted.
    fn open(dir: PathBuf, pandoc: Arc<Pandoc>, updates: Option<Updates>) -> Result<Shared> {
        std::fs::create_dir_all(&dir)?;
        let state = Arc::new(AppState {
            lib: Library::open(dir.join("library"))?,
            chats: chats::Chats::open(dir.join("chats"))?,
            pandoc,
            claude: Claude::new(),
            openai: OpenAi::new(),
            tts: tts::Tts::new(),
            ai: RwLock::new(AiSettings::load(&dir)),
            data_dir: dir,
            updates,
            exports: export::Exports::default(),
        });
        resume_interrupted(&state);
        Ok(state)
    }

    /// The AI service currently selected, if it's fully set up.
    async fn active_ai(&self) -> Option<Active> {
        self.ai.read().await.active()
    }
}

/// What the data folder holds for one library (moved into the first account's folder).
const LIBRARY_ITEMS: &[&str] = &["library", "chats", "settings.json", "speech"];

impl Hub {
    pub fn new(cfg: Config) -> Result<App> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        let pandoc = Arc::new(Pandoc::new(&cfg.data_dir)?);
        if pandoc.path.is_none() {
            tracing::warn!("pandoc not found: Word and LaTeX import will fail");
        }
        let use_accounts = cfg.accounts && cfg.local_token.is_none();
        let accounts = if use_accounts {
            Some(accounts::Accounts::open(&cfg.data_dir, cfg.password.clone())?)
        } else {
            None
        };
        let single = if use_accounts { None } else { Some(AppState::open(cfg.data_dir.clone(), pandoc.clone(), cfg.updates.clone())?) };
        let hub = Arc::new(Hub {
            data_dir: cfg.data_dir,
            local_token: cfg.local_token,
            pandoc,
            accounts,
            single,
            spaces: std::sync::Mutex::new(HashMap::new()),
        });
        // Open every account's library now, so interrupted conversions carry on.
        if let Some(acc) = &hub.accounts {
            for id in acc.user_ids_now() {
                hub.space(&id)?;
            }
        }
        Ok(hub)
    }

    fn user_dir(&self, user: &str) -> PathBuf {
        self.data_dir.join("users").join(user)
    }

    /// An account's library (opened on first use).
    fn space(&self, user: &str) -> Result<Shared> {
        let mut spaces = self.spaces.lock().unwrap();
        if let Some(s) = spaces.get(user) {
            return Ok(s.clone());
        }
        let s = AppState::open(self.user_dir(user), self.pandoc.clone(), None)?;
        spaces.insert(user.to_string(), s.clone());
        Ok(s)
    }

    /// The first account takes over documents saved before accounts existed.
    fn adopt_existing_library(&self, user: &str) -> Result<()> {
        let to = self.user_dir(user);
        std::fs::create_dir_all(&to)?;
        for item in LIBRARY_ITEMS {
            let from = self.data_dir.join(item);
            if from.exists() && !to.join(item).exists() {
                std::fs::rename(&from, to.join(item))?;
            }
        }
        Ok(())
    }
}

pub fn router(app: App) -> Router {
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
        .route("/api/export", post(make_export))
        .route("/api/export/{id}", get(get_export))
        .route("/api/auth/state", get(auth_state))
        .route("/api/auth/setup", post(auth_setup))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/logout", post(auth_logout))
        .route("/api/auth/password", post(change_password))
        .route("/api/users", get(list_users).post(add_user))
        .route("/api/users/{id}", axum::routing::delete(remove_user))
        .route("/api/users/{id}/password", post(reset_password))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD))
        .layer(middleware::from_fn_with_state(app.clone(), gate))
        .layer(middleware::map_response(isolate))
        .with_state(app)
}

pub async fn serve(listener: tokio::net::TcpListener, app: App) -> Result<()> {
    axum::serve(listener, router(app).into_make_service_with_connect_info::<SocketAddr>()).await?;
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

const SESSION_COOKIE: &str = "lectern_session";

/// The client's address, for limiting password guesses.
#[derive(Clone)]
struct ClientAddr(String);

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('=').map(str::to_string))
}

/// What the sign-in page needs before anyone has signed in.
fn is_public(path: &str) -> bool {
    path.starts_with("/static/") || matches!(path, "/api/auth/state" | "/api/auth/setup" | "/api/auth/login" | "/api/auth/logout")
}

/// Decides who's asking and which library they get:
/// - desktop app: the random token handed to its window, then a cookie;
/// - browser version: a signed-in account (the sign-in page otherwise).
async fn gate(State(app): State<App>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if path == "/healthz" {
        return next.run(req).await;
    }
    let addr = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string()).unwrap_or_else(|| "local".into());
    req.extensions_mut().insert(ClientAddr(addr));
    if let Some(token) = &app.local_token {
        let cookie_ok = cookie_value(req.headers(), "lectern_token").is_some_and(|v| ct_eq(v.as_bytes(), token.as_bytes()));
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
    if let Some(acc) = &app.accounts {
        let user = match cookie_value(req.headers(), SESSION_COOKIE) {
            Some(t) => acc.session(&t).await,
            None => None,
        };
        match user {
            Some(user) => match app.space(&user.id) {
                Ok(space) => {
                    req.extensions_mut().insert(space);
                    req.extensions_mut().insert(user);
                }
                Err(e) => return AppError::from(e).into_response(),
            },
            None if path == "/" => return asset("login.html"),
            None if !is_public(&path) => return AppError(StatusCode::UNAUTHORIZED, "Please sign in.".into()).into_response(),
            None => {}
        }
        return next.run(req).await;
    }
    if let Some(single) = &app.single {
        req.extensions_mut().insert(single.clone());
    }
    next.run(req).await
}

// ------------------------------------------------------------------ accounts

fn auth_err(e: accounts::AuthError) -> AppError {
    let code = match e {
        accounts::AuthError::Locked => StatusCode::TOO_MANY_REQUESTS,
        accounts::AuthError::Wrong => StatusCode::UNAUTHORIZED,
        accounts::AuthError::Invalid(_) => StatusCode::BAD_REQUEST,
    };
    AppError(code, e.to_string())
}

fn session_cookie(token: &str, headers: &HeaderMap, max_age: u64) -> HeaderValue {
    // Behind an HTTPS proxy, only send the cookie over HTTPS.
    let https = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("https"));
    let secure = if https { "; Secure" } else { "" };
    HeaderValue::from_str(&format!("{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}")).unwrap()
}

fn signed_in(user: &accounts::User, token: &str, headers: &HeaderMap) -> Response {
    let mut res = Json(json!({"user": user})).into_response();
    res.headers_mut().insert(header::SET_COOKIE, session_cookie(token, headers, accounts::SESSION_SECS));
    res
}

fn accounts_of(app: &App) -> ApiResult<&accounts::Accounts> {
    app.accounts.as_ref().ok_or_else(|| bad("This Lectern doesn't use accounts."))
}

/// Signed in as an admin?
fn admin_of(app: &App, user: Option<Extension<accounts::User>>) -> ApiResult<(&accounts::Accounts, accounts::User)> {
    let acc = accounts_of(app)?;
    match user {
        Some(Extension(u)) if u.admin => Ok((acc, u)),
        _ => Err(AppError(StatusCode::FORBIDDEN, "Only an admin can manage accounts.".into())),
    }
}

/// How this Lectern signs people in, and who's signed in.
async fn auth_state(State(app): State<App>, user: Option<Extension<accounts::User>>) -> Json<serde_json::Value> {
    let setup = match &app.accounts {
        Some(acc) => acc.needs_setup().await,
        None => false,
    };
    let mode = if app.accounts.is_some() { "accounts" } else { "single" };
    Json(json!({"mode": mode, "setup": setup, "user": user.map(|Extension(u)| u)}))
}

#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
    #[serde(default)]
    code: String,
}

/// Create the first (admin) account with the setup code. It takes over any documents
/// saved before accounts existed.
async fn auth_setup(State(app): State<App>, headers: HeaderMap, Json(f): Json<LoginForm>) -> ApiResult<Response> {
    let acc = accounts_of(&app)?;
    let (user, token) = acc.setup(&f.code, &f.username, &f.password).await.map_err(auth_err)?;
    app.adopt_existing_library(&user.id)?;
    app.space(&user.id)?;
    Ok(signed_in(&user, &token, &headers))
}

async fn auth_login(State(app): State<App>, Extension(addr): Extension<ClientAddr>, headers: HeaderMap, Json(f): Json<LoginForm>) -> ApiResult<Response> {
    let acc = accounts_of(&app)?;
    let (user, token) = acc.login(&f.username, &f.password, &addr.0).await.map_err(auth_err)?;
    Ok(signed_in(&user, &token, &headers))
}

async fn auth_logout(State(app): State<App>, headers: HeaderMap) -> Response {
    if let (Some(acc), Some(token)) = (&app.accounts, cookie_value(&headers, SESSION_COOKIE)) {
        acc.logout(&token).await;
    }
    let mut res = Json(json!({"ok": true})).into_response();
    res.headers_mut().insert(header::SET_COOKIE, session_cookie("", &headers, 0));
    res
}

#[derive(Deserialize)]
struct PasswordForm {
    #[serde(default)]
    current: String,
    password: String,
}

/// Change your own password (other devices are signed out).
async fn change_password(
    State(app): State<App>,
    user: Option<Extension<accounts::User>>,
    headers: HeaderMap,
    Json(f): Json<PasswordForm>,
) -> ApiResult<Json<serde_json::Value>> {
    let acc = accounts_of(&app)?;
    let Some(Extension(user)) = user else { return Err(AppError(StatusCode::UNAUTHORIZED, "Please sign in.".into())) };
    let keep = cookie_value(&headers, SESSION_COOKIE);
    acc.set_password(&user.id, Some(&f.current), &f.password, keep.as_deref()).await.map_err(auth_err)?;
    Ok(Json(json!({"ok": true})))
}

async fn list_users(State(app): State<App>, user: Option<Extension<accounts::User>>) -> ApiResult<Json<Vec<accounts::UserInfo>>> {
    let (acc, _) = admin_of(&app, user)?;
    Ok(Json(acc.list().await))
}

#[derive(Deserialize)]
struct NewUser {
    username: String,
    password: String,
    #[serde(default)]
    admin: bool,
}

async fn add_user(State(app): State<App>, user: Option<Extension<accounts::User>>, Json(f): Json<NewUser>) -> ApiResult<Json<accounts::UserInfo>> {
    let (acc, _) = admin_of(&app, user)?;
    Ok(Json(acc.add(&f.username, &f.password, f.admin).await.map_err(auth_err)?))
}

/// Remove an account and everything in it.
async fn remove_user(State(app): State<App>, user: Option<Extension<accounts::User>>, Path(id): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    let (acc, me) = admin_of(&app, user)?;
    if id == me.id {
        return Err(bad("You can't remove your own account."));
    }
    if !storage::valid_id(&id) {
        return Err(bad("No such account."));
    }
    acc.remove(&id).await.map_err(auth_err)?;
    app.spaces.lock().unwrap().remove(&id);
    let _ = std::fs::remove_dir_all(app.user_dir(&id));
    Ok(Json(json!({"ok": true})))
}

/// An admin sets a new password for someone (they're signed out everywhere).
async fn reset_password(
    State(app): State<App>,
    user: Option<Extension<accounts::User>>,
    Path(id): Path<String>,
    Json(f): Json<PasswordForm>,
) -> ApiResult<Json<serde_json::Value>> {
    let (acc, _) = admin_of(&app, user)?;
    acc.set_password(&id, None, &f.password, None).await.map_err(auth_err)?;
    Ok(Json(json!({"ok": true})))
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

async fn status(Extension(st): Extension<Shared>) -> Json<serde_json::Value> {
    let mut s = match st.active_ai().await {
        Some(a) => json!({"ai": true, "provider": a.id, "provider_label": a.label, "model": a.model}),
        None => json!({"ai": false}),
    };
    // The desktop app saves downloads straight into the Downloads folder.
    s["desktop"] = json!(st.updates.is_some());
    Json(s)
}

/// Services, whether each has a key saved, and the chosen model. Keys are never returned.
async fn get_settings(Extension(st): Extension<Shared>) -> Json<serde_json::Value> {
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
async fn list_chats(Extension(st): Extension<Shared>) -> Json<Vec<chats::Summary>> {
    Json(st.chats.list().await)
}

async fn get_chat(Extension(st): Extension<Shared>, Path(id): Path<String>) -> ApiResult<Json<chats::Chat>> {
    st.chats.get(&id).await.map(Json).ok_or_else(|| AppError(StatusCode::NOT_FOUND, "That conversation no longer exists.".into()))
}

async fn save_chat(Extension(st): Extension<Shared>, Path(id): Path<String>, Json(chat): Json<chats::Chat>) -> ApiResult<Json<serde_json::Value>> {
    if !st.chats.save(&id, chat).await? {
        return Err(bad("Bad conversation id."));
    }
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct ExportRequest {
    /// Used for the file name.
    title: String,
    /// "docx", "md" or "csv".
    format: String,
    /// Markdown (for Word and Markdown) or the finished CSV.
    content: String,
}

/// Make a download from the study assistant: Markdown into Word, or a file as it is.
async fn make_export(Extension(st): Extension<Shared>, Json(req): Json<ExportRequest>) -> ApiResult<Json<serde_json::Value>> {
    let (ext, mime) = export::format(&req.format).ok_or_else(|| bad("Unknown file type."))?;
    let bytes = if ext == "docx" {
        let md = export::answers_on_new_page(&req.content);
        let st2 = st.clone();
        tokio::task::spawn_blocking(move || st2.pandoc.markdown_to_docx(&md, &std::env::temp_dir())).await.map_err(anyhow::Error::from)??
    } else {
        req.content.into_bytes()
    };
    let id = st.exports.put(export::file_name(&req.title, ext), mime, bytes);
    Ok(Json(json!({"url": format!("/api/export/{id}")})))
}

async fn get_export(Extension(st): Extension<Shared>, Path(id): Path<String>) -> ApiResult<Response> {
    let (name, mime, bytes) = st
        .exports
        .get(&id)
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "That download has expired. Try again.".into()))?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_DISPOSITION, export::disposition(&name))
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(bytes))
        .unwrap())
}

async fn delete_chat(Extension(st): Extension<Shared>, Path(id): Path<String>) -> Json<serde_json::Value> {
    Json(json!({"ok": st.chats.delete(&id).await}))
}

#[derive(Deserialize)]
struct SpeakForm {
    text: String,
    voice: String,
}

/// Read a passage aloud in a Gemini voice (WAV). Saved clips are reused.
async fn speak(Extension(st): Extension<Shared>, Json(f): Json<SpeakForm>) -> ApiResult<Response> {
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
async fn check_for_update(Extension(st): Extension<Shared>) -> Response {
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
async fn list_models(Extension(st): Extension<Shared>, Json(f): Json<ProviderForm>) -> ApiResult<Json<serde_json::Value>> {
    let a = form_to_active(&st, &f, false).await?;
    let models = fetch_models(&st, &a).await?;
    Ok(Json(json!({"models": models})))
}

/// Save a service's key/model/address and make it the active one.
async fn save_settings(Extension(st): Extension<Shared>, Json(f): Json<ProviderForm>) -> ApiResult<Json<serde_json::Value>> {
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

async fn list_docs(Extension(st): Extension<Shared>) -> Json<Vec<Meta>> {
    Json(st.lib.list())
}

async fn upload(Extension(st): Extension<Shared>, mut form: Multipart) -> ApiResult<Json<Vec<Meta>>> {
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

async fn get_doc(Extension(st): Extension<Shared>, Path(id): Path<String>) -> ApiResult<Json<serde_json::Value>> {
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

async fn get_original(Extension(st): Extension<Shared>, Path(id): Path<String>) -> ApiResult<Response> {
    let dir = st.lib.dir(&id).ok_or_else(not_found)?;
    let meta = st.lib.read(&id)?;
    file_response(&dir.join(&meta.file), Some(&meta.filename))
}

async fn get_media(Extension(st): Extension<Shared>, Path((id, path)): Path<(String, String)>) -> ApiResult<Response> {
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
async fn get_readalong(Extension(st): Extension<Shared>, Path(id): Path<String>) -> ApiResult<Response> {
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
async fn get_page_image(Extension(st): Extension<Shared>, Path((id, page)): Path<(String, usize)>) -> ApiResult<Response> {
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

async fn start_enhance(Extension(st): Extension<Shared>, Path(id): Path<String>) -> ApiResult<Json<Meta>> {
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

async fn rename(Extension(st): Extension<Shared>, Path(id): Path<String>, Json(r): Json<Rename>) -> ApiResult<Json<Meta>> {
    st.lib.dir(&id).ok_or_else(not_found)?;
    let name = r.name.trim().to_string();
    Ok(Json(st.lib.update(&id, |m| m.name = if name.is_empty() { "Untitled".into() } else { name })?))
}

async fn delete_doc(Extension(st): Extension<Shared>, Path(id): Path<String>) -> ApiResult<Json<serde_json::Value>> {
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

async fn chat(Extension(st): Extension<Shared>, Json(req): Json<ChatRequest>) -> ApiResult<Response> {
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

    /// An open single-library server (or the desktop app, with a token).
    fn app(_password: Option<&str>, token: Option<&str>) -> Router {
        let dir = std::env::temp_dir().join(format!("lectern-test-{}", uuid::Uuid::new_v4().simple()));
        router(Hub::new(Config { data_dir: dir, accounts: false, password: None, local_token: token.map(str::to_string), updates: None }).unwrap())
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
            Hub::new(Config { data_dir: dir, accounts: false, password: None, local_token: None, updates: Some(Updates { version: "9.8.7".into(), check }) })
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
    async fn study_assistant_answers_download_as_files() {
        let app = app(None, None);
        let make = |format: &str, content: &str| {
            let body = json!({"title": "Flashcards: waves", "format": format, "content": content});
            post_json(&app, "/api/export", body, None)
        };
        let json_of = |res: Response| async {
            serde_json::from_slice::<serde_json::Value>(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap()
        };
        assert_eq!(make("exe", "x").await.status(), StatusCode::BAD_REQUEST);

        let made = json_of(make("csv", "\"Front\",\"Back\"\n").await).await;
        let file = get(&app, made["url"].as_str().unwrap(), &[]).await;
        assert_eq!(file.status(), StatusCode::OK);
        assert_eq!(file.headers()[header::CONTENT_TYPE], "text/csv; charset=utf-8");
        assert!(file.headers()[header::CONTENT_DISPOSITION].to_str().unwrap().starts_with("attachment; filename=\"Flashcards waves.csv\""));
        let body = axum::body::to_bytes(file.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"\"Front\",\"Back\"\n");
        assert_eq!(get(&app, "/api/export/0123456789abcdef0123456789abcdef", &[]).await.status(), StatusCode::NOT_FOUND);

        // Word, with a real equation and the mark scheme on its own page (needs pandoc).
        if convert::find_pandoc().is_none() {
            return;
        }
        let md = "# Mock paper\n\n1. Solve $x^2 = 4$. [2 marks]\n\n## Mark scheme\n\n1. $x = \\pm 2$";
        let made = json_of(make("docx", md).await).await;
        let file = get(&app, made["url"].as_str().unwrap(), &[]).await;
        let body = axum::body::to_bytes(file.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..2], b"PK", "a .docx is a zip file");
        let docx = String::from_utf8_lossy(&body).to_string();
        assert!(docx.contains("word/document.xml"));
    }

    async fn post_json(app: &Router, uri: &str, body: serde_json::Value, cookie: Option<&str>) -> Response {
        let mut req = Request::post(uri).header("content-type", "application/json");
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        app.clone().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap()
    }

    fn session_of(res: &Response) -> String {
        res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string()
    }

    async fn json_of(res: Response) -> serde_json::Value {
        serde_json::from_slice(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn browser_version_has_separate_accounts() {
        let dir = std::env::temp_dir().join(format!("lectern-test-{}", uuid::Uuid::new_v4().simple()));
        // A document saved before accounts existed.
        let old = Library::open(dir.join("library")).unwrap();
        let old_doc = Meta {
            id: "c".repeat(32), name: "Notes".into(), filename: "notes.md".into(), file: "original.md".into(), kind: "md".into(),
            status: "ready".into(), created: 1.0, source: None, pages: None, error: None, enhancing: false, progress: None, enhance_error: None,
        };
        std::fs::create_dir_all(dir.join("library").join(&old_doc.id)).unwrap();
        old.create(&old_doc).unwrap();
        drop(old);
        let app = router(Hub::new(Config { data_dir: dir.clone(), accounts: true, password: Some("app-pass".into()), local_token: None, updates: None }).unwrap());

        // Signed out: the sign-in page, and no data.
        let index = get(&app, "/", &[]).await;
        assert!(String::from_utf8_lossy(&axum::body::to_bytes(index.into_body(), usize::MAX).await.unwrap()).contains("login"));
        assert_eq!(get(&app, "/api/docs", &[]).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/api/chats", &[]).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/static/app.css", &[]).await.status(), StatusCode::OK);
        assert_eq!(json_of(get(&app, "/api/auth/state", &[]).await).await["setup"], true);

        // The admin is created with the setup code and takes over the old library.
        let bad = post_json(&app, "/api/auth/setup", json!({"code": "wrong", "username": "alex", "password": "long enough"}), None).await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let res = post_json(&app, "/api/auth/setup", json!({"code": "app-pass", "username": "alex", "password": "long enough"}), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let alex = session_of(&res);
        let docs = json_of(get(&app, "/api/docs", &[("cookie", &alex)]).await).await;
        assert_eq!(docs[0]["id"], old_doc.id);

        // The admin adds Sam, who signs in and sees an empty library of their own.
        let res = post_json(&app, "/api/users", json!({"username": "sam", "password": "sams password"}), Some(&alex)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let sam_id = json_of(res).await["id"].as_str().unwrap().to_string();
        let res = post_json(&app, "/api/auth/login", json!({"username": "sam", "password": "sams password"}), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let sam = session_of(&res);
        assert_eq!(json_of(get(&app, "/api/docs", &[("cookie", &sam)]).await).await, json!([]));
        assert_eq!(get(&app, &format!("/api/docs/{}", old_doc.id), &[("cookie", &sam)]).await.status(), StatusCode::NOT_FOUND);
        // Sam isn't an admin.
        assert_eq!(get(&app, "/api/users", &[("cookie", &sam)]).await.status(), StatusCode::FORBIDDEN);
        let wrong = post_json(&app, "/api/auth/login", json!({"username": "sam", "password": "nope nope"}), None).await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        // Signing out ends the session.
        let out = post_json(&app, "/api/auth/logout", json!({}), Some(&sam)).await;
        assert!(out.headers()[header::SET_COOKIE].to_str().unwrap().contains("Max-Age=0"));
        assert_eq!(get(&app, "/api/docs", &[("cookie", &sam)]).await.status(), StatusCode::UNAUTHORIZED);

        // Removing Sam deletes their files.
        let del = app.clone().oneshot(Request::delete(format!("/api/users/{sam_id}")).header("cookie", &alex).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        assert!(!dir.join("users").join(&sam_id).exists());
        let _ = std::fs::remove_dir_all(dir);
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

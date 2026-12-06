//! Accounts for the browser (self-hosted) version. Each account has its own documents,
//! conversations and AI keys. Passwords are stored as Argon2 hashes; signing in gives a
//! random session token kept in an HttpOnly cookie.
//!
//! The first account (an admin) is created with a setup code printed in the server log,
//! so nobody who merely finds a fresh server can claim it. The admin adds the others.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

/// Sessions last this long (seconds).
pub const SESSION_SECS: u64 = 30 * 24 * 60 * 60;
/// Wrong passwords allowed per account (and, more generously, per address) before a pause.
const MAX_FAILS: u32 = 5;
const MAX_FAILS_PER_ADDRESS: u32 = 30;
const LOCKOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Serialize, Deserialize, Clone)]
struct UserRec {
    id: String,
    username: String,
    hash: String,
    admin: bool,
    created: f64,
}

/// The signed-in person, as the rest of the app sees them.
#[derive(Clone, Debug, Serialize)]
pub struct User {
    pub id: String,
    pub username: String,
    pub admin: bool,
}

#[derive(Serialize)]
pub struct UserInfo {
    pub id: String,
    pub username: String,
    pub admin: bool,
    pub created: f64,
}

#[derive(Serialize, Deserialize, Clone)]
struct Session {
    user: String,
    /// Seconds since 1970.
    expires: f64,
}

#[derive(Default)]
struct Fails {
    count: u32,
    since: Option<Instant>,
}

pub struct Accounts {
    dir: PathBuf,
    users: Mutex<Vec<UserRec>>,
    sessions: Mutex<HashMap<String, Session>>,
    fails: Mutex<HashMap<String, Fails>>,
    /// Codes that may create the first account (the logged one, and APP_PASSWORD if set).
    setup_codes: Vec<String>,
}

#[derive(Debug)]
pub enum AuthError {
    /// Wrong username or password (deliberately not saying which).
    Wrong,
    /// Too many wrong passwords recently.
    Locked,
    Invalid(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Wrong => write!(f, "That username and password don't match."),
            AuthError::Locked => write!(f, "Too many wrong passwords. Wait 15 minutes and try again."),
            AuthError::Invalid(m) => write!(f, "{m}"),
        }
    }
}

fn now() -> f64 {
    crate::storage::now()
}

fn new_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

fn hash(password: &str) -> Result<String> {
    // 16 random bytes from the operating system (via a version-4 UUID).
    let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes()).map_err(|e| anyhow!("salt: {e}"))?;
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow!("hashing password: {e}"))
}

fn verify(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

/// Run password hashing off the async threads (it's deliberately slow).
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.expect("password task")
}

pub fn check_username(name: &str) -> Result<String, AuthError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 32 || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        return Err(AuthError::Invalid("Usernames are 1–32 letters, numbers, dots, dashes or underscores.".into()));
    }
    Ok(name.to_string())
}

pub fn check_password(pw: &str) -> Result<(), AuthError> {
    if pw.chars().count() < 8 {
        return Err(AuthError::Invalid("Passwords need at least 8 characters.".into()));
    }
    if pw.len() > 1024 {
        return Err(AuthError::Invalid("That password is too long.".into()));
    }
    Ok(())
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl Accounts {
    /// `extra_setup_code`: APP_PASSWORD, which may also be used to create the first account.
    pub fn open(dir: &Path, extra_setup_code: Option<String>) -> Result<Self> {
        let users: Vec<UserRec> = std::fs::read(dir.join("users.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let mut sessions: HashMap<String, Session> =
            std::fs::read(dir.join("sessions.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        sessions.retain(|_, s| s.expires > now() && users.iter().any(|u| u.id == s.user));
        let mut setup_codes = Vec::new();
        if users.is_empty() {
            let raw = uuid::Uuid::new_v4().simple().to_string().to_uppercase();
            let code = format!("{}-{}", &raw[..4], &raw[4..8]);
            tracing::warn!("No accounts yet. Open Lectern in a browser and use this setup code to create the admin account: {code}");
            eprintln!("\n  Lectern setup code: {code}\n  (open Lectern in a browser to create the admin account)\n");
            setup_codes.push(code);
            setup_codes.extend(extra_setup_code.filter(|p| !p.is_empty()));
        }
        Ok(Accounts {
            dir: dir.to_path_buf(),
            users: Mutex::new(users),
            sessions: Mutex::new(sessions),
            fails: Mutex::new(HashMap::new()),
            setup_codes,
        })
    }

    fn save_users(&self, users: &[UserRec]) -> Result<()> {
        write_json(&self.dir.join("users.json"), &users)
    }

    async fn save_sessions(&self, sessions: &HashMap<String, Session>) {
        let _ = write_json(&self.dir.join("sessions.json"), sessions);
    }

    pub async fn needs_setup(&self) -> bool {
        self.users.lock().await.is_empty()
    }

    /// Account ids, at startup (nothing else holds the lock yet).
    pub fn user_ids_now(&self) -> Vec<String> {
        self.users.try_lock().map(|u| u.iter().map(|u| u.id.clone()).collect()).unwrap_or_default()
    }

    async fn start_session(&self, user: &str) -> String {
        let token = new_token();
        let mut sessions = self.sessions.lock().await;
        sessions.retain(|_, s| s.expires > now());
        sessions.insert(token.clone(), Session { user: user.into(), expires: now() + SESSION_SECS as f64 });
        self.save_sessions(&sessions).await;
        token
    }

    /// Create the first (admin) account. Returns the user and a session token.
    pub async fn setup(&self, code: &str, username: &str, password: &str) -> Result<(User, String), AuthError> {
        let ok = self.setup_codes.iter().any(|c| crate::ct_eq(c.trim().as_bytes(), code.trim().as_bytes()));
        if !ok {
            return Err(AuthError::Invalid("That setup code isn't right. It's printed in the server log when Lectern starts.".into()));
        }
        let username = check_username(username)?;
        check_password(password)?;
        let pw = password.to_string();
        let hashed = blocking(move || hash(&pw)).await.map_err(|e| AuthError::Invalid(e.to_string()))?;
        let mut users = self.users.lock().await;
        if !users.is_empty() {
            return Err(AuthError::Invalid("The admin account already exists. Sign in instead.".into()));
        }
        let rec = UserRec { id: uuid::Uuid::new_v4().simple().to_string(), username, hash: hashed, admin: true, created: now() };
        users.push(rec.clone());
        self.save_users(&users).map_err(|e| AuthError::Invalid(e.to_string()))?;
        drop(users);
        let token = self.start_session(&rec.id).await;
        Ok((User { id: rec.id, username: rec.username, admin: true }, token))
    }

    async fn too_many(&self, key: &str, limit: u32) -> bool {
        let mut fails = self.fails.lock().await;
        let f = fails.entry(key.to_string()).or_default();
        if f.since.is_some_and(|t| t.elapsed() > LOCKOUT) {
            *f = Fails::default();
        }
        f.count >= limit
    }

    async fn failed(&self, key: &str) {
        let mut fails = self.fails.lock().await;
        let f = fails.entry(key.to_string()).or_default();
        f.since.get_or_insert_with(Instant::now);
        f.count += 1;
    }

    /// Sign in. `address` is the client's IP, for limiting guesses.
    pub async fn login(&self, username: &str, password: &str, address: &str) -> Result<(User, String), AuthError> {
        let name_key = format!("user:{}", username.trim().to_lowercase());
        let addr_key = format!("addr:{address}");
        if self.too_many(&name_key, MAX_FAILS).await || self.too_many(&addr_key, MAX_FAILS_PER_ADDRESS).await {
            return Err(AuthError::Locked);
        }
        let rec = self.users.lock().await.iter().find(|u| u.username.eq_ignore_ascii_case(username.trim())).cloned();
        let pw = password.to_string();
        // Check a hash even for unknown names, so timing doesn't reveal which names exist.
        let stored = rec.as_ref().map(|r| r.hash.clone()).unwrap_or_else(|| DUMMY_HASH.to_string());
        let ok = blocking(move || verify(&pw, &stored)).await && rec.is_some();
        let Some(rec) = rec.filter(|_| ok) else {
            self.failed(&name_key).await;
            self.failed(&addr_key).await;
            return Err(AuthError::Wrong);
        };
        self.fails.lock().await.remove(&name_key);
        let token = self.start_session(&rec.id).await;
        Ok((User { id: rec.id, username: rec.username, admin: rec.admin }, token))
    }

    /// Who a session token belongs to.
    pub async fn session(&self, token: &str) -> Option<User> {
        let user = {
            let sessions = self.sessions.lock().await;
            let s = sessions.get(token)?;
            if s.expires <= now() {
                return None;
            }
            s.user.clone()
        };
        let users = self.users.lock().await;
        users.iter().find(|u| u.id == user).map(|u| User { id: u.id.clone(), username: u.username.clone(), admin: u.admin })
    }

    pub async fn logout(&self, token: &str) {
        let mut sessions = self.sessions.lock().await;
        if sessions.remove(token).is_some() {
            self.save_sessions(&sessions).await;
        }
    }

    pub async fn list(&self) -> Vec<UserInfo> {
        let mut out: Vec<UserInfo> = self
            .users
            .lock()
            .await
            .iter()
            .map(|u| UserInfo { id: u.id.clone(), username: u.username.clone(), admin: u.admin, created: u.created })
            .collect();
        out.sort_by(|a, b| a.username.to_lowercase().cmp(&b.username.to_lowercase()));
        out
    }

    pub async fn add(&self, username: &str, password: &str, admin: bool) -> Result<UserInfo, AuthError> {
        let username = check_username(username)?;
        check_password(password)?;
        let pw = password.to_string();
        let hashed = blocking(move || hash(&pw)).await.map_err(|e| AuthError::Invalid(e.to_string()))?;
        let mut users = self.users.lock().await;
        if users.iter().any(|u| u.username.eq_ignore_ascii_case(&username)) {
            return Err(AuthError::Invalid(format!("There's already an account called {username}.")));
        }
        let rec = UserRec { id: uuid::Uuid::new_v4().simple().to_string(), username, hash: hashed, admin, created: now() };
        users.push(rec.clone());
        self.save_users(&users).map_err(|e| AuthError::Invalid(e.to_string()))?;
        Ok(UserInfo { id: rec.id, username: rec.username, admin, created: rec.created })
    }

    /// Remove an account (not the last admin). The caller deletes their files.
    pub async fn remove(&self, id: &str) -> Result<(), AuthError> {
        let mut users = self.users.lock().await;
        let Some(pos) = users.iter().position(|u| u.id == id) else {
            return Err(AuthError::Invalid("No such account.".into()));
        };
        if users[pos].admin && users.iter().filter(|u| u.admin).count() == 1 {
            return Err(AuthError::Invalid("You can't remove the only admin.".into()));
        }
        users.remove(pos);
        self.save_users(&users).map_err(|e| AuthError::Invalid(e.to_string()))?;
        drop(users);
        let mut sessions = self.sessions.lock().await;
        sessions.retain(|_, s| s.user != id);
        self.save_sessions(&sessions).await;
        Ok(())
    }

    /// Set a new password. If `current` is given it must be right. Other sessions of the
    /// account are signed out (`keep` stays signed in).
    pub async fn set_password(&self, id: &str, current: Option<&str>, new: &str, keep: Option<&str>) -> Result<(), AuthError> {
        check_password(new)?;
        let stored = self.users.lock().await.iter().find(|u| u.id == id).map(|u| u.hash.clone());
        let Some(stored) = stored else { return Err(AuthError::Invalid("No such account.".into())) };
        if let Some(cur) = current {
            let cur = cur.to_string();
            if !blocking(move || verify(&cur, &stored)).await {
                return Err(AuthError::Invalid("Your current password isn't right.".into()));
            }
        }
        let pw = new.to_string();
        let hashed = blocking(move || hash(&pw)).await.map_err(|e| AuthError::Invalid(e.to_string()))?;
        let mut users = self.users.lock().await;
        if let Some(u) = users.iter_mut().find(|u| u.id == id) {
            u.hash = hashed;
        }
        self.save_users(&users).map_err(|e| AuthError::Invalid(e.to_string()))?;
        drop(users);
        let mut sessions = self.sessions.lock().await;
        sessions.retain(|t, s| s.user != id || Some(t.as_str()) == keep);
        self.save_sessions(&sessions).await;
        Ok(())
    }
}

/// An Argon2 hash of a random string, checked when the username doesn't exist.
static DUMMY_HASH: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| hash(&new_token()).unwrap_or_default());

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("lectern-acc-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn setup_login_sessions_and_lockout() {
        let dir = temp();
        let acc = Accounts::open(&dir, Some("app-password".into())).unwrap();
        assert!(acc.needs_setup().await);
        assert!(matches!(acc.setup("nope", "alex", "long enough").await, Err(AuthError::Invalid(_))));
        assert!(matches!(acc.setup("app-password", "alex", "short").await, Err(AuthError::Invalid(_))));
        let (admin, token) = acc.setup("app-password", "alex", "long enough").await.unwrap();
        assert!(admin.admin);
        assert_eq!(acc.session(&token).await.unwrap().username, "alex");
        assert!(acc.setup("app-password", "sam", "long enough").await.is_err(), "only once");

        // Sessions survive a restart; setup codes don't come back.
        let acc = Accounts::open(&dir, None).unwrap();
        assert!(acc.session(&token).await.is_some());
        assert!(!acc.needs_setup().await);

        let sam = acc.add("sam", "another password", false).await.unwrap();
        assert!(acc.add("SAM", "another password", false).await.is_err(), "names are unique, ignoring case");
        let (user, sam_token) = acc.login("Sam", "another password", "1.2.3.4").await.unwrap();
        assert!(!user.admin);
        assert!(matches!(acc.login("sam", "wrong password", "1.2.3.4").await, Err(AuthError::Wrong)));
        assert!(matches!(acc.login("nobody", "wrong password", "1.2.3.4").await, Err(AuthError::Wrong)));

        // Changing the password signs out other sessions.
        acc.set_password(&sam.id, Some("another password"), "a new password", None).await.unwrap();
        assert!(acc.session(&sam_token).await.is_none());

        // Five wrong passwords lock the account for a while, even with the right one.
        for _ in 0..5 {
            let _ = acc.login("sam", "nope nope", "5.6.7.8").await;
        }
        assert!(matches!(acc.login("sam", "a new password", "5.6.7.8").await, Err(AuthError::Locked)));

        // The only admin can't be removed; others can, and lose their sessions.
        assert!(acc.remove(&admin.id).await.is_err());
        acc.remove(&sam.id).await.unwrap();
        assert_eq!(acc.list().await.len(), 1);
        acc.logout(&token).await;
        assert!(acc.session(&token).await.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}

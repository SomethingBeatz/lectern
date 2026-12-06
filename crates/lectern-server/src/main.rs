//! Self-hosted Lectern server (used by the Docker image).
//!
//! Environment: HOST (default 127.0.0.1), PORT (8000), DATA_DIR (./data),
//! APP_PASSWORD, PANDOC_PATH, and AI keys (ANTHROPIC_API_KEY, OPENAI_API_KEY,
//! GEMINI_API_KEY, OPENROUTER_API_KEY, LECTERN_CUSTOM_*, LECTERN_PROVIDER, LECTERN_MODEL).

use std::path::PathBuf;

use anyhow::Context;
use lectern_core::{Config, Hub};

/// `lectern-server healthcheck`: exit 0 if the server on PORT answers /healthz (for Docker).
fn healthcheck() -> ! {
    use std::io::{Read, Write};
    let port = std::env::var("PORT").unwrap_or_else(|_| "8000".into());
    let ok = std::net::TcpStream::connect(format!("127.0.0.1:{port}"))
        .and_then(|mut s| {
            s.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
            s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
            let mut buf = [0u8; 16];
            let n = s.read(&mut buf)?;
            Ok(buf[..n].windows(3).any(|w| w == b"200"))
        })
        .unwrap_or(false);
    std::process::exit(if ok { 0 } else { 1 })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        healthcheck();
    }
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let host = var("HOST").unwrap_or_else(|| "127.0.0.1".into());
    let port: u16 = var("PORT").map(|p| p.parse()).transpose().context("PORT must be a number")?.unwrap_or(8000);
    let data_dir = var("DATA_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("data"));

    // The browser version always uses accounts. APP_PASSWORD, if set, also works as the
    // setup code for the first (admin) account.
    let state = Hub::new(Config {
        data_dir,
        accounts: true,
        password: var("APP_PASSWORD"),
        local_token: None,
        updates: None,
    })?;
    let listener = tokio::net::TcpListener::bind((host.as_str(), port))
        .await
        .with_context(|| format!("binding {host}:{port}"))?;
    tracing::info!("Lectern is running at http://{host}:{port}");
    lectern_core::serve(listener, state).await
}

//! Lectern desktop app: runs the Lectern backend privately on this computer and shows
//! it in a native window. Only this window can use it: the backend listens on
//! 127.0.0.1 and requires a random token that only the window is given.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use tauri::webview::NewWindowResponse;
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

fn is_local(url: &tauri::Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1") | Some("localhost"))
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let token = uuid::Uuid::new_v4().simple().to_string();
            let state = lectern_core::AppState::new(lectern_core::Config {
                data_dir,
                password: None,
                local_token: Some(token.clone()),
                api_key: std::env::var("ANTHROPIC_API_KEY").ok(),
            })?;
            let listener = tauri::async_runtime::block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
            let port = listener.local_addr()?.port();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = lectern_core::serve(listener, state).await {
                    eprintln!("Lectern backend stopped: {e}");
                }
            });

            let url = format!("http://127.0.0.1:{port}/?token={token}").parse()?;
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                .title("Lectern")
                .inner_size(1360.0, 860.0)
                .min_inner_size(820.0, 560.0)
                // Let the page receive dropped files (Tauri would otherwise intercept them).
                .disable_drag_drop_handler()
                // Links to other sites open in the normal web browser.
                .on_navigation(|url| {
                    if is_local(url) {
                        return true;
                    }
                    let _ = open::that(url.as_str());
                    false
                })
                .on_new_window(|url, _| {
                    let _ = open::that(url.as_str());
                    NewWindowResponse::Deny
                })
                .build()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Lectern");
}

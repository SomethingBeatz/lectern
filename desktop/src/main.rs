//! Lectern desktop app: runs the Lectern backend privately on this computer and shows
//! it in a native window. Only this window can use it: the backend listens on
//! 127.0.0.1 and requires a random token that only the window is given.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::time::Duration;

use tauri::webview::{DownloadEvent, NewWindowResponse};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::UpdaterExt;

fn is_local(url: &tauri::Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1") | Some("localhost"))
}

/// Ask the user a yes/no question in a native dialog.
async fn ask(app: &AppHandle, title: &str, message: String, yes: &str, no: &str) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(message)
        .title(title)
        .buttons(MessageDialogButtons::OkCancelCustom(yes.into(), no.into()))
        .show(move |answer| {
            let _ = tx.send(answer);
        });
    rx.await.unwrap_or(false)
}

/// Only one update check at a time (automatic and from the Settings button).
static CHECKING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn tell(app: &AppHandle, title: &str, message: String, kind: MessageDialogKind) {
    app.dialog().message(message).title(title).kind(kind).show(|_| {});
}

/// Look for a newer release on GitHub; if there is one, offer to install it and restart.
/// Returns true if the user said "Later", so we don't ask again this session.
/// `manual`: the user asked, so also say when there's nothing new.
async fn check_for_update(app: &AppHandle, manual: bool) -> Result<bool, Box<dyn std::error::Error>> {
    let _one_at_a_time = CHECKING.lock().await;
    let Some(update) = app.updater()?.check().await? else {
        if manual {
            let version = app.package_info().version.to_string();
            tell(app, "No updates", format!("You have the latest version of Lectern ({version})."), MessageDialogKind::Info);
        }
        return Ok(false);
    };
    let notes = update.body.as_deref().map(|b| b.trim()).filter(|b| !b.is_empty());
    let message = format!(
        "Lectern {} is available (you have {}).{}\n\nInstall it now? Lectern will restart when it's done.",
        update.version,
        update.current_version,
        notes.map(|n| format!("\n\n{}", n.chars().take(600).collect::<String>())).unwrap_or_default()
    );
    if !ask(app, "Update available", message, "Install and restart", "Later").await {
        return Ok(true);
    }
    match update.download_and_install(|_, _| {}, || {}).await {
        Ok(()) => app.restart(),
        Err(e) => {
            tell(
                app,
                "Update failed",
                format!("The update couldn't be installed: {e}\n\nYou can download it from github.com/SomethingBeatz/lectern/releases."),
                MessageDialogKind::Error,
            );
            Ok(true)
        }
    }
}

/// Check shortly after launch, then twice a day while the app stays open.
fn start_update_checks(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        loop {
            match check_for_update(&app, false).await {
                Ok(true) => break, // user chose "Later"
                Ok(false) => {}
                Err(e) => eprintln!("Update check failed: {e}"),
            }
            tokio::time::sleep(Duration::from_secs(12 * 60 * 60)).await;
        }
    });
}

/// Check whenever the Settings button asks.
fn answer_update_requests(app: AppHandle, mut requests: tokio::sync::mpsc::UnboundedReceiver<()>) {
    tauri::async_runtime::spawn(async move {
        while requests.recv().await.is_some() {
            if let Err(e) = check_for_update(&app, true).await {
                tell(
                    &app,
                    "Couldn't check for updates",
                    format!("{e}\n\nCheck your internet connection and try again."),
                    MessageDialogKind::Error,
                );
            }
        }
    });
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let token = uuid::Uuid::new_v4().simple().to_string();
            let (check, requests) = tokio::sync::mpsc::unbounded_channel();
            answer_update_requests(app.handle().clone(), requests);
            let state = lectern_core::Hub::new(lectern_core::Config {
                data_dir,
                accounts: false,
                password: None,
                local_token: Some(token.clone()),
                updates: Some(lectern_core::Updates {
                    version: app.package_info().version.to_string(),
                    check,
                }),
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
                // Downloads (study-assistant exports) go straight into the Downloads folder;
                // a name that's taken gets " (1)", " (2)"...
                .on_download(|_, event| match event {
                    DownloadEvent::Requested { url, .. } => is_local(&url),
                    _ => true,
                })
                .on_new_window(|url, _| {
                    let _ = open::that(url.as_str());
                    NewWindowResponse::Deny
                })
                .build()?;
            // Dev builds (`cargo run`) don't update themselves.
            if !cfg!(debug_assertions) {
                start_update_checks(app.handle().clone());
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Lectern");
}

#[cfg(test)]
mod app_commands;
mod assets;
mod attachments;
mod boot;
mod cli;
mod connection;
mod control;
mod daemon_methods;
mod diagnostics;
mod external;
mod ipc;
mod lanes;
mod remote_image;
mod state;
mod terminal;
mod update;

use std::path::PathBuf;

use repomon_core::{Config, config};
use tauri::Url;

use state::AppState;

/// Whether the main webview may load `url` as its document. Only the app itself: the bundled
/// frontend, and the dev server while developing. Everything else is refused, including the
/// asset protocol (a page served from a worktree would otherwise count as local and get the
/// whole command surface), `file:`, `data:`, `blob:` and every web address. Links are opened in
/// the system browser by the opener plugin and never navigate this window.
fn navigation_allowed(url: &Url, dev_url: Option<&Url>) -> bool {
    let bundled = match (url.scheme(), url.host_str()) {
        ("tauri", Some("localhost")) => true,
        // Windows serves the bundled frontend over http(s) on a reserved host name.
        ("http" | "https", Some("tauri.localhost")) => url.port().is_none(),
        _ => false,
    };
    bundled
        || dev_url.is_some_and(|dev| {
            matches!(url.scheme(), "http" | "https")
                && url.scheme() == dev.scheme()
                && url.host_str() == dev.host_str()
                && url.port_or_known_default() == dev.port_or_known_default()
        })
}

/// Refuses every navigation that would replace the app with another document: a dropped file,
/// "Open Link" from the webview's own context menu, or a redirect a page set off by itself.
fn navigation_guard<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("navigation-guard")
        .on_navigation(|webview, url| {
            use tauri::Manager;

            // The dev server address only counts in debug builds.
            let dev_url = cfg!(debug_assertions)
                .then(|| webview.config().build.dev_url.clone())
                .flatten();
            let allowed = navigation_allowed(url, dev_url.as_ref());
            if !allowed {
                // Scheme and host only: the rest of the address may carry data.
                eprintln!(
                    "refused navigation to {}://{}",
                    url.scheme(),
                    url.host_str().unwrap_or("")
                );
            }
            allowed
        })
        .build()
}

/// Builds the windows the configuration describes. The configuration marks each one
/// `"create": false` so that this is the only place they are made: Tauri's own startup would
/// build them without a new-window handler, and then `window.open` or a link with a target
/// would get a platform default (a bare browser popup on Windows) instead of nothing.
fn open_windows(app: &tauri::App) -> tauri::Result<()> {
    for window in &app.config().app.windows {
        tauri::WebviewWindowBuilder::from_config(app.handle(), window)?
            .on_new_window(|url, _features| {
                eprintln!(
                    "refused a new window for {}://{}",
                    url.scheme(),
                    url.host_str().unwrap_or("")
                );
                tauri::webview::NewWindowResponse::Deny
            })
            .build()?;
    }
    Ok(())
}

/// Off the main thread: a command that waits on a lock there stops the whole app, window and
/// menu bar included, for as long as it waits.
#[tauri::command(async)]
fn connection_status(state: tauri::State<'_, AppState>) -> ConnectionSnapshot {
    state
        .connection
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

use connection::ConnectionSnapshot;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let config = Config::load().unwrap_or_default();
    let socket_override = std::env::var_os("REPOMON_SOCKET").map(PathBuf::from);
    let endpoint = socket_override
        .clone()
        .unwrap_or_else(|| config::socket_path(&config));

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        // Open terminal hyperlinks in the system browser to avoid navigating the application
        // webview.
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(navigation_guard())
        .manage(AppState::new(endpoint))
        .setup(move |app| {
            open_windows(app)?;
            let handle = app.handle().clone();
            let config = config.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(error) =
                    update::apply_pending_daemon_update(&config, socket_override.clone()).await
                {
                    eprintln!("could not update bundled daemon: {error}");
                }
                connection::supervise(handle, config, socket_override).await;
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            connection_status,
            attachments::save_chat_attachment,
            attachments::allow_chat_attachment_preview,
            assets::allow_worktree_assets,
            boot::daemon_boot_check,
            boot::daemon_diagnostics,
            boot::open_daemon_log,
            cli::cli_install,
            cli::cli_status,
            cli::cli_uninstall,
            control::daemon_service_info,
            control::daemon_stop,
            control::daemon_start,
            control::daemon_restart,
            diagnostics::record_chat_latency_event,
            external::open_worktree_file,
            external::reveal_worktree_path,
            ipc::daemon_call,
            ipc::daemon_subscribe,
            remote_image::load_remote_image,
            terminal::term_watch,
            terminal::term_unwatch,
            update::mark_daemon_update,
            update::clear_daemon_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use tauri::Url;

    use super::app_commands::APP_COMMANDS;
    use super::navigation_allowed;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn the_app_may_only_navigate_to_itself() {
        for own in [
            "tauri://localhost",
            "tauri://localhost/",
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "https://tauri.localhost/assets/index.js",
        ] {
            assert!(navigation_allowed(&url(own), None), "{own} should load");
        }
        for foreign in [
            "https://attacker.example/",
            "http://localhost:1420/",
            "http://127.0.0.1:1420/",
            "file:///Users/me/report.html",
            "data:text/html,<script>alert(1)</script>",
            "blob:tauri://localhost/5f0c",
            "about:blank",
            "javascript:alert(1)",
            // A worktree file served by the asset protocol must never become the document.
            "asset://localhost/Users/me/lane/report.html",
            "http://asset.localhost/C:/lane/report.html",
            "ipc://localhost/daemon_call",
            // Look-alikes of the app's own address.
            "tauri://attacker.example/",
            "tauri://localhost.attacker.example/",
            "http://tauri.localhost.attacker.example/",
            "http://tauri.localhost:8080/",
            "https://tauri.localhost@attacker.example/",
            "ftp://tauri.localhost/",
        ] {
            assert!(
                !navigation_allowed(&url(foreign), None),
                "{foreign} should be refused"
            );
        }
    }

    #[test]
    fn the_dev_server_is_allowed_only_when_it_is_named_and_only_at_its_own_origin() {
        let dev = url("http://localhost:1420");
        for own in [
            "http://localhost:1420/",
            "http://localhost:1420/src/index.tsx?t=1",
        ] {
            assert!(
                navigation_allowed(&url(own), Some(&dev)),
                "{own} should load"
            );
        }
        assert!(navigation_allowed(&url("tauri://localhost/"), Some(&dev)));
        for foreign in [
            "http://localhost:1421/",
            "http://localhost/",
            "https://localhost:1420/",
            "http://127.0.0.1:1420/",
            "http://localhost.attacker.example:1420/",
            "http://attacker.example:1420/",
            "file:///tmp/report.html",
        ] {
            assert!(
                !navigation_allowed(&url(foreign), Some(&dev)),
                "{foreign} should be refused"
            );
        }
        // A dev address with a default port matches the same origin spelled without it.
        let plain = url("http://devhost");
        assert!(navigation_allowed(&url("http://devhost:80/"), Some(&plain)));
        assert!(!navigation_allowed(
            &url("http://devhost:8080/"),
            Some(&plain)
        ));
    }

    /// The names inside `tauri::generate_handler![...]`, by their last path segment.
    fn registered_commands() -> BTreeSet<String> {
        let source = include_str!("lib.rs");
        let start = source
            .find(".invoke_handler(tauri::generate_handler![")
            .expect("the invoke handler");
        let list = &source[start..];
        let list =
            &list[list.find('[').unwrap() + 1..list.find("])").expect("the handler list end")];
        list.split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| entry.rsplit("::").next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn every_registered_command_is_declared_for_access_control() {
        let declared: BTreeSet<String> = APP_COMMANDS.iter().map(|c| c.to_string()).collect();
        assert_eq!(
            declared.len(),
            APP_COMMANDS.len(),
            "a command is listed twice"
        );
        assert_eq!(
            registered_commands(),
            declared,
            "generate_handler! and src/app_commands.rs must list the same commands"
        );
    }

    #[test]
    fn the_main_window_capability_grants_exactly_the_declared_commands() {
        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
        assert_eq!(capability["windows"], serde_json::json!(["main"]));
        // No `remote` block: nothing but the app's own origin holds this capability.
        assert!(capability.get("remote").is_none());
        // App permissions are the ones without a `plugin:` prefix.
        let granted: BTreeSet<String> = capability["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|permission| permission.as_str())
            .filter(|permission| !permission.contains(':'))
            .map(str::to_string)
            .collect();
        let expected: BTreeSet<String> = APP_COMMANDS
            .iter()
            .map(|command| format!("allow-{}", command.replace('_', "-")))
            .collect();
        assert_eq!(granted, expected);
    }

    #[test]
    fn every_configured_window_is_left_for_setup_to_build_with_the_new_window_guard() {
        // Arrays are replaced, not merged, by a variant file, so each one that lists windows
        // has to say it too.
        for (file, text) in [
            ("tauri.conf.json", include_str!("../tauri.conf.json")),
            (
                "tauri.preview.win.conf.json",
                include_str!("../tauri.preview.win.conf.json"),
            ),
            (
                "tauri.release.win.conf.json",
                include_str!("../tauri.release.win.conf.json"),
            ),
        ] {
            let config: serde_json::Value = serde_json::from_str(text).unwrap();
            let windows = config["app"]["windows"].as_array().unwrap();
            assert!(!windows.is_empty(), "{file}");
            for window in windows {
                assert_eq!(window["create"], serde_json::json!(false), "{file}");
                // The label the capability names; `main` is Tauri's default.
                assert!(
                    window.get("label").is_none_or(|label| label == "main"),
                    "{file}"
                );
            }
        }
        for (file, text) in [
            (
                "tauri.preview.conf.json",
                include_str!("../tauri.preview.conf.json"),
            ),
            (
                "tauri.release.conf.json",
                include_str!("../tauri.release.conf.json"),
            ),
        ] {
            let config: serde_json::Value = serde_json::from_str(text).unwrap();
            assert!(config["app"].get("windows").is_none(), "{file}");
        }
    }

    #[test]
    fn the_opener_is_granted_for_web_and_mail_links_only() {
        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
        let permissions = capability["permissions"].as_array().unwrap();
        let opener: Vec<&serde_json::Value> = permissions
            .iter()
            .filter(|permission| {
                permission
                    .as_str()
                    .or_else(|| permission["identifier"].as_str())
                    .is_some_and(|identifier| identifier.starts_with("opener:"))
            })
            .collect();
        // One scoped grant. No path opening, no reveal, no default set that also covers `tel:`.
        assert_eq!(opener.len(), 1);
        assert_eq!(opener[0]["identifier"], "opener:allow-open-url");
        let urls: Vec<&str> = opener[0]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["url"].as_str().unwrap())
            .collect();
        assert_eq!(urls, ["https://*", "http://*", "mailto:*"]);
    }
}

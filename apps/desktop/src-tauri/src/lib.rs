//! DLMan Desktop Application
//!
//! Tauri-based desktop application for DLMan.

mod autostart;
mod checksum;
mod app_updates;
mod browser_connection;
mod browser_server;
mod commands;
mod log_forward;
mod media_tools;
mod state;
mod tray;
mod window_manager;
#[cfg(windows)]
mod window_icons;

use state::AppState;
use tauri::{Listener, Manager};
use tauri_plugin_deep_link::DeepLinkExt;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Act on `dlman://` links from the browser extension.
fn open_links(app: &tauri::AppHandle, links: &[String]) {
    let Some(state) = app.try_state::<AppState>() else { return };
    for url in links.iter().filter_map(|link| window_manager::add_download_link(link)) {
        if let Err(error) = state.window_manager.show_add_download_popup(app, url) {
            tracing::warn!(%error, "Could not open the new download dialog");
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Initialize logging
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        if cfg!(debug_assertions) {
            tracing_subscriber::EnvFilter::new("debug")
        } else {
            tracing_subscriber::EnvFilter::new("info")
        }
    });

    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(log_forward::TauriLogForwardLayer::default())
        .init();

    let builder = tauri::Builder::default();
    // Register first: repeated launches and protocol activations must reach the
    // running process before any download state or browser server is created.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        tray::show_main_window(app);
    }));
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let builder = builder.plugin(tauri_plugin_autostart::Builder::new().app_name("DLMan").build());

    builder
        .manage(autostart::SettingsLock::default())
        .manage(app_updates::AppUpdates::default())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_deep_link::init())
        // .plugin(tauri_plugin_drag::init()) // DISABLED: Causes crash on macOS
        .on_page_load(|webview, payload| {
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Started) && webview.label() == "main" {
                if let Some(state) = webview.try_state::<AppState>() {
                    state.window_manager.page_loading();
                }
            }
        })
        .setup(|app| {
            // Enable forwarding Rust logs to the frontend Dev Console.
            log_forward::set_app_handle(app.handle().clone());

            tray::install(app)?;

            #[cfg(windows)]
            for window in app.webview_windows().values() {
                window_icons::install(window);
            }

            // Initialize application state synchronously using block_on
            let data_dir = app
                .path()
                .app_data_dir()
                .expect("Failed to get app data directory");

            // Configure media resources before core scheduling begins.
            let media_tools = app.path().resource_dir().ok().map(|root| root.join("media-tools"));
            // Create state synchronously to ensure it's ready before app starts
            let state = tauri::async_runtime::block_on(async {
                AppState::new(data_dir, media_tools).await
            });

            match state {
                Ok(state) => {
                    // Reconcile saved preferences on each launch and refresh an installed app's path.
                    // Development launches must not register a temporary build as the login executable.
                    if !tauri::is_dev() {
                        let enabled = tauri::async_runtime::block_on(
                            state.with_core_async(|core| async move { Ok(core.get_settings().await.start_on_boot) }),
                        )?;
                        if let Err(error) = autostart::apply(app.handle(), enabled) {
                            tracing::warn!(%error, "Could not synchronize launch at login");
                        }
                    }
                    // Start forwarding core events to frontend
                    state.start_event_forwarding(app.handle().clone());
                    
                    // Start browser integration server
                    state.start_browser_server(app.handle().clone());
                    
                    // Continue what the last run left unfinished
                    state.start_automation();
                    
                    app.manage(state);
                    tracing::info!("DLMan initialized successfully");
                }
                Err(e) => {
                    tracing::error!("Failed to initialize DLMan: {}", e);
                    // Return error to prevent app from starting with broken state
                    return Err(e.to_string().into());
                }
            }

            // Handle deep links (from browser extension)
            // The deep-link plugin emits events that we listen for
            let app_handle = app.handle().clone();
            app.listen("deep-link://new-url", move |event| {
                open_links(&app_handle, &window_manager::deep_link_urls(event.payload()));
            });
            // The link that started the application was announced before this
            // listener existed.
            if let Ok(Some(links)) = app.deep_link().get_current() {
                let links: Vec<String> = links.iter().map(|link| link.to_string()).collect();
                open_links(app.handle(), &links);
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_updates::check_app_update,
            app_updates::download_app_update,
            app_updates::can_install_app_update,
            app_updates::install_app_update,
            // Download commands
            commands::add_download,
            commands::add_downloads_batch,
            commands::pause_download,
            commands::resume_download,
            commands::resume_downloads,
            commands::move_downloads,
            commands::begin_download_refresh,
            commands::refresh_download_address,
            commands::cancel_download_refresh,
            commands::release_refresh_candidate,
            commands::retry_download,
            commands::cancel_download,
            commands::delete_download,
            commands::update_download,
            commands::get_downloads,
            commands::probe_links,
            commands::start_media_download,
            commands::inspect_youtube,
            commands::begin_youtube_verification,
            commands::get_youtube_verification,
            commands::cancel_youtube_verification,
            commands::get_youtube_inspection,
            commands::start_youtube_download,
            commands::inspect_web_media,
            commands::get_web_media_inspection,
            commands::start_web_media_download,
            commands::begin_web_media_capture,
            commands::get_web_media_capture,
            commands::cancel_web_media_capture,
            // Queue commands
            commands::get_queues,
            commands::create_queue,
            commands::update_queue,
            commands::delete_queue,
            commands::start_queue,
            commands::stop_queue,
            commands::get_queue_schedules,
            // Settings commands
            commands::get_settings,
            commands::update_settings,
            commands::get_browser_server_status,
            // Credentials commands
            commands::get_credentials,
            commands::add_credential,
            commands::update_credential,
            commands::delete_credential,
            // Data commands
            commands::export_data,
            commands::import_data,
            // File system commands
            commands::show_in_folder,
            commands::open_folder,
            commands::open_file,
            commands::delete_file_only,
            commands::file_exists,
            commands::execute_post_action,
            commands::move_download_file,
            // Media tools (downloaded on first use)
            media_tools::media_tools_status,
            media_tools::install_media_tools,
            media_tools::cancel_media_tools_install,
            media_tools::remove_media_tools,
            checksum::verify_download_checksum,
            // Window commands
            commands::show_add_download_popup,
            commands::take_pending_dialogs,
            // Dev commands
            commands::open_devtools,
            commands::clear_all_downloads,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                if let Some(state) = app.try_state::<AppState>() {
                    tauri::async_runtime::block_on(async {
                        let core = state.core.read().await.clone();
                        if let Some(core) = core {
                            // Recorded, so that the next start continues them.
                            let _ = core.shutdown().await;
                            core.web_media.shutdown().await;
                            core.youtube.shutdown().await;
                        }
                    });
                }
            }
        });
}

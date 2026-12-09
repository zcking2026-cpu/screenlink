pub mod commands;
pub mod state;
pub mod ws_bridge;

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use sl_core::{AppPreferences, CoreEvent, CoreRuntime};
use tauri::{Emitter, Manager, RunEvent};
use tracing::{error, info};

use crate::state::AppState;
use crate::ws_bridge::WsBridgeServer;

pub const CORE_EVENT_TOPIC: &str = "screenlink://core-event";

fn is_smoke_check_enabled() -> bool {
    if std::env::args().any(|arg| arg == "--smoke-check") {
        return true;
    }
    matches!(
        std::env::var("SCREENLINK_SMOKE_CHECK").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    )
}

fn resolve_config_dir(app: &tauri::App) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Ok(override_dir) = std::env::var("SCREENLINK_CONFIG_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    Ok(app.path().app_config_dir()?)
}

pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let smoke_check = is_smoke_check_enabled();
    let smoke_completed = Arc::new(AtomicBool::new(false));
    let smoke_flag_for_run = Arc::clone(&smoke_completed);

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            let config_dir = resolve_config_dir(app)?;
            std::fs::create_dir_all(&config_dir)?;
            let prefs_path = config_dir.join("preferences.json");
            let prefs = AppPreferences::load_or_default(&prefs_path)?;

            let (runtime, mut event_rx, ws_bridge) = tauri::async_runtime::block_on(async {
                let (runtime, event_rx) = CoreRuntime::start(config_dir, prefs).await?;
                let ws_bridge = WsBridgeServer::start().await?;
                Ok::<_, Box<dyn std::error::Error>>((runtime, event_rx, ws_bridge))
            })?;

            let info = runtime.local_device_info();
            let bridge_addr = ws_bridge.local_addr();
            info!(
                device_code = %info.short_code,
                quic_port = info.quic_port,
                discovery_port = info.discovery_port,
                ws_bridge = %bridge_addr,
                host_active = info.host_active,
                "ScreenLink core runtime and localhost WS bridge initialized"
            );

            let state = AppState::new(Arc::new(runtime), Arc::new(ws_bridge));
            let mut startup_events = Vec::new();
            while let Ok(ev) = event_rx.try_recv() {
                state.apply_core_event(&ev);
                startup_events.push(ev);
            }
            app.manage(state);

            let event_app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                for ev in startup_events {
                    let _ = event_app_handle.emit(CORE_EVENT_TOPIC, &ev);
                }
                while let Some(ev) = event_rx.recv().await {
                    if let Some(st) = event_app_handle.try_state::<AppState>() {
                        st.apply_core_event(&ev);
                    }
                    if matches!(ev, CoreEvent::HostApprovalRequested(_)) {
                        if let Some(main_win) = event_app_handle.get_webview_window("main") {
                            let _ = main_win.unminimize();
                            let _ = main_win.set_focus();
                        }
                    }
                    let _ = event_app_handle.emit(CORE_EVENT_TOPIC, &ev);
                }
            });

            if app.get_webview_window("main").is_none() {
                return Err("main window missing after Tauri setup".into());
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_local_info,
            commands::get_permissions,
            commands::recheck_permissions,
            commands::open_permission_settings,
            commands::list_discovered_peers,
            commands::list_trusted_peers,
            commands::revoke_trusted_peer,
            commands::submit_host_approval,
            commands::disconnect_active_host_session,
            commands::set_accepting_connections,
            commands::get_preferences,
            commands::update_preferences,
            commands::connect_discovered_peer,
            commands::connect_manual_peer,
            commands::confirm_host_identity,
            commands::get_session_bridge_info,
            commands::get_session_snapshot,
            commands::close_session,
            commands::switch_display,
            commands::set_quality_mode,
            commands::set_resolution_preset,
            commands::set_target_fps,
            commands::negotiate_video_codec,
            commands::set_clipboard_enabled,
            commands::send_shortcut,
            commands::list_remote_dir,
            commands::request_file_download,
            commands::upload_local_paths,
            commands::cancel_transfer,
            commands::cancel_batch,
            commands::pick_directory,
            commands::pick_files,
        ])
        .build(tauri::generate_context!())
        .expect("error while building ScreenLink Tauri application");

    app.run(move |app_handle, event| match event {
        RunEvent::Ready if smoke_check => {
            if smoke_flag_for_run.swap(true, Ordering::SeqCst) {
                return;
            }
            let Some(main_win) = app_handle.get_webview_window("main") else {
                error!("smoke check failed: main window missing on RunEvent::Ready");
                app_handle.exit(1);
                return;
            };
            let _ = main_win.label();

            let Some(st) = app_handle.try_state::<AppState>() else {
                error!("smoke check failed: AppState not managed");
                app_handle.exit(1);
                return;
            };
            let local_info = st.runtime.local_device_info();
            let bridge_addr = st.ws_bridge.local_addr();
            if local_info.device_id.as_str().len() != 64
                || bridge_addr.port() == 0
                || !bridge_addr.ip().is_loopback()
            {
                error!("smoke check failed: invalid runtime or WS bridge state");
                app_handle.exit(1);
                return;
            }

            tauri::async_runtime::block_on(async {
                st.shutdown().await;
            });

            println!("SCREENLINK_SMOKE_OK");
            let _ = std::io::stdout().flush();
            app_handle.exit(0);
        }
        RunEvent::Exit => {
            if let Some(st) = app_handle.try_state::<AppState>() {
                tauri::async_runtime::block_on(async {
                    st.shutdown().await;
                });
            }
        }
        _ => {}
    });
}

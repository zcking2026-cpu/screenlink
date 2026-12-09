pub mod commands;
pub mod state;
pub mod ws_bridge;

use std::io::Write;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sl_core::{AppPreferences, ControllerRuntime, CoreEvent};
use sl_host_ipc::client::{HostClientNotification, HostIpcClient};
use sl_host_ipc::paths::find_companion_binary;
use sl_host_ipc::protocol::HostIpcEvent;
use sl_host_ipc::service::ServiceManager;
use tauri::{Emitter, Manager, RunEvent};
use tracing::{error, info};

use crate::state::AppState;
use crate::ws_bridge::WsBridgeServer;

pub const CORE_EVENT_TOPIC: &str = "screenlink://core-event";
pub const HOST_DAEMON_STATE_TOPIC: &str = "screenlink://host-daemon-state";

const STALE_METADATA_PASSIVE_GRACE: Duration = Duration::from_millis(500);

fn is_smoke_check_enabled() -> bool {
    if std::env::args().any(|arg| arg == "--smoke-check") {
        return true;
    }
    matches!(
        std::env::var("SCREENLINK_SMOKE_CHECK").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    )
}

fn is_approval_prompt_enabled() -> bool {
    std::env::args().any(|arg| arg == "--approval-prompt")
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

fn focus_main_window(app_handle: &tauri::AppHandle) {
    if let Some(main_win) = app_handle.get_webview_window("main") {
        let _ = main_win.unminimize();
        let _ = main_win.set_focus();
    }
}

fn should_emit_host_daemon_state(notif: &HostClientNotification) -> bool {
    match notif {
        HostClientNotification::Connected { .. }
        | HostClientNotification::Disconnected
        | HostClientNotification::Resynced(_)
        | HostClientNotification::Event(HostIpcEvent::HostStateChanged(_)) => true,
        HostClientNotification::Event(HostIpcEvent::Core(ev)) => matches!(
            ev.as_ref(),
            CoreEvent::HostApprovalRequested(_)
                | CoreEvent::HostApprovalExpired { .. }
                | CoreEvent::HostApprovalResolved { .. }
                | CoreEvent::HostSessionConnected { .. }
                | CoreEvent::HostSessionDisconnected { .. }
                | CoreEvent::HostPortFallback { .. }
                | CoreEvent::InputElevationRequired { .. }
                | CoreEvent::PermissionStatusChanged { .. }
        ),
    }
}

pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let smoke_check = is_smoke_check_enabled();
    let approval_prompt = is_approval_prompt_enabled();
    let smoke_completed = Arc::new(AtomicBool::new(false));
    let smoke_flag_for_run = Arc::clone(&smoke_completed);

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            let config_dir = resolve_config_dir(app)?;
            std::fs::create_dir_all(&config_dir)?;
            let prefs_path = config_dir.join("preferences.json");
            let prefs = AppPreferences::load_or_default(&prefs_path)?;

            let hostd_binary = find_companion_binary("screenlink-hostd");
            let service_manager =
                Arc::new(ServiceManager::new(config_dir.clone(), hostd_binary.clone()));

            let (controller, mut controller_event_rx, ws_bridge, host_client, mut host_ipc_rx) =
                tauri::async_runtime::block_on(async {
                    let (controller, controller_event_rx) =
                        ControllerRuntime::start(config_dir.clone(), prefs).await?;
                    let ws_bridge = WsBridgeServer::start().await?;
                    let (host_client, host_ipc_rx) = HostIpcClient::start(config_dir.clone());
                    Ok::<_, Box<dyn std::error::Error>>((
                        controller,
                        controller_event_rx,
                        ws_bridge,
                        host_client,
                        host_ipc_rx,
                    ))
                })?;

            let info = controller.local_device_info();
            let bridge_addr = ws_bridge.local_addr();
            info!(
                device_code = %info.short_code,
                ws_bridge = %bridge_addr,
                hostd_binary = ?hostd_binary,
                config_dir = %config_dir.display(),
                "ScreenLink pure Controller runtime, localhost WS bridge, and hostd IPC client initialized"
            );

            let state = AppState::new(
                config_dir,
                Arc::new(controller),
                Arc::new(host_client),
                service_manager,
                Arc::new(ws_bridge),
            );
            let mut startup_events = Vec::new();
            while let Ok(ev) = controller_event_rx.try_recv() {
                state.apply_core_event(&ev);
                startup_events.push(ev);
            }
            app.manage(state);

            // Controller runtime event forwarder.
            let ctrl_app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                for ev in startup_events {
                    let _ = ctrl_app_handle.emit(CORE_EVENT_TOPIC, &ev);
                }
                while let Some(ev) = controller_event_rx.recv().await {
                    if let Some(st) = ctrl_app_handle.try_state::<AppState>() {
                        st.apply_core_event(&ev);
                    }
                    let _ = ctrl_app_handle.emit(CORE_EVENT_TOPIC, &ev);
                }
            });

            // Local `screenlink-hostd` IPC notification forwarder.
            let host_app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut passive_fallback_deadline: Option<Pin<Box<tokio::time::Sleep>>> =
                    Some(Box::pin(tokio::time::sleep(STALE_METADATA_PASSIVE_GRACE)));

                loop {
                    let notif = match passive_fallback_deadline.as_mut() {
                        Some(sleep) => {
                            tokio::select! {
                                biased;
                                maybe_notif = host_ipc_rx.recv() => maybe_notif,
                                _ = sleep.as_mut() => {
                                    passive_fallback_deadline = None;
                                    if let Some(st) = host_app_handle.try_state::<AppState>() {
                                        st.ensure_passive_discovery_if_disconnected();
                                    }
                                    continue;
                                }
                            }
                        }
                        None => host_ipc_rx.recv().await,
                    };

                    let Some(notif) = notif else {
                        break;
                    };

                    if matches!(notif, HostClientNotification::Connected { .. }) {
                        passive_fallback_deadline = None;
                    }

                    let should_focus = match &notif {
                        HostClientNotification::Connected { snapshot, .. } => {
                            !snapshot.pending_approvals.is_empty()
                        }
                        HostClientNotification::Event(HostIpcEvent::Core(ev)) => {
                            matches!(ev.as_ref(), CoreEvent::HostApprovalRequested(_))
                        }
                        _ => false,
                    };
                    let emit_daemon_state = should_emit_host_daemon_state(&notif);

                    let forwarded_events =
                        if let Some(st) = host_app_handle.try_state::<AppState>() {
                            st.apply_host_notification(&notif)
                        } else {
                            Vec::new()
                        };

                    if should_focus {
                        focus_main_window(&host_app_handle);
                    }

                    for ev in forwarded_events {
                        let _ = host_app_handle.emit(CORE_EVENT_TOPIC, &ev);
                    }

                    if emit_daemon_state {
                        if let Some(st) = host_app_handle.try_state::<AppState>() {
                            let status_dto = st.build_host_service_status().await;
                            let _ = host_app_handle.emit(HOST_DAEMON_STATE_TOPIC, &status_dto);
                        }
                    }
                }
            });

            let Some(main_win) = app.get_webview_window("main") else {
                return Err("main window missing after Tauri setup".into());
            };
            if approval_prompt {
                let _ = main_win.unminimize();
                let _ = main_win.set_focus();
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_host_service_status,
            commands::install_host_service,
            commands::uninstall_host_service,
            commands::start_host_service,
            commands::stop_host_service,
            commands::restart_host_service,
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
            let local_info = st.controller.local_device_info();
            let bridge_addr = st.ws_bridge.local_addr();
            if local_info.device_id.as_str().len() != 64
                || bridge_addr.port() == 0
                || !bridge_addr.ip().is_loopback()
            {
                error!("smoke check failed: invalid controller runtime or WS bridge state");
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

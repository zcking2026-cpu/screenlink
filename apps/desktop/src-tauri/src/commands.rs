use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sl_core::{
    AppPreferences, ControllerSession, ControllerSessionState, CoreEvent, DiscoveredPeerInfo,
    HostApprovalDecision, HostConfirmAction, TrustedPeerInfo,
};
use sl_protocol::{
    AvcProfileSpec, DeviceId, DirEntry, DownloadKind, HwVideoModeCap, PermissionReport,
    QualityMode, ResolutionPreset, SessionCloseReason, ShortcutId, TargetFps, VideoCodecKind,
};
use tauri::{
    AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder, Window, WindowEvent,
};
use tauri_plugin_dialog::DialogExt;
use tracing::warn;

use crate::state::{
    AppState, HostServiceStatusDto, LocalInfoDto, PreferencesPatch, SessionSnapshot,
};
use crate::ws_bridge::{BridgeSessionBackend, SessionBridgeInfo};
use crate::{CORE_EVENT_TOPIC, HOST_DAEMON_STATE_TOPIC, PREFERENCES_CHANGED_TOPIC};

const SERVICE_RECONNECT_WAIT: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectSessionResult {
    pub session_id: String,
    pub window_label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteDirListing {
    pub current_path: String,
    pub entries: Vec<DirEntry>,
}

fn require_session(state: &AppState, session_id: &str) -> Result<Arc<ControllerSession>, String> {
    state
        .controller
        .get_controller_session(session_id)
        .ok_or_else(|| format!("session not found: {session_id}"))
}

fn parse_prefix_hex(prefix_hex: &str) -> Result<[u8; 8], String> {
    let trimmed = prefix_hex.trim();
    if trimmed.len() != 16 {
        return Err(format!(
            "invalid discovery prefix hex length: expected 16 chars, got {}",
            trimmed.len()
        ));
    }
    let mut prefix = [0u8; 8];
    hex::decode_to_slice(trimmed, &mut prefix)
        .map_err(|err| format!("invalid discovery prefix hex: {err}"))?;
    Ok(prefix)
}

async fn attach_session_window(
    app: &AppHandle,
    state: &AppState,
    session: Arc<ControllerSession>,
    addr_hint: &str,
) -> Result<ConnectSessionResult, String> {
    let session_id = session.session_id().to_string();
    let window_label = format!("session-{session_id}");
    let title_target = session
        .host_info()
        .map(|h| h.display_name)
        .unwrap_or_else(|| addr_hint.to_string());

    state.register_session_window(&session, window_label.clone());

    let controller_for_orphan = Arc::clone(&state.controller);
    let app_for_orphan = app.clone();
    let label_for_orphan = window_label.clone();
    let teardown_cb = Arc::new(move |sid: String, reason: SessionCloseReason| {
        let ctrl = Arc::clone(&controller_for_orphan);
        let app_handle = app_for_orphan.clone();
        let win_label = label_for_orphan.clone();
        tauri::async_runtime::spawn(async move {
            let _ = ctrl.close_controller_session(&sid, reason).await;
            if let Some(st) = app_handle.try_state::<AppState>() {
                st.remove_session_tracking(&sid);
            }
            if let Some(win) = app_handle.get_webview_window(&win_label) {
                let _ = win.close();
            }
        });
    });

    state.ws_bridge.register_session(
        session_id.clone(),
        window_label.clone(),
        Arc::clone(&session) as Arc<dyn BridgeSessionBackend>,
        teardown_cb,
    );

    let url = WebviewUrl::App(PathBuf::from(format!("index.html#/session/{session_id}")));
    let win_res = WebviewWindowBuilder::new(app, &window_label, url)
        .title(format!("ScreenLink — {title_target}"))
        .inner_size(1280.0, 800.0)
        .min_inner_size(800.0, 520.0)
        .resizable(true)
        .center()
        .build();

    let window = match win_res {
        Ok(w) => w,
        Err(err) => {
            state
                .teardown_session(
                    &session_id,
                    SessionCloseReason::InternalError(format!(
                        "failed to open session window: {err}"
                    )),
                    true,
                )
                .await;
            return Err(format!("failed to create remote session window: {err}"));
        }
    };

    let app_for_events = app.clone();
    let sid_for_events = session_id.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::CloseRequested { .. } => {
            let app_handle = app_for_events.clone();
            let sid = sid_for_events.clone();
            tauri::async_runtime::spawn(async move {
                if let Some(st) = app_handle.try_state::<AppState>() {
                    st.teardown_session(&sid, SessionCloseReason::UserDisconnected, false)
                        .await;
                }
            });
        }
        WindowEvent::Destroyed => {
            let app_handle = app_for_events.clone();
            let sid = sid_for_events.clone();
            tauri::async_runtime::spawn(async move {
                if let Some(st) = app_handle.try_state::<AppState>() {
                    st.teardown_session(&sid, SessionCloseReason::UserDisconnected, true)
                        .await;
                }
            });
        }
        _ => {}
    });

    Ok(ConnectSessionResult {
        session_id,
        window_label,
    })
}

// --- Background Host Service Management Commands ---

#[tauri::command]
pub async fn get_host_service_status(
    state: State<'_, AppState>,
) -> Result<HostServiceStatusDto, String> {
    Ok(state.build_host_service_status().await)
}

#[tauri::command]
pub async fn install_host_service(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<HostServiceStatusDto, String> {
    let svc = state
        .service_manager
        .install()
        .await
        .map_err(|e| e.to_string())?;
    state.host_client.trigger_reconnect();
    state
        .wait_for_daemon_connected(svc.daemon_pid, SERVICE_RECONNECT_WAIT)
        .await;
    let dto = state.build_and_emit_host_service_status_from(svc, |dto| {
        let _ = app.emit(HOST_DAEMON_STATE_TOPIC, dto);
    });
    Ok(dto)
}

#[tauri::command]
pub async fn uninstall_host_service(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<HostServiceStatusDto, String> {
    let svc = state
        .service_manager
        .uninstall()
        .await
        .map_err(|e| e.to_string())?;
    state
        .wait_for_daemon_disconnected(SERVICE_RECONNECT_WAIT)
        .await;
    let dto = state.build_and_emit_host_service_status_from(svc, |dto| {
        let _ = app.emit(HOST_DAEMON_STATE_TOPIC, dto);
    });
    Ok(dto)
}

#[tauri::command]
pub async fn start_host_service(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<HostServiceStatusDto, String> {
    let svc = state
        .service_manager
        .start()
        .await
        .map_err(|e| e.to_string())?;
    state.host_client.trigger_reconnect();
    state
        .wait_for_daemon_connected(svc.daemon_pid, SERVICE_RECONNECT_WAIT)
        .await;
    let dto = state.build_and_emit_host_service_status_from(svc, |dto| {
        let _ = app.emit(HOST_DAEMON_STATE_TOPIC, dto);
    });
    Ok(dto)
}

#[tauri::command]
pub async fn stop_host_service(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<HostServiceStatusDto, String> {
    let svc = state
        .service_manager
        .stop()
        .await
        .map_err(|e| e.to_string())?;
    state
        .wait_for_daemon_disconnected(SERVICE_RECONNECT_WAIT)
        .await;
    let dto = state.build_and_emit_host_service_status_from(svc, |dto| {
        let _ = app.emit(HOST_DAEMON_STATE_TOPIC, dto);
    });
    Ok(dto)
}

#[tauri::command]
pub async fn restart_host_service(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<HostServiceStatusDto, String> {
    let svc = state
        .service_manager
        .restart()
        .await
        .map_err(|e| e.to_string())?;
    state.host_client.trigger_reconnect();
    state
        .wait_for_daemon_connected(svc.daemon_pid, SERVICE_RECONNECT_WAIT)
        .await;
    let dto = state.build_and_emit_host_service_status_from(svc, |dto| {
        let _ = app.emit(HOST_DAEMON_STATE_TOPIC, dto);
    });
    Ok(dto)
}

// --- Existing Local Info, Permissions, Discovery, Trust, Host Control & Preferences Commands ---

#[tauri::command]
pub fn get_local_info(state: State<'_, AppState>) -> Result<LocalInfoDto, String> {
    Ok(state.local_info())
}

#[tauri::command]
pub fn get_permissions(state: State<'_, AppState>) -> Result<PermissionReport, String> {
    Ok(state.permission_report())
}

#[tauri::command]
pub async fn recheck_permissions(state: State<'_, AppState>) -> Result<PermissionReport, String> {
    state.recheck_permissions().await
}

#[tauri::command]
pub async fn open_permission_settings(state: State<'_, AppState>) -> Result<(), String> {
    state.open_permission_settings().await
}

#[tauri::command]
pub async fn list_discovered_peers(
    state: State<'_, AppState>,
) -> Result<Vec<DiscoveredPeerInfo>, String> {
    Ok(state.list_discovered_peers_dto().await)
}

#[tauri::command]
pub async fn list_trusted_peers(
    state: State<'_, AppState>,
) -> Result<Vec<TrustedPeerInfo>, String> {
    state.list_trusted_peers_dto().await
}

#[tauri::command]
pub async fn revoke_trusted_peer(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
) -> Result<bool, String> {
    let parsed = DeviceId::parse(&device_id).map_err(|e| e.to_string())?;
    let (removed, offline_updated) = state.revoke_trusted_peer(parsed).await?;
    if let Some(updated_list) = offline_updated {
        let _ = app.emit(
            CORE_EVENT_TOPIC,
            &CoreEvent::TrustedPeersChanged(updated_list),
        );
    }
    Ok(removed)
}

#[tauri::command]
pub async fn submit_host_approval(
    state: State<'_, AppState>,
    request_id: u64,
    decision: HostApprovalDecision,
) -> Result<(), String> {
    state.submit_host_approval(request_id, decision).await
}

#[tauri::command]
pub async fn disconnect_active_host_session(state: State<'_, AppState>) -> Result<(), String> {
    state.disconnect_active_host_session().await
}

#[tauri::command]
pub async fn set_accepting_connections(
    state: State<'_, AppState>,
    accepting: bool,
) -> Result<(), String> {
    state.set_accepting_connections(accepting).await
}

#[tauri::command]
pub fn get_preferences(state: State<'_, AppState>) -> Result<AppPreferences, String> {
    Ok(state.get_preferences())
}

#[tauri::command]
pub async fn update_preferences(
    app: AppHandle,
    state: State<'_, AppState>,
    prefs: AppPreferences,
) -> Result<(), String> {
    state
        .update_preferences_and_emit(prefs, |saved| {
            let _ = app.emit(PREFERENCES_CHANGED_TOPIC, saved);
        })
        .await?;
    Ok(())
}

#[tauri::command]
pub async fn patch_preferences(
    app: AppHandle,
    state: State<'_, AppState>,
    patch: PreferencesPatch,
) -> Result<AppPreferences, String> {
    state
        .apply_preferences_patch_and_emit(patch, |saved| {
            let _ = app.emit(PREFERENCES_CHANGED_TOPIC, saved);
        })
        .await
}

#[tauri::command]
pub async fn patch_viewer_preferences(
    app: AppHandle,
    state: State<'_, AppState>,
    default_scale_mode: Option<String>,
    hud_pinned: Option<bool>,
) -> Result<AppPreferences, String> {
    state
        .apply_preferences_patch_and_emit(
            PreferencesPatch {
                default_scale_mode,
                hud_pinned,
                ..Default::default()
            },
            |saved| {
                let _ = app.emit(PREFERENCES_CHANGED_TOPIC, saved);
            },
        )
        .await
}

// --- Controller Session Commands ---

#[tauri::command]
pub async fn connect_discovered_peer(
    app: AppHandle,
    state: State<'_, AppState>,
    prefix_hex: String,
    addr: String,
    max_texture_size: u32,
) -> Result<ConnectSessionResult, String> {
    let prefix = parse_prefix_hex(&prefix_hex)?;
    let session = state
        .controller
        .connect_discovered(prefix, addr.clone(), max_texture_size)
        .await
        .map_err(|e| e.to_string())?;
    attach_session_window(&app, &state, session, &addr).await
}

#[tauri::command]
pub async fn connect_manual_peer(
    app: AppHandle,
    state: State<'_, AppState>,
    addr: String,
    max_texture_size: u32,
) -> Result<ConnectSessionResult, String> {
    let session = state
        .controller
        .connect_manual(addr.clone(), max_texture_size)
        .await
        .map_err(|e| e.to_string())?;
    attach_session_window(&app, &state, session, &addr).await
}

#[tauri::command]
pub async fn confirm_host_identity(
    state: State<'_, AppState>,
    session_id: String,
    action: HostConfirmAction,
) -> Result<(), String> {
    let session = require_session(&state, &session_id)?;
    let res = session
        .confirm_host_identity(action)
        .await
        .map_err(|e| e.to_string());
    if matches!(action, HostConfirmAction::Reject) {
        state
            .teardown_session(&session_id, SessionCloseReason::UserDisconnected, false)
            .await;
    } else if res.is_err() && session.is_closed() {
        // Handshake failed or Host rejected the connection: preserve rejection state if present,
        // unregister from WsBridgeServer and prune from ControllerRuntime without closing the window.
        let close_reason = match session.state() {
            ControllerSessionState::Rejected(reason) => {
                state.record_session_rejected(&session_id, reason);
                SessionCloseReason::UserDisconnected
            }
            ControllerSessionState::Closed(reason) => reason,
            _ => SessionCloseReason::UserDisconnected,
        };
        state
            .teardown_session(&session_id, close_reason, false)
            .await;
    }
    res
}

#[tauri::command]
pub fn get_session_bridge_info(
    window: Window,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<SessionBridgeInfo, String> {
    state
        .ws_bridge
        .issue_session_token(&session_id, window.label())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_session_snapshot(
    window: Window,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<SessionSnapshot, String> {
    state.snapshot_for_window(&session_id, window.label())
}

#[tauri::command]
pub async fn close_session(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    state
        .teardown_session(&session_id, SessionCloseReason::UserDisconnected, false)
        .await;
    Ok(())
}

#[tauri::command]
pub async fn switch_display(
    state: State<'_, AppState>,
    session_id: String,
    display_id: u32,
) -> Result<(), String> {
    let session = require_session(&state, &session_id)?;
    session
        .switch_display(display_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn set_quality_mode(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    mode: QualityMode,
) -> Result<Option<String>, String> {
    let session = require_session(&state, &session_id)?;
    session
        .set_quality_mode(mode)
        .await
        .map_err(|e| e.to_string())?;
    state.update_session_quality(&session_id, mode);
    match state
        .apply_preferences_patch_and_emit(
            PreferencesPatch {
                default_quality: Some(mode),
                ..Default::default()
            },
            |saved| {
                let _ = app.emit(PREFERENCES_CHANGED_TOPIC, saved);
            },
        )
        .await
    {
        Ok(_) => Ok(None),
        Err(err) => {
            warn!(%err, ?mode, "failed to persist quality preference from remote HUD");
            Ok(Some(err))
        }
    }
}

#[tauri::command]
pub async fn set_resolution_preset(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    preset: ResolutionPreset,
) -> Result<Option<String>, String> {
    let session = require_session(&state, &session_id)?;
    session
        .set_resolution_preset(preset)
        .await
        .map_err(|e| e.to_string())?;
    state.update_session_resolution(&session_id, preset);
    match state
        .apply_preferences_patch_and_emit(
            PreferencesPatch {
                default_resolution: Some(preset),
                ..Default::default()
            },
            |saved| {
                let _ = app.emit(PREFERENCES_CHANGED_TOPIC, saved);
            },
        )
        .await
    {
        Ok(_) => Ok(None),
        Err(err) => {
            warn!(%err, ?preset, "failed to persist resolution preference from remote HUD");
            Ok(Some(err))
        }
    }
}

#[tauri::command]
pub async fn set_target_fps(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    fps: TargetFps,
) -> Result<Option<String>, String> {
    let session = require_session(&state, &session_id)?;
    session
        .set_target_fps(fps)
        .await
        .map_err(|e| e.to_string())?;
    state.update_session_target_fps(&session_id, fps);
    match state
        .apply_preferences_patch_and_emit(
            PreferencesPatch {
                target_fps: Some(fps),
                ..Default::default()
            },
            |saved| {
                let _ = app.emit(PREFERENCES_CHANGED_TOPIC, saved);
            },
        )
        .await
    {
        Ok(_) => Ok(None),
        Err(err) => {
            warn!(%err, ?fps, "failed to persist target FPS preference from remote HUD");
            Ok(Some(err))
        }
    }
}

#[tauri::command]
pub async fn negotiate_video_codec(
    window: Window,
    state: State<'_, AppState>,
    session_id: String,
    preferred_codec: Option<VideoCodecKind>,
    accepted_profiles: Vec<AvcProfileSpec>,
    supported_modes: Vec<HwVideoModeCap>,
) -> Result<(), String> {
    state
        .negotiate_video_codec_for_window(
            &session_id,
            window.label(),
            preferred_codec,
            accepted_profiles,
            supported_modes,
        )
        .await
}

#[tauri::command]
pub async fn set_clipboard_enabled(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    enabled: bool,
) -> Result<Option<String>, String> {
    let session = require_session(&state, &session_id)?;
    session
        .set_clipboard_enabled(enabled)
        .await
        .map_err(|e| e.to_string())?;
    state.update_session_clipboard(&session_id, enabled);
    match state
        .apply_preferences_patch_and_emit(
            PreferencesPatch {
                clipboard_enabled: Some(enabled),
                ..Default::default()
            },
            |saved| {
                let _ = app.emit(PREFERENCES_CHANGED_TOPIC, saved);
            },
        )
        .await
    {
        Ok(_) => Ok(None),
        Err(err) => {
            warn!(%err, enabled, "failed to persist clipboard preference from remote HUD");
            Ok(Some(err))
        }
    }
}

#[tauri::command]
pub async fn send_shortcut(
    state: State<'_, AppState>,
    session_id: String,
    shortcut: ShortcutId,
) -> Result<(), String> {
    let session = require_session(&state, &session_id)?;
    session
        .send_shortcut(shortcut)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_remote_dir(
    state: State<'_, AppState>,
    session_id: String,
    path: Option<String>,
) -> Result<RemoteDirListing, String> {
    let session = require_session(&state, &session_id)?;
    let (current_path, entries) = session
        .list_remote_dir(path)
        .await
        .map_err(|e| e.to_string())?;
    Ok(RemoteDirListing {
        current_path,
        entries,
    })
}

#[tauri::command]
pub async fn request_file_download(
    state: State<'_, AppState>,
    session_id: String,
    remote_path: String,
    local_dest_dir: String,
    expected_kind: DownloadKind,
) -> Result<u64, String> {
    let session = require_session(&state, &session_id)?;
    session
        .request_file_download(remote_path, PathBuf::from(local_dest_dir), expected_kind)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn upload_local_paths(
    state: State<'_, AppState>,
    session_id: String,
    local_paths: Vec<String>,
    target_dir: Option<String>,
) -> Result<Vec<u64>, String> {
    let session = require_session(&state, &session_id)?;
    let paths: Vec<PathBuf> = local_paths.into_iter().map(PathBuf::from).collect();
    session
        .upload_local_paths(paths, target_dir)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cancel_transfer(
    state: State<'_, AppState>,
    session_id: String,
    transfer_id: u64,
) -> Result<(), String> {
    let session = require_session(&state, &session_id)?;
    session
        .cancel_transfer(transfer_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cancel_batch(
    state: State<'_, AppState>,
    session_id: String,
    batch_id: u64,
) -> Result<(), String> {
    let session = require_session(&state, &session_id)?;
    session
        .cancel_batch(batch_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pick_directory(
    app: AppHandle,
    title: Option<String>,
) -> Result<Option<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut builder = app.dialog().file();
    if let Some(t) = title {
        builder = builder.set_title(t);
    }
    builder.pick_folder(move |folder| {
        let resolved = folder
            .and_then(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().into_owned());
        let _ = tx.send(resolved);
    });
    rx.await
        .map_err(|_| "directory picker dialog closed unexpectedly".to_string())
}

#[tauri::command]
pub async fn pick_files(app: AppHandle, title: Option<String>) -> Result<Vec<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut builder = app.dialog().file();
    if let Some(t) = title {
        builder = builder.set_title(t);
    }
    builder.pick_files(move |files| {
        let resolved = files
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let _ = tx.send(resolved);
    });
    rx.await
        .map_err(|_| "file picker dialog closed unexpectedly".to_string())
}

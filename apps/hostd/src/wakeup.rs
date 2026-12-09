use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sl_core::HostApprovalRequest;
use sl_host_ipc::paths::{default_config_dir, find_companion_binary, paths_equal};
use sl_host_ipc::ApprovalWakeupHook;
use tracing::{info, warn};

pub const APPROVAL_WAKEUP_COOLDOWN: Duration = Duration::from_secs(3);

#[cfg_attr(not(unix), allow(dead_code))]
const PROMPT_LAUNCH_FAILURE_WINDOW: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeupLaunchCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub custom_config_dir: Option<PathBuf>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WakeupOutcome {
    GuiLaunched,
    GuiSuppressedByCooldown,
    CliInstructionsLogged,
}

type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;
type GuiResolverFn = Arc<dyn Fn() -> Option<WakeupLaunchCommand> + Send + Sync>;
type GuiLauncherFn = Arc<dyn Fn(WakeupLaunchCommand, &HostApprovalRequest) + Send + Sync>;
type CliFallbackFn = Arc<dyn Fn(&HostApprovalRequest) + Send + Sync>;

pub struct ApprovalWakeup {
    cooldown: Duration,
    last_gui_launch: Mutex<Option<Instant>>,
    clock: ClockFn,
    resolve_gui: GuiResolverFn,
    gui_launcher: GuiLauncherFn,
    cli_fallback: CliFallbackFn,
}

impl ApprovalWakeup {
    pub fn with_hooks<C, R, L, F>(
        cooldown: Duration,
        clock: C,
        resolve_gui: R,
        gui_launcher: L,
        cli_fallback: F,
    ) -> Self
    where
        C: Fn() -> Instant + Send + Sync + 'static,
        R: Fn() -> Option<WakeupLaunchCommand> + Send + Sync + 'static,
        L: Fn(WakeupLaunchCommand, &HostApprovalRequest) + Send + Sync + 'static,
        F: Fn(&HostApprovalRequest) + Send + Sync + 'static,
    {
        Self {
            cooldown,
            last_gui_launch: Mutex::new(None),
            clock: Arc::new(clock),
            resolve_gui: Arc::new(resolve_gui),
            gui_launcher: Arc::new(gui_launcher),
            cli_fallback: Arc::new(cli_fallback),
        }
    }

    /// Dispatches an approval wakeup when no desktop GUI subscriber is attached.
    ///
    /// When a desktop GUI launcher resolves, enforces the configured cooldown window to avoid
    /// spawning duplicate GUI processes. When no GUI launcher resolves (headless mode), always
    /// logs CLI approval instructions without applying the GUI launch cooldown so distinct
    /// approval requests arriving within the cooldown window are never suppressed.
    pub fn trigger(&self, req: &HostApprovalRequest) -> WakeupOutcome {
        let Some(cmd) = (self.resolve_gui)() else {
            (self.cli_fallback)(req);
            return WakeupOutcome::CliInstructionsLogged;
        };

        let now = (self.clock)();
        {
            let mut last = self
                .last_gui_launch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = *last {
                if now.saturating_duration_since(prev) < self.cooldown {
                    return WakeupOutcome::GuiSuppressedByCooldown;
                }
            }
            *last = Some(now);
        }

        (self.gui_launcher)(cmd, req);
        WakeupOutcome::GuiLaunched
    }
}

pub fn build_approval_wakeup_hook(config_dir: PathBuf) -> ApprovalWakeupHook {
    let custom_config_dir = effective_custom_config_dir(&config_dir);
    let wakeup = Arc::new(ApprovalWakeup::with_hooks(
        APPROVAL_WAKEUP_COOLDOWN,
        Instant::now,
        move || resolve_desktop_launch_command(custom_config_dir.as_deref()),
        spawn_detached_wakeup,
        log_cli_approval_instructions,
    ));

    Arc::new(move |req| {
        let _ = wakeup.trigger(req);
    })
}

/// Detects an enclosing macOS `.app` bundle when `exe_path` resides at
/// `<Bundle>.app/Contents/MacOS/<binary>`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn detect_macos_app_bundle(exe_path: &Path) -> Option<PathBuf> {
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name() != Some(OsStr::new("MacOS")) {
        return None;
    }

    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name() != Some(OsStr::new("Contents")) {
        return None;
    }

    let app_bundle = contents_dir.parent()?;
    if app_bundle.extension() != Some(OsStr::new("app")) {
        return None;
    }
    if app_bundle
        .file_stem()
        .is_none_or(|stem| stem.is_empty())
    {
        return None;
    }

    Some(app_bundle.to_path_buf())
}

/// Resolves the macOS desktop approval launch command given the current `screenlink-hostd`
/// executable path and an optional sibling `screenlink-desktop` binary path.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn resolve_macos_launch_command(
    current_exe: &Path,
    sibling_desktop: Option<&Path>,
    custom_config_dir: Option<&Path>,
) -> Option<WakeupLaunchCommand> {
    let desktop = sibling_desktop?;
    let custom_dir = custom_config_dir.map(Path::to_path_buf);

    if let Some(app_bundle) = detect_macos_app_bundle(current_exe) {
        return Some(WakeupLaunchCommand {
            program: PathBuf::from("/usr/bin/open"),
            args: vec![
                "-a".to_string(),
                app_bundle.to_string_lossy().into_owned(),
                "--args".to_string(),
                "--approval-prompt".to_string(),
            ],
            custom_config_dir: custom_dir,
        });
    }

    Some(WakeupLaunchCommand {
        program: desktop.to_path_buf(),
        args: vec!["--approval-prompt".to_string()],
        custom_config_dir: custom_dir,
    })
}

fn effective_custom_config_dir(config_dir: &Path) -> Option<PathBuf> {
    let default_dir = default_config_dir();
    if paths_equal(config_dir, &default_dir) {
        None
    } else {
        Some(config_dir.to_path_buf())
    }
}

fn resolve_desktop_launch_command(custom_config_dir: Option<&Path>) -> Option<WakeupLaunchCommand> {
    let custom_config_dir = custom_config_dir.map(Path::to_path_buf);

    // 1. Explicit desktop binary override via environment variable.
    if let Some(env_bin) = std::env::var_os("SCREENLINK_DESKTOP_BIN") {
        let non_empty = !env_bin.is_empty()
            && env_bin
                .to_str()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(true);
        if non_empty {
            let bin_path = match env_bin.to_str() {
                Some(s) => PathBuf::from(s.trim()),
                None => PathBuf::from(env_bin),
            };
            return Some(WakeupLaunchCommand {
                program: bin_path,
                args: vec!["--approval-prompt".to_string()],
                custom_config_dir,
            });
        }
    }

    // 2. macOS .app bundle or sibling desktop binary.
    #[cfg(target_os = "macos")]
    {
        let current_exe = std::env::current_exe().ok()?;
        let sibling_desktop = find_companion_binary("screenlink-desktop");
        resolve_macos_launch_command(
            &current_exe,
            sibling_desktop.as_deref(),
            custom_config_dir.as_deref(),
        )
    }

    // 3. Linux desktop binary only when a graphical display session is present.
    #[cfg(target_os = "linux")]
    {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_display {
            return None;
        }
        find_companion_binary("screenlink-desktop").map(|bin| WakeupLaunchCommand {
            program: bin,
            args: vec!["--approval-prompt".to_string()],
            custom_config_dir,
        })
    }

    // 4. Windows and other platforms: sibling desktop binary.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        find_companion_binary("screenlink-desktop").map(|bin| WakeupLaunchCommand {
            program: bin,
            args: vec!["--approval-prompt".to_string()],
            custom_config_dir,
        })
    }
}

fn spawn_detached_wakeup(launch: WakeupLaunchCommand, req: &HostApprovalRequest) {
    let req_for_thread = req.clone();
    let spawn_res = std::thread::Builder::new()
        .name("hostd-wakeup".to_string())
        .spawn(move || {
            let mut cmd = Command::new(&launch.program);
            cmd.args(&launch.args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            if let Some(ref custom_dir) = launch.custom_config_dir {
                cmd.env("SCREENLINK_CONFIG_DIR", custom_dir);
            }

            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                cmd.process_group(0);
            }

            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
                cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
            }

            let started = Instant::now();
            match cmd.spawn() {
                Ok(child) => {
                    info!(
                        program = %launch.program.display(),
                        request_id = req_for_thread.request_id,
                        "launched desktop approval prompt"
                    );
                    #[cfg(unix)]
                    reap_unix_wakeup_child(child, started, &launch.program, &req_for_thread);
                    #[cfg(not(unix))]
                    let _ = (child, started);
                }
                Err(err) => {
                    warn!(
                        %err,
                        program = %launch.program.display(),
                        request_id = req_for_thread.request_id,
                        "failed to launch desktop approval prompt"
                    );
                    log_cli_approval_instructions(&req_for_thread);
                }
            }
        });

    if let Err(err) = spawn_res {
        warn!(%err, request_id = req.request_id, "failed to spawn approval wakeup thread");
        log_cli_approval_instructions(req);
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
fn should_log_cli_fallback_on_exit(success: bool, elapsed: Duration) -> bool {
    !success && elapsed <= PROMPT_LAUNCH_FAILURE_WINDOW
}

#[cfg(unix)]
fn reap_unix_wakeup_child(
    mut child: std::process::Child,
    started: Instant,
    program: &Path,
    req: &HostApprovalRequest,
) {
    match child.wait() {
        Ok(status) => {
            let elapsed = started.elapsed();
            if !status.success() {
                let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                warn!(
                    %status,
                    elapsed_ms,
                    program = %program.display(),
                    request_id = req.request_id,
                    "desktop approval prompt exited with non-zero status"
                );
                if should_log_cli_fallback_on_exit(status.success(), elapsed) {
                    log_cli_approval_instructions(req);
                }
            }
        }
        Err(err) => {
            warn!(
                %err,
                program = %program.display(),
                request_id = req.request_id,
                "failed to wait on desktop approval prompt child process"
            );
        }
    }
}

fn log_cli_approval_instructions(req: &HostApprovalRequest) {
    warn!(
        request_id = req.request_id,
        peer = %req.display_name,
        short_code = %req.short_code,
        remote_ip = %req.remote_ip,
        expires_in_secs = req.expires_in_secs,
        has_active_session = req.has_active_session,
        "incoming connection requires approval (no desktop GUI attached). Run one of:\n  \
         screenlink-hostd approve allow {id} --trust\n  \
         screenlink-hostd approve allow {id}\n  \
         screenlink-hostd approve reject {id}",
        id = req.request_id,
    );
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use sl_protocol::{DeviceId, OsKind};

    use super::*;

    fn sample_request(id: u64) -> HostApprovalRequest {
        HostApprovalRequest {
            request_id: id,
            device_id: DeviceId::from_bytes([0x11; 32]),
            short_code: "1111-1111-1111".to_string(),
            display_name: "Test Controller".to_string(),
            os_kind: OsKind::MacOS,
            remote_ip: "192.168.1.50".to_string(),
            expires_in_secs: 60,
            is_trusted_peer: false,
            has_active_session: false,
        }
    }

    #[test]
    fn approval_wakeup_enforces_3s_cooldown_for_gui_launches() {
        let base = Instant::now();
        let clock_now = Arc::new(Mutex::new(base));
        let clock_ref = Arc::clone(&clock_now);

        let launches = Arc::new(AtomicUsize::new(0));
        let launches_ref = Arc::clone(&launches);
        let cli_logs = Arc::new(AtomicUsize::new(0));
        let cli_logs_ref = Arc::clone(&cli_logs);

        let wakeup = ApprovalWakeup::with_hooks(
            APPROVAL_WAKEUP_COOLDOWN,
            move || *clock_ref.lock().unwrap(),
            || {
                Some(WakeupLaunchCommand {
                    program: PathBuf::from("/usr/local/bin/screenlink-desktop"),
                    args: vec!["--approval-prompt".to_string()],
                    custom_config_dir: None,
                })
            },
            move |_cmd, _req| {
                launches_ref.fetch_add(1, Ordering::SeqCst);
            },
            move |_req| {
                cli_logs_ref.fetch_add(1, Ordering::SeqCst);
            },
        );

        let req = sample_request(1);
        assert_eq!(
            wakeup.trigger(&req),
            WakeupOutcome::GuiLaunched,
            "first trigger must launch"
        );
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert_eq!(cli_logs.load(Ordering::SeqCst), 0);

        *clock_now.lock().unwrap() = base + Duration::from_secs(1);
        assert_eq!(
            wakeup.trigger(&req),
            WakeupOutcome::GuiSuppressedByCooldown,
            "trigger within 3s must be suppressed"
        );
        assert_eq!(launches.load(Ordering::SeqCst), 1);

        *clock_now.lock().unwrap() = base + Duration::from_millis(2999);
        assert_eq!(
            wakeup.trigger(&req),
            WakeupOutcome::GuiSuppressedByCooldown,
            "trigger at 2999ms must still be suppressed"
        );
        assert_eq!(launches.load(Ordering::SeqCst), 1);

        *clock_now.lock().unwrap() = base + Duration::from_secs(3);
        assert_eq!(
            wakeup.trigger(&req),
            WakeupOutcome::GuiLaunched,
            "trigger at >= 3s cooldown boundary must launch again"
        );
        assert_eq!(launches.load(Ordering::SeqCst), 2);

        *clock_now.lock().unwrap() = base + Duration::from_secs(4);
        assert_eq!(
            wakeup.trigger(&req),
            WakeupOutcome::GuiSuppressedByCooldown,
            "subsequent trigger within 3s of second launch must be suppressed"
        );
        assert_eq!(launches.load(Ordering::SeqCst), 2);
        assert_eq!(cli_logs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn headless_cli_approval_logging_is_never_suppressed_by_gui_cooldown() {
        let base = Instant::now();
        let clock_now = Arc::new(Mutex::new(base));
        let clock_ref = Arc::clone(&clock_now);

        let launches = Arc::new(AtomicUsize::new(0));
        let launches_ref = Arc::clone(&launches);
        let logged_ids = Arc::new(Mutex::new(Vec::<u64>::new()));
        let logged_ids_ref = Arc::clone(&logged_ids);

        let wakeup = ApprovalWakeup::with_hooks(
            APPROVAL_WAKEUP_COOLDOWN,
            move || *clock_ref.lock().unwrap(),
            || None,
            move |_cmd, _req| {
                launches_ref.fetch_add(1, Ordering::SeqCst);
            },
            move |req| {
                logged_ids_ref.lock().unwrap().push(req.request_id);
            },
        );

        assert_eq!(
            wakeup.trigger(&sample_request(10)),
            WakeupOutcome::CliInstructionsLogged
        );

        *clock_now.lock().unwrap() = base + Duration::from_millis(250);
        assert_eq!(
            wakeup.trigger(&sample_request(11)),
            WakeupOutcome::CliInstructionsLogged
        );

        *clock_now.lock().unwrap() = base + Duration::from_millis(900);
        assert_eq!(
            wakeup.trigger(&sample_request(12)),
            WakeupOutcome::CliInstructionsLogged
        );

        assert_eq!(launches.load(Ordering::SeqCst), 0);
        assert_eq!(*logged_ids.lock().unwrap(), vec![10, 11, 12]);
    }

    #[test]
    fn macos_app_bundle_detection_uses_open_command() {
        let bundle_exe = Path::new("/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd");
        let bundle_desktop =
            Path::new("/Applications/ScreenLink.app/Contents/MacOS/screenlink-desktop");
        assert_eq!(
            detect_macos_app_bundle(bundle_exe),
            Some(PathBuf::from("/Applications/ScreenLink.app"))
        );

        let launch_in_bundle =
            resolve_macos_launch_command(bundle_exe, Some(bundle_desktop), None)
                .expect("should resolve /usr/bin/open for .app bundle");
        assert_eq!(launch_in_bundle.program, PathBuf::from("/usr/bin/open"));
        assert_eq!(
            launch_in_bundle.args,
            vec![
                "-a".to_string(),
                "/Applications/ScreenLink.app".to_string(),
                "--args".to_string(),
                "--approval-prompt".to_string(),
            ]
        );

        let standalone_exe = Path::new("/usr/local/bin/screenlink-hostd");
        let standalone_desktop = Path::new("/usr/local/bin/screenlink-desktop");
        assert_eq!(detect_macos_app_bundle(standalone_exe), None);

        let launch_standalone =
            resolve_macos_launch_command(standalone_exe, Some(standalone_desktop), None)
                .expect("should resolve sibling screenlink-desktop outside .app bundle");
        assert_eq!(launch_standalone.program, standalone_desktop.to_path_buf());
        assert_eq!(
            launch_standalone.args,
            vec!["--approval-prompt".to_string()]
        );

        assert_eq!(resolve_macos_launch_command(bundle_exe, None, None), None);
    }

    #[test]
    fn wakeup_exit_fallback_triggers_only_on_prompt_nonzero_exit() {
        assert!(!should_log_cli_fallback_on_exit(
            true,
            Duration::from_millis(20)
        ));
        assert!(!should_log_cli_fallback_on_exit(
            true,
            Duration::from_secs(30)
        ));
        assert!(should_log_cli_fallback_on_exit(
            false,
            Duration::from_millis(50)
        ));
        assert!(should_log_cli_fallback_on_exit(
            false,
            PROMPT_LAUNCH_FAILURE_WINDOW
        ));
        assert!(!should_log_cli_fallback_on_exit(
            false,
            PROMPT_LAUNCH_FAILURE_WINDOW + Duration::from_millis(1)
        ));
    }
}

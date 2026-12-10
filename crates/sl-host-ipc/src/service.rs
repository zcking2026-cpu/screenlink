use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::client::HostIpcConnection;
use crate::paths::{
    absolutize_config_dir, default_config_dir, hostd_lock_path, ipc_metadata_path,
    is_hostd_lock_held, paths_equal,
};
use crate::protocol::{read_ipc_metadata, IpcClientKind, IpcRequest};
use crate::HostIpcError;

pub const MACOS_LAUNCH_AGENT_LABEL: &str = "com.screenlink.hostd";
pub const WINDOWS_RUN_VALUE_NAME: &str = "ScreenLinkHost";
pub const LINUX_SYSTEMD_UNIT_NAME: &str = "screenlink-hostd.service";

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const LINUX_XDG_DESKTOP_NAME: &str = "screenlink-hostd.desktop";
#[cfg(windows)]
const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

const DAEMON_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const DAEMON_WAIT_TIMEOUT: Duration = Duration::from_secs(3);
const DAEMON_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceMechanism {
    MacOsLaunchAgent,
    WindowsRegistryRun,
    LinuxSystemdUser,
    LinuxXdgAutostart,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub mechanism: ServiceMechanism,
    pub autostart_installed: bool,
    pub registered_binary_path: Option<PathBuf>,
    pub expected_binary_path: Option<PathBuf>,
    pub path_mismatch: bool,
    pub daemon_running: bool,
    pub daemon_pid: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct ServiceManager {
    config_dir: PathBuf,
    hostd_binary: Option<PathBuf>,
}

impl ServiceManager {
    pub fn new(config_dir: PathBuf, hostd_binary: Option<PathBuf>) -> Self {
        Self {
            config_dir: absolutize_config_dir(&config_dir),
            hostd_binary,
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn expected_binary_path(&self) -> Option<&Path> {
        self.hostd_binary.as_deref()
    }

    pub async fn status(&self) -> ServiceStatus {
        let (daemon_running, daemon_pid) = self.probe_daemon().await;
        self.build_status(daemon_running, daemon_pid).await
    }

    pub async fn status_checked(&self) -> Result<ServiceStatus, HostIpcError> {
        let daemon_pid = self.probe_daemon_checked().await?;
        Ok(self.build_status(daemon_pid.is_some(), daemon_pid).await)
    }

    async fn build_status(&self, daemon_running: bool, daemon_pid: Option<u32>) -> ServiceStatus {
        let expected_binary_path = self.hostd_binary.clone();

        let (mechanism, autostart_installed, registered_binary_path) =
            platform::inspect_autostart().await;

        let path_mismatch = detect_path_mismatch(
            registered_binary_path.as_deref(),
            expected_binary_path.as_deref(),
        );

        ServiceStatus {
            mechanism,
            autostart_installed,
            registered_binary_path,
            expected_binary_path,
            path_mismatch,
            daemon_running,
            daemon_pid,
        }
    }

    pub async fn install(&self) -> Result<ServiceStatus, HostIpcError> {
        platform::install(self).await
    }

    pub async fn uninstall(&self) -> Result<ServiceStatus, HostIpcError> {
        platform::uninstall(self).await
    }

    pub async fn start(&self) -> Result<ServiceStatus, HostIpcError> {
        platform::start(self).await
    }

    pub async fn stop(&self) -> Result<ServiceStatus, HostIpcError> {
        platform::stop(self).await
    }

    pub async fn restart(&self) -> Result<ServiceStatus, HostIpcError> {
        self.stop().await?;
        self.start().await
    }

    fn effective_custom_config_dir(&self) -> Option<&Path> {
        let default_dir = default_config_dir();
        if paths_equal(&self.config_dir, &default_dir) {
            None
        } else {
            Some(self.config_dir.as_path())
        }
    }

    fn require_expected_binary(&self) -> Result<&Path, HostIpcError> {
        let bin = self.hostd_binary.as_deref().ok_or_else(|| {
            HostIpcError::Service(
                "screenlink-hostd binary path is not configured or could not be found".to_string(),
            )
        })?;
        if !bin.is_file() {
            return Err(HostIpcError::Service(format!(
                "screenlink-hostd binary not found at {}",
                bin.display()
            )));
        }
        Ok(bin)
    }

    async fn probe_daemon_checked(&self) -> Result<Option<u32>, HostIpcError> {
        let connect_fut = HostIpcConnection::connect(&self.config_dir, IpcClientKind::Cli, false);
        match tokio::time::timeout(DAEMON_PROBE_TIMEOUT, connect_fut).await {
            Ok(Ok((conn, _snapshot, daemon_pid, _version))) => {
                conn.close();
                Ok(Some(daemon_pid))
            }
            Ok(Err(HostIpcError::NotRunning)) => {
                if is_hostd_lock_held(&self.config_dir)? {
                    Err(HostIpcError::Service(format!(
                        "host daemon lock is held at {}, but local IPC is unreachable (daemon may be starting, shutting down, or unhealthy)",
                        hostd_lock_path(&self.config_dir).display()
                    )))
                } else {
                    Ok(None)
                }
            }
            Ok(Err(err)) => Err(err),
            Err(_elapsed) => Err(HostIpcError::Timeout),
        }
    }

    async fn probe_daemon(&self) -> (bool, Option<u32>) {
        let connect_fut = HostIpcConnection::connect(&self.config_dir, IpcClientKind::Cli, false);
        match tokio::time::timeout(DAEMON_PROBE_TIMEOUT, connect_fut).await {
            Ok(Ok((conn, _snapshot, daemon_pid, _version))) => {
                conn.close();
                (true, Some(daemon_pid))
            }
            Ok(Err(_)) | Err(_) => (false, None),
        }
    }

    async fn wait_for_daemon_ready(&self) -> Result<u32, HostIpcError> {
        let deadline = tokio::time::Instant::now() + DAEMON_WAIT_TIMEOUT;
        loop {
            if let (true, Some(pid)) = self.probe_daemon().await {
                return Ok(pid);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(HostIpcError::Service(format!(
                    "host daemon did not become reachable over IPC within {} ms",
                    DAEMON_WAIT_TIMEOUT.as_millis()
                )));
            }
            tokio::time::sleep(DAEMON_POLL_INTERVAL).await;
        }
    }

    fn is_hostd_lock_released(&self) -> bool {
        match is_hostd_lock_held(&self.config_dir) {
            Ok(held) => !held,
            Err(err) => {
                warn!(
                    %err,
                    path = %hostd_lock_path(&self.config_dir).display(),
                    "failed to probe hostd.lock while waiting for daemon shutdown"
                );
                false
            }
        }
    }

    /// Ensures no daemon is currently running or mid-exit before spawning/kickstarting a new
    /// instance. Returns `Ok(true)` if a live daemon is already reachable over IPC, or `Ok(false)`
    /// once both `probe_daemon()` is false and `hostd.lock` is released.
    #[cfg_attr(
        not(any(target_os = "macos", windows, target_os = "linux")),
        allow(dead_code)
    )]
    async fn wait_for_start_precondition(&self) -> Result<bool, HostIpcError> {
        if self.probe_daemon().await.0 {
            return Ok(true);
        }
        if self.is_hostd_lock_released() {
            return Ok(false);
        }

        let deadline = tokio::time::Instant::now() + DAEMON_WAIT_TIMEOUT;
        loop {
            if self.probe_daemon().await.0 {
                return Ok(true);
            }
            if self.is_hostd_lock_released() {
                return Ok(self.probe_daemon().await.0);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(HostIpcError::Service(format!(
                    "host daemon lock remained held without becoming reachable within {} ms",
                    DAEMON_WAIT_TIMEOUT.as_millis()
                )));
            }
            tokio::time::sleep(DAEMON_POLL_INTERVAL).await;
        }
    }

    async fn wait_for_daemon_stopped(&self) -> Result<(), HostIpcError> {
        let deadline = tokio::time::Instant::now() + DAEMON_WAIT_TIMEOUT;
        loop {
            let (running, _) = self.probe_daemon().await;
            if !running && self.is_hostd_lock_released() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(HostIpcError::Service(format!(
                    "host daemon did not stop within {} ms",
                    DAEMON_WAIT_TIMEOUT.as_millis()
                )));
            }
            tokio::time::sleep(DAEMON_POLL_INTERVAL).await;
        }
    }

    async fn stop_daemon_via_ipc(&self) -> Result<(), HostIpcError> {
        match read_ipc_metadata(&ipc_metadata_path(&self.config_dir)) {
            Ok(_) => {}
            Err(HostIpcError::NotRunning) => {
                if !self.is_hostd_lock_released() {
                    return self.wait_for_daemon_stopped().await;
                }
                return Ok(());
            }
            Err(err) => {
                warn!(%err, "ignoring unreadable IPC metadata while stopping daemon");
                if !self.is_hostd_lock_released() {
                    return self.wait_for_daemon_stopped().await;
                }
                return Ok(());
            }
        }

        let connect_fut = HostIpcConnection::connect(&self.config_dir, IpcClientKind::Cli, false);
        let conn = match tokio::time::timeout(DAEMON_PROBE_TIMEOUT, connect_fut).await {
            Ok(Ok((conn, _snapshot, _pid, _version))) => conn,
            Ok(Err(HostIpcError::NotRunning)) => {
                if !self.is_hostd_lock_released() {
                    return self.wait_for_daemon_stopped().await;
                }
                return Ok(());
            }
            Ok(Err(HostIpcError::Disconnected)) => {
                // Daemon may close an accepted IPC socket mid-handshake during async teardown
                // (e.g. immediately after `launchctl bootout` or `systemctl --user disable --now`).
                return self.wait_for_daemon_stopped().await;
            }
            Ok(Err(err)) => return Err(err),
            Err(_) => return Err(HostIpcError::Timeout),
        };

        let req_res = tokio::time::timeout(
            DAEMON_WAIT_TIMEOUT,
            conn.request(IpcRequest::ShutdownDaemon),
        )
        .await;
        conn.close();

        match req_res {
            Ok(Ok(_)) | Ok(Err(HostIpcError::Disconnected)) => {}
            Ok(Err(err)) => return Err(err),
            Err(_) => return Err(HostIpcError::Timeout),
        }

        self.wait_for_daemon_stopped().await
    }
}

/// Renders a macOS user-session Aqua `LaunchAgent` plist for `screenlink-hostd`.
pub fn render_macos_launch_agent_plist(
    binary_path: &Path,
    config_dir: Option<&Path>,
    log_path: &Path,
) -> String {
    let bin = xml_escape(&binary_path.to_string_lossy());
    let log = xml_escape(&log_path.to_string_lossy());

    let mut args_xml = format!(
        "        <string>{bin}</string>\n        <string>run</string>\n"
    );
    if let Some(dir) = config_dir {
        let escaped_dir = xml_escape(&dir.to_string_lossy());
        args_xml.push_str("        <string>--config-dir</string>\n");
        args_xml.push_str(&format!("        <string>{escaped_dir}</string>\n"));
    }

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{MACOS_LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// Extracts the first `ProgramArguments` string (the daemon binary path) from a macOS LaunchAgent plist.
pub fn parse_macos_plist_binary_path(plist_xml: &str) -> Option<PathBuf> {
    let args = parse_macos_plist_program_arguments(plist_xml)?;
    let first = args.into_iter().next()?;
    if first.is_empty() {
        None
    } else {
        Some(PathBuf::from(first))
    }
}

/// Extracts the effective `--config-dir` targeted by a macOS LaunchAgent plist, defaulting to
/// [`default_config_dir()`] when `--config-dir` is omitted from `ProgramArguments`.
///
/// Returns `None` if the plist has no valid `ProgramArguments` entry.
pub fn parse_macos_plist_config_dir(plist_xml: &str) -> Option<PathBuf> {
    let args = parse_macos_plist_program_arguments(plist_xml)?;
    if args.first().is_none_or(|first| first.is_empty()) {
        return None;
    }
    Some(extract_config_dir_from_args(&args[1..]).unwrap_or_else(default_config_dir))
}

fn parse_macos_plist_program_arguments(plist_xml: &str) -> Option<Vec<String>> {
    let key_tag = "<key>ProgramArguments</key>";
    let key_idx = plist_xml.find(key_tag)?;
    let after_key = &plist_xml[key_idx + key_tag.len()..];

    let array_open = "<array>";
    let array_idx = after_key.find(array_open)?;
    // Ensure we didn't skip past another <key> (e.g., if ProgramArguments had <array/>).
    if after_key
        .find("<key>")
        .is_some_and(|next_key_idx| next_key_idx < array_idx)
    {
        return None;
    }

    let after_array = &after_key[array_idx + array_open.len()..];
    let array_end = after_array.find("</array>")?;
    let mut rest = &after_array[..array_end];

    let str_open = "<string>";
    let str_close = "</string>";
    let mut args = Vec::new();
    while let Some(str_start) = rest.find(str_open) {
        let after_str = &rest[str_start + str_open.len()..];
        let str_end = after_str.find(str_close)?;
        args.push(xml_unescape(&after_str[..str_end]));
        rest = &after_str[str_end + str_close.len()..];
    }

    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

/// Formats the `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` command string for `screenlink-hostd`.
pub fn format_windows_run_command(binary_path: &Path, config_dir: Option<&Path>) -> String {
    let bin = quote_windows_arg(&binary_path.to_string_lossy());
    match config_dir {
        Some(dir) => {
            let quoted_dir = quote_windows_arg(&dir.to_string_lossy());
            format!("{bin} run --config-dir {quoted_dir}")
        }
        None => format!("{bin} run"),
    }
}

/// Extracts `argv[0]` (the daemon binary path) from a Windows `Run` command string.
pub fn parse_windows_run_binary_path(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim_start_matches([' ', '\t']);
    if trimmed.is_empty() {
        return None;
    }

    let raw = if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        &rest[..end]
    } else {
        let end = trimmed.find([' ', '\t']).unwrap_or(trimmed.len());
        &trimmed[..end]
    };

    if raw.is_empty() {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

/// Renders a Linux `systemd --user` service unit for `screenlink-hostd`.
pub fn render_linux_systemd_unit(binary_path: &Path, config_dir: Option<&Path>) -> String {
    let bin = quote_systemd_arg(&binary_path.to_string_lossy());
    let exec_start = match config_dir {
        Some(dir) => {
            let quoted_dir = quote_systemd_arg(&dir.to_string_lossy());
            format!("{bin} run --config-dir {quoted_dir}")
        }
        None => format!("{bin} run"),
    };

    format!(
        "[Unit]\n\
Description=ScreenLink Host Daemon\n\
After=graphical-session.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec_start}\n\
PassEnvironment=DISPLAY XAUTHORITY XDG_SESSION_TYPE WAYLAND_DISPLAY XDG_RUNTIME_DIR\n\
Restart=on-failure\n\
RestartSec=2\n\
\n\
[Install]\n\
WantedBy=graphical-session.target default.target\n"
    )
}

/// Extracts the executable binary path from the active `ExecStart=` directive of a systemd unit.
pub fn parse_linux_systemd_exec_start(unit_text: &str) -> Option<PathBuf> {
    let args = parse_linux_systemd_exec_args(unit_text)?;
    let first = args.into_iter().next()?;
    if first.is_empty() {
        None
    } else {
        Some(PathBuf::from(first))
    }
}

/// Extracts the effective `--config-dir` targeted by a Linux `systemd --user` unit's active
/// `ExecStart=` directive, defaulting to [`default_config_dir()`] when `--config-dir` is omitted.
///
/// Returns `None` if the unit has no valid `ExecStart=` directive.
pub fn parse_linux_systemd_config_dir(unit_text: &str) -> Option<PathBuf> {
    let args = parse_linux_systemd_exec_args(unit_text)?;
    if args.first().is_none_or(|first| first.is_empty()) {
        return None;
    }
    Some(extract_config_dir_from_args(&args[1..]).unwrap_or_else(default_config_dir))
}

fn parse_linux_systemd_exec_args(unit_text: &str) -> Option<Vec<String>> {
    let has_sections = unit_text.lines().any(|line| {
        let t = line.trim();
        t.starts_with('[') && t.ends_with(']')
    });
    let mut in_service = !has_sections;
    let mut last_exec: Option<Vec<String>> = None;

    for line in unit_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_service = trimmed == "[Service]";
            continue;
        }
        if !in_service {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            if key.trim() == "ExecStart" {
                let value = value.trim();
                if value.is_empty() {
                    last_exec = None;
                } else {
                    last_exec = parse_systemd_args(value);
                }
            }
        }
    }

    last_exec
}

fn extract_config_dir_from_args(args: &[String]) -> Option<PathBuf> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--config-dir" {
            if let Some(val) = iter.next() {
                if !val.is_empty() {
                    return Some(PathBuf::from(val));
                }
            }
        } else if let Some(val) = arg.strip_prefix("--config-dir=") {
            if !val.is_empty() {
                return Some(PathBuf::from(val));
            }
        }
    }
    None
}

/// Renders an XDG autostart `.desktop` entry for `screenlink-hostd`.
pub fn render_linux_xdg_autostart_desktop(binary_path: &Path, config_dir: Option<&Path>) -> String {
    let bin = quote_xdg_exec_arg(&binary_path.to_string_lossy());
    let raw_exec = match config_dir {
        Some(dir) => {
            let quoted_dir = quote_xdg_exec_arg(&dir.to_string_lossy());
            format!("{bin} run --config-dir {quoted_dir}")
        }
        None => format!("{bin} run"),
    };
    let escaped_exec = escape_desktop_string(&raw_exec);

    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=ScreenLink Host Daemon\n\
Comment=ScreenLink background host daemon\n\
Exec={escaped_exec}\n\
Terminal=false\n\
X-GNOME-Autostart-enabled=true\n"
    )
}

/// Extracts the executable binary path from the `Exec=` entry of an XDG `.desktop` file.
pub fn parse_linux_xdg_exec_binary_path(desktop_text: &str) -> Option<PathBuf> {
    let has_sections = desktop_text.lines().any(|line| {
        let t = line.trim();
        t.starts_with('[') && t.ends_with(']')
    });
    let mut in_desktop_entry = !has_sections;

    for line in desktop_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_desktop_entry = trimmed == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            if key.trim() == "Exec" {
                let unescaped_line = unescape_desktop_string(value.trim());
                let arg0 = parse_xdg_exec_first_arg(&unescaped_line)?;
                let unescaped_pct = unescape_double_percent(&arg0);
                if unescaped_pct.is_empty() {
                    return None;
                }
                return Some(PathBuf::from(unescaped_pct));
            }
        }
    }

    None
}

/// Returns `true` when both registered and expected paths are known and point to different binaries.
///
/// Comparison is case-insensitive and separator-normalized on Windows, and exact (or canonicalized
/// when both paths exist on disk) on Unix.
pub fn detect_path_mismatch(registered: Option<&Path>, expected: Option<&Path>) -> bool {
    match (registered, expected) {
        (Some(reg), Some(exp)) => !paths_equal(reg, exp),
        _ => false,
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_unescape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        let semi = after_amp
            .find(';')
            .filter(|&idx| idx <= 16);

        if let Some(semi_idx) = semi {
            let entity = &after_amp[..semi_idx];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };

            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after_amp[semi_idx + 1..];
                continue;
            }
        }

        out.push('&');
        rest = after_amp;
    }

    out.push_str(rest);
    out
}

fn quote_windows_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;

    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                backslashes = 0;
                out.push('"');
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }

    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn quote_systemd_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_ascii_whitespace() || matches!(c, '"' | '\'' | '\\' | '$' | ';' | '#'));

    if !needs_quotes {
        return arg.replace('%', "%%");
    }

    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn parse_systemd_args(value: &str) -> Option<Vec<String>> {
    let mut s = value.trim_start();
    // Strip optional systemd ExecStart special prefixes (@, -, :, +, !) before the executable.
    while let Some(first) = s.chars().next() {
        if matches!(first, '@' | '-' | ':' | '+' | '!') {
            s = &s[first.len_utf8()..];
        } else {
            break;
        }
    }
    if s.is_empty() {
        return None;
    }

    let mut args = Vec::new();
    let mut chars = s.chars().peekable();
    while chars.peek().is_some() {
        while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }

        let mut raw = String::new();
        let mut quote: Option<char> = None;
        let mut escaped = false;

        for ch in chars.by_ref() {
            if escaped {
                match ch {
                    'n' => raw.push('\n'),
                    'r' => raw.push('\r'),
                    't' => raw.push('\t'),
                    other => raw.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if let Some(q) = quote {
                if ch == q {
                    quote = None;
                } else {
                    raw.push(ch);
                }
            } else if matches!(ch, '"' | '\'') {
                quote = Some(ch);
            } else if ch.is_ascii_whitespace() {
                break;
            } else {
                raw.push(ch);
            }
        }

        if quote.is_some() {
            return None;
        }
        if escaped {
            raw.push('\\');
        }
        args.push(unescape_double_dollar(&unescape_double_percent(&raw)));
    }

    if args.is_empty() || args[0].is_empty() {
        None
    } else {
        Some(args)
    }
}

fn quote_xdg_exec_arg(arg: &str) -> String {
    let pct_escaped = arg.replace('%', "%%");
    let needs_quotes = pct_escaped.is_empty()
        || pct_escaped.chars().any(|c| {
            matches!(
                c,
                ' ' | '\t'
                    | '\n'
                    | '\r'
                    | '"'
                    | '\''
                    | '\\'
                    | '>'
                    | '<'
                    | '~'
                    | '|'
                    | '&'
                    | ';'
                    | '$'
                    | '*'
                    | '?'
                    | '#'
                    | '('
                    | ')'
                    | '`'
            )
        });

    if !needs_quotes {
        return pct_escaped;
    }

    let mut out = String::with_capacity(pct_escaped.len() + 4);
    out.push('"');
    for ch in pct_escaped.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

fn escape_desktop_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_desktop_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_xdg_exec_first_arg(exec_line: &str) -> Option<String> {
    let s = exec_line.trim_start_matches([' ', '\t']);
    if s.is_empty() {
        return None;
    }

    let mut chars = s.chars();
    let first = chars.next()?;
    if first == '"' {
        let mut out = String::new();
        let mut escaped = false;
        let mut closed = false;
        for ch in chars {
            if escaped {
                if matches!(ch, '"' | '`' | '$' | '\\') {
                    out.push(ch);
                } else {
                    out.push('\\');
                    out.push(ch);
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                closed = true;
                break;
            } else {
                out.push(ch);
            }
        }
        if !closed {
            return None;
        }
        Some(out)
    } else {
        let mut out = String::new();
        let mut escaped = first == '\\';
        if !escaped {
            out.push(first);
        }
        for ch in chars {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if matches!(ch, ' ' | '\t') {
                break;
            } else {
                out.push(ch);
            }
        }
        if escaped {
            out.push('\\');
        }
        Some(out)
    }
}

fn unescape_double_percent(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' && chars.peek() == Some(&'%') {
            chars.next();
            out.push('%');
        } else {
            out.push(ch);
        }
    }
    out
}

fn unescape_double_dollar(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '$' && chars.peek() == Some(&'$') {
            chars.next();
            out.push('$');
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod unix_common {
    use std::ffi::OsString;
    use std::fs::{OpenOptions, Permissions};
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};

    use crate::HostIpcError;

    const MAX_TEMP_CREATE_ATTEMPTS: usize = 16;

    pub async fn run_command_output(
        program: &'static str,
        args: Vec<OsString>,
    ) -> Result<Output, HostIpcError> {
        tokio::task::spawn_blocking(move || {
            Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .output()
                .map_err(|err| {
                    HostIpcError::Service(format!("failed to execute `{program}`: {err}"))
                })
        })
        .await
        .map_err(|err| HostIpcError::Service(format!("command task failed: {err}")))?
    }

    pub async fn run_command_checked(
        program: &'static str,
        args: Vec<OsString>,
    ) -> Result<(), HostIpcError> {
        let args_display = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let output = run_command_output(program, args).await?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", output.status)
        };
        Err(HostIpcError::Service(format!(
            "`{program} {args_display}` failed: {detail}"
        )))
    }

    pub fn spawn_detached(
        binary: &Path,
        custom_config_dir: Option<&Path>,
    ) -> Result<(), HostIpcError> {
        let mut cmd = Command::new(binary);
        cmd.arg("run");
        if let Some(dir) = custom_config_dir {
            cmd.arg("--config-dir").arg(dir);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        cmd.spawn().map_err(|err| {
            HostIpcError::Service(format!(
                "failed to spawn host daemon {}: {err}",
                binary.display()
            ))
        })?;
        Ok(())
    }

    pub fn write_text_file_atomic(path: &Path, content: &str) -> Result<(), HostIpcError> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(dir) = parent {
            std::fs::create_dir_all(dir)?;
        }

        let base_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("service-file");
        let pid = std::process::id();

        let (mut tmp_file, tmp_path) = {
            let mut created = None;
            for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
                let suffix = hex::encode(rand::random::<[u8; 8]>());
                let tmp_name = format!(".{base_name}.{pid}.{suffix}.tmp");
                let candidate = match parent {
                    Some(dir) => dir.join(tmp_name),
                    None => PathBuf::from(tmp_name),
                };

                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o644)
                    .open(&candidate)
                {
                    Ok(file) => {
                        created = Some((file, candidate));
                        break;
                    }
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                    Err(err) => return Err(err.into()),
                }
            }
            created.ok_or_else(|| {
                HostIpcError::Io(std::io::Error::new(
                    ErrorKind::AlreadyExists,
                    "failed to allocate temporary service configuration file",
                ))
            })?
        };

        let write_res = (|| -> Result<(), HostIpcError> {
            tmp_file.set_permissions(Permissions::from_mode(0o644))?;
            tmp_file.write_all(content.as_bytes())?;
            tmp_file.sync_all()?;
            Ok(())
        })();

        drop(tmp_file);

        if let Err(err) = write_res {
            let _ = std::fs::remove_file(tmp_path);
            return Err(err);
        }

        if let Err(err) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(tmp_path);
            return Err(err.into());
        }

        if let Some(dir) = parent {
            if let Ok(dir_handle) = std::fs::File::open(dir) {
                let _ = dir_handle.sync_all();
            }
        }

        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::OsString;
    use std::io::ErrorKind;
    use std::path::PathBuf;

    use super::unix_common::{
        run_command_checked, run_command_output, spawn_detached, write_text_file_atomic,
    };
    use super::{
        parse_macos_plist_binary_path, parse_macos_plist_config_dir, paths_equal,
        render_macos_launch_agent_plist, ServiceManager, ServiceMechanism, ServiceStatus,
        MACOS_LAUNCH_AGENT_LABEL,
    };
    use crate::HostIpcError;

    fn home_dir() -> Result<PathBuf, HostIpcError> {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| HostIpcError::Service("HOME environment variable is not set".to_string()))
    }

    fn plist_path() -> Result<PathBuf, HostIpcError> {
        Ok(home_dir()?
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{MACOS_LAUNCH_AGENT_LABEL}.plist")))
    }

    fn log_path() -> Result<PathBuf, HostIpcError> {
        Ok(home_dir()?
            .join("Library")
            .join("Logs")
            .join("ScreenLink")
            .join("hostd.log"))
    }

    async fn gui_domain() -> Result<String, HostIpcError> {
        let output = run_command_output("/usr/bin/id", vec![OsString::from("-u")]).await?;
        if !output.status.success() {
            return Err(HostIpcError::Service(format!(
                "`/usr/bin/id -u` failed with status {}",
                output.status
            )));
        }
        let uid_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let uid: u32 = uid_str.parse().map_err(|err| {
            HostIpcError::Service(format!("unexpected uid output `{uid_str}`: {err}"))
        })?;
        Ok(format!("gui/{uid}"))
    }

    pub async fn inspect_autostart() -> (ServiceMechanism, bool, Option<PathBuf>) {
        let Ok(path) = plist_path() else {
            return (ServiceMechanism::MacOsLaunchAgent, false, None);
        };
        if !path.is_file() {
            return (ServiceMechanism::MacOsLaunchAgent, false, None);
        }
        let registered = std::fs::read_to_string(path)
            .ok()
            .as_deref()
            .and_then(parse_macos_plist_binary_path);
        (ServiceMechanism::MacOsLaunchAgent, true, registered)
    }

    pub async fn install(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        let bin = mgr.require_expected_binary()?;
        let plist = plist_path()?;
        let log = log_path()?;
        if let Some(log_parent) = log.parent() {
            std::fs::create_dir_all(log_parent)?;
        }

        let xml = render_macos_launch_agent_plist(bin, mgr.effective_custom_config_dir(), &log);
        write_text_file_atomic(&plist, &xml)?;

        let domain = gui_domain().await?;
        let target = format!("{domain}/{MACOS_LAUNCH_AGENT_LABEL}");

        let bootout_res = run_command_output(
            "launchctl",
            vec![OsString::from("bootout"), OsString::from(&target)],
        )
        .await;
        let had_loaded_job = matches!(bootout_res, Ok(out) if out.status.success());
        if mgr.probe_daemon().await.0 {
            let _ = mgr.stop_daemon_via_ipc().await;
        } else if !mgr.is_hostd_lock_released() {
            let _ = mgr.wait_for_daemon_stopped().await;
        }

        // `launchctl bootout` can finish unloading asynchronously on macOS; retry bootstrap
        // briefly if an existing job was just booted out.
        let max_bootstrap_attempts = if had_loaded_job { 4 } else { 1 };
        let mut last_bootstrap_err = None;
        for attempt in 0..max_bootstrap_attempts {
            match run_command_checked(
                "launchctl",
                vec![
                    OsString::from("bootstrap"),
                    OsString::from(&domain),
                    plist.clone().into_os_string(),
                ],
            )
            .await
            {
                Ok(()) => {
                    last_bootstrap_err = None;
                    break;
                }
                Err(err) => {
                    last_bootstrap_err = Some(err);
                    if attempt + 1 < max_bootstrap_attempts {
                        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    }
                }
            }
        }
        if let Some(err) = last_bootstrap_err {
            return Err(err);
        }

        run_command_checked(
            "launchctl",
            vec![
                OsString::from("kickstart"),
                OsString::from("-k"),
                OsString::from(target),
            ],
        )
        .await?;

        mgr.wait_for_daemon_ready().await?;
        Ok(mgr.status().await)
    }

    pub async fn uninstall(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        if let Ok(domain) = gui_domain().await {
            let target = format!("{domain}/{MACOS_LAUNCH_AGENT_LABEL}");
            let _ = run_command_output(
                "launchctl",
                vec![OsString::from("bootout"), OsString::from(target)],
            )
            .await;
        }

        let plist = plist_path()?;
        match std::fs::remove_file(plist) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        mgr.stop_daemon_via_ipc().await?;
        Ok(mgr.status().await)
    }

    pub async fn start(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        if mgr.wait_for_start_precondition().await? {
            return Ok(mgr.status().await);
        }

        let plist = plist_path()?;
        let plist_targets_mgr = std::fs::read_to_string(&plist)
            .ok()
            .as_deref()
            .and_then(parse_macos_plist_config_dir)
            .is_some_and(|dir| paths_equal(&dir, mgr.config_dir()));

        if plist_targets_mgr {
            let domain = gui_domain().await?;
            let target = format!("{domain}/{MACOS_LAUNCH_AGENT_LABEL}");
            let _ = run_command_output(
                "launchctl",
                vec![
                    OsString::from("bootstrap"),
                    OsString::from(domain),
                    plist.into_os_string(),
                ],
            )
            .await;
            run_command_checked(
                "launchctl",
                vec![
                    OsString::from("kickstart"),
                    OsString::from("-k"),
                    OsString::from(target),
                ],
            )
            .await?;
        } else {
            let bin = mgr.require_expected_binary()?;
            spawn_detached(bin, mgr.effective_custom_config_dir())?;
        }

        mgr.wait_for_daemon_ready().await?;
        Ok(mgr.status().await)
    }

    pub async fn stop(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        mgr.stop_daemon_via_ipc().await?;
        Ok(mgr.status().await)
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};

    use tracing::warn;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_EXPAND_SZ,
        REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
    };

    use super::{
        format_windows_run_command, parse_windows_run_binary_path, ServiceManager,
        ServiceMechanism, ServiceStatus, WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE_NAME,
    };
    use crate::HostIpcError;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const MAX_REG_QUERY_RETRIES: usize = 4;

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was opened by RegOpenKeyExW/RegCreateKeyExW and is closed once.
                unsafe {
                    RegCloseKey(self.0);
                }
            }
        }
    }

    pub(super) fn encode_wide_nul(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub(super) fn decode_wide_reg_sz(units: &[u16]) -> String {
        let len = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        String::from_utf16_lossy(&units[..len])
    }

    fn win32_reg_err(op: &str, code: u32) -> HostIpcError {
        let io_err = std::io::Error::from_raw_os_error(code as i32);
        HostIpcError::Service(format!("Windows Registry {op} failed (code {code}): {io_err}"))
    }

    fn read_windows_run_value() -> Result<Option<String>, HostIpcError> {
        let subkey_w = encode_wide_nul(WINDOWS_RUN_SUBKEY);
        let value_name_w = encode_wide_nul(WINDOWS_RUN_VALUE_NAME);
        let mut hkey: HKEY = null_mut();

        // SAFETY: `subkey_w` is NUL-terminated UTF-16 alive across the call; `hkey` receives handle.
        let open_status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            )
        };
        if open_status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if open_status != ERROR_SUCCESS {
            return Err(win32_reg_err("RegOpenKeyExW", open_status));
        }
        let key = RegKeyGuard(hkey);

        let mut value_type: REG_VALUE_TYPE = 0;
        let mut byte_len: u32 = 0;

        // SAFETY: `key.0` is a valid open HKEY and `value_name_w` is NUL-terminated UTF-16.
        let size_status = unsafe {
            RegQueryValueExW(
                key.0,
                value_name_w.as_ptr(),
                null(),
                &mut value_type,
                null_mut(),
                &mut byte_len,
            )
        };
        if size_status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if size_status != ERROR_SUCCESS && size_status != ERROR_MORE_DATA {
            return Err(win32_reg_err("RegQueryValueExW(size)", size_status));
        }
        if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
            return Err(HostIpcError::Service(format!(
                "unexpected Registry value type {value_type} for {WINDOWS_RUN_VALUE_NAME}"
            )));
        }
        if byte_len == 0 {
            return Ok(Some(String::new()));
        }

        for _ in 0..MAX_REG_QUERY_RETRIES {
            let u16_cap = (byte_len as usize).div_ceil(2);
            let mut buf = vec![0u16; u16_cap];
            let mut buf_bytes = u32::try_from(buf.len() * std::mem::size_of::<u16>())
                .map_err(|_| HostIpcError::Service("Registry value size overflow".to_string()))?;

            // SAFETY: `buf` has capacity `buf_bytes` bytes and remains alive across the call.
            let read_status = unsafe {
                RegQueryValueExW(
                    key.0,
                    value_name_w.as_ptr(),
                    null(),
                    &mut value_type,
                    buf.as_mut_ptr().cast::<u8>(),
                    &mut buf_bytes,
                )
            };
            if read_status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if read_status == ERROR_MORE_DATA {
                byte_len = buf_bytes;
                continue;
            }
            if read_status != ERROR_SUCCESS {
                return Err(win32_reg_err("RegQueryValueExW(read)", read_status));
            }
            if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
                return Err(HostIpcError::Service(format!(
                    "unexpected Registry value type {value_type} for {WINDOWS_RUN_VALUE_NAME}"
                )));
            }
            let valid_units = ((buf_bytes as usize) / 2).min(buf.len());
            return Ok(Some(decode_wide_reg_sz(&buf[..valid_units])));
        }

        Err(HostIpcError::Service(
            "Windows Registry value changed concurrently while reading".to_string(),
        ))
    }

    fn write_windows_run_value(command: &str) -> Result<(), HostIpcError> {
        let subkey_w = encode_wide_nul(WINDOWS_RUN_SUBKEY);
        let value_name_w = encode_wide_nul(WINDOWS_RUN_VALUE_NAME);
        let value_w = encode_wide_nul(command);
        let cb_data = u32::try_from(value_w.len() * std::mem::size_of::<u16>()).map_err(|_| {
            HostIpcError::Service("Windows Run command exceeds Registry size limit".to_string())
        })?;

        let mut hkey: HKEY = null_mut();
        // SAFETY: `subkey_w` is NUL-terminated UTF-16; optional pointer args are null.
        let create_status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                null(),
                &mut hkey,
                null_mut(),
            )
        };
        if create_status != ERROR_SUCCESS {
            return Err(win32_reg_err("RegCreateKeyExW", create_status));
        }
        let key = RegKeyGuard(hkey);

        // SAFETY: `key.0` is open for KEY_SET_VALUE; `value_name_w` and `value_w` are NUL-terminated
        // UTF-16 buffers with `cb_data` matching `value_w`'s exact byte length.
        let set_status = unsafe {
            RegSetValueExW(
                key.0,
                value_name_w.as_ptr(),
                0,
                REG_SZ,
                value_w.as_ptr().cast::<u8>(),
                cb_data,
            )
        };
        if set_status != ERROR_SUCCESS {
            return Err(win32_reg_err("RegSetValueExW", set_status));
        }
        Ok(())
    }

    fn delete_windows_run_value() -> Result<(), HostIpcError> {
        let subkey_w = encode_wide_nul(WINDOWS_RUN_SUBKEY);
        let value_name_w = encode_wide_nul(WINDOWS_RUN_VALUE_NAME);
        let mut hkey: HKEY = null_mut();

        // SAFETY: `subkey_w` is NUL-terminated UTF-16 alive across the call.
        let open_status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if open_status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if open_status != ERROR_SUCCESS {
            return Err(win32_reg_err("RegOpenKeyExW(delete)", open_status));
        }
        let key = RegKeyGuard(hkey);

        // SAFETY: `key.0` is open for KEY_SET_VALUE and `value_name_w` is NUL-terminated UTF-16.
        let del_status = unsafe { RegDeleteValueW(key.0, value_name_w.as_ptr()) };
        if del_status == ERROR_SUCCESS || del_status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(win32_reg_err("RegDeleteValueW", del_status))
        }
    }

    pub async fn inspect_autostart() -> (ServiceMechanism, bool, Option<PathBuf>) {
        match read_windows_run_value() {
            Ok(Some(cmd)) => {
                let registered = parse_windows_run_binary_path(&cmd);
                (ServiceMechanism::WindowsRegistryRun, true, registered)
            }
            Ok(None) => (ServiceMechanism::WindowsRegistryRun, false, None),
            Err(err) => {
                warn!(%err, "failed to read HKCU Run registry entry");
                (ServiceMechanism::WindowsRegistryRun, false, None)
            }
        }
    }

    pub async fn install(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        let bin = mgr.require_expected_binary()?;
        let command = format_windows_run_command(bin, mgr.effective_custom_config_dir());
        write_windows_run_value(&command)?;
        if mgr.probe_daemon().await.0 {
            stop(mgr).await?;
        }
        start(mgr).await
    }

    pub async fn uninstall(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        delete_windows_run_value()?;
        mgr.stop_daemon_via_ipc().await?;
        Ok(mgr.status().await)
    }

    /// Spawns `bin run [--config-dir <dir>]` detached with `bInheritHandles = FALSE` so the
    /// long-lived daemon never inherits the caller's redirected stdout/stderr pipes (which would
    /// otherwise cause `screenlink-hostd service start --json | ...` or `subprocess.run` to hang
    /// waiting for EOF) or any other inheritable parent handles.
    fn spawn_detached_no_inherit(
        bin: &Path,
        custom_config_dir: Option<&Path>,
    ) -> Result<(), HostIpcError> {
        let app_w: Vec<u16> = bin
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let command_line = format_windows_run_command(bin, custom_config_dir);
        let mut cmd_w = encode_wide_nul(&command_line);

        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

        // SAFETY: `app_w` is NUL-terminated UTF-16, `cmd_w` is a mutable NUL-terminated UTF-16
        // buffer as required by CreateProcessW, `bInheritHandles` is 0 (FALSE), and `startup` /
        // `proc_info` are valid structs alive for the duration of the call.
        let ok = unsafe {
            CreateProcessW(
                app_w.as_ptr(),
                cmd_w.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW | DETACHED_PROCESS,
                null(),
                null(),
                &startup,
                &mut proc_info,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(HostIpcError::Service(format!(
                "failed to spawn host daemon {}: {err}",
                bin.display()
            )));
        }

        // SAFETY: `CreateProcessW` succeeded and returned valid handles we own and close once.
        unsafe {
            if !proc_info.hThread.is_null() {
                CloseHandle(proc_info.hThread);
            }
            if !proc_info.hProcess.is_null() {
                CloseHandle(proc_info.hProcess);
            }
        }
        Ok(())
    }

    pub async fn start(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        if mgr.wait_for_start_precondition().await? {
            return Ok(mgr.status().await);
        }

        let bin = mgr.require_expected_binary()?;
        spawn_detached_no_inherit(bin, mgr.effective_custom_config_dir())?;

        mgr.wait_for_daemon_ready().await?;
        Ok(mgr.status().await)
    }

    pub async fn stop(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        mgr.stop_daemon_via_ipc().await?;
        Ok(mgr.status().await)
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux_orchestration {
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};

    use tracing::warn;

    use super::{
        parse_linux_systemd_config_dir, parse_linux_systemd_exec_start,
        parse_linux_xdg_exec_binary_path, paths_equal, render_linux_systemd_unit,
        render_linux_xdg_autostart_desktop, ServiceMechanism,
    };
    use crate::HostIpcError;

    pub(super) trait LinuxSystemdProbe {
        async fn is_systemd_user_available(&self) -> bool;
        async fn is_systemd_unit_enabled(&self) -> bool;
    }

    pub(super) trait LinuxServiceOps: LinuxSystemdProbe {
        fn write_text_file(&self, path: &Path, content: &str) -> Result<(), HostIpcError>;
        async fn systemd_daemon_reload(&self) -> Result<(), HostIpcError>;
        async fn systemd_daemon_reload_best_effort(&self);
        async fn systemd_enable_now(&self) -> Result<(), HostIpcError>;
        async fn systemd_disable_now_best_effort(&self);
        async fn systemd_start_unit(&self) -> Result<(), HostIpcError>;
        async fn systemd_stop_unit_best_effort(&self);
        async fn is_daemon_running(&self) -> bool;
        fn is_hostd_lock_released(&self) -> bool;
        async fn wait_for_start_precondition(&self) -> Result<bool, HostIpcError>;
        async fn wait_for_daemon_ready(&self) -> Result<(), HostIpcError>;
        async fn wait_for_daemon_stopped(&self) -> Result<(), HostIpcError>;
        async fn stop_daemon_via_ipc(&self) -> Result<(), HostIpcError>;
        fn spawn_detached(
            &self,
            bin: &Path,
            custom_config_dir: Option<&Path>,
        ) -> Result<(), HostIpcError>;
        fn spawn_detached_expected(
            &self,
            custom_config_dir: Option<&Path>,
        ) -> Result<(), HostIpcError>;
    }

    pub(super) fn systemd_unit_targets_config_dir(
        unit_path: Option<&Path>,
        target_config_dir: &Path,
    ) -> bool {
        unit_path
            .and_then(|path| std::fs::read_to_string(path).ok())
            .as_deref()
            .and_then(parse_linux_systemd_config_dir)
            .is_some_and(|dir| paths_equal(&dir, target_config_dir))
    }

    pub(super) async fn inspect_autostart<P: LinuxSystemdProbe>(
        probe: &P,
        unit_path: Option<&Path>,
        desktop_path: Option<&Path>,
    ) -> (ServiceMechanism, bool, Option<PathBuf>) {
        let systemd_available = probe.is_systemd_user_available().await;
        if systemd_available {
            if let Some(path) = unit_path {
                if path.is_file() && probe.is_systemd_unit_enabled().await {
                    let registered = std::fs::read_to_string(path)
                        .ok()
                        .as_deref()
                        .and_then(parse_linux_systemd_exec_start);
                    return (ServiceMechanism::LinuxSystemdUser, true, registered);
                }
            }
        }

        if let Some(path) = desktop_path {
            if path.is_file() {
                let registered = std::fs::read_to_string(path)
                    .ok()
                    .as_deref()
                    .and_then(parse_linux_xdg_exec_binary_path);
                return (ServiceMechanism::LinuxXdgAutostart, true, registered);
            }
        }

        let mechanism = if systemd_available {
            ServiceMechanism::LinuxSystemdUser
        } else {
            ServiceMechanism::LinuxXdgAutostart
        };
        (mechanism, false, None)
    }

    async fn stop_systemd_managed_daemon<O: LinuxServiceOps>(ops: &O) -> Result<(), HostIpcError> {
        ops.systemd_stop_unit_best_effort().await;
        if ops.is_daemon_running().await {
            ops.stop_daemon_via_ipc().await
        } else {
            ops.wait_for_daemon_stopped().await
        }
    }

    async fn try_install_systemd<O: LinuxServiceOps>(
        ops: &O,
        bin: &Path,
        custom_config_dir: Option<&Path>,
        unit_path: &Path,
    ) -> Result<(), HostIpcError> {
        let unit_text = render_linux_systemd_unit(bin, custom_config_dir);
        ops.write_text_file(unit_path, &unit_text)?;
        ops.systemd_daemon_reload().await?;

        if ops.is_daemon_running().await || !ops.is_hostd_lock_released() {
            stop_systemd_managed_daemon(ops).await?;
        }

        ops.systemd_enable_now().await?;
        ops.wait_for_daemon_ready().await?;
        Ok(())
    }

    async fn rollback_systemd_registration<O: LinuxServiceOps>(ops: &O, unit_path: &Path) {
        ops.systemd_disable_now_best_effort().await;
        match std::fs::remove_file(unit_path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                warn!(
                    %err,
                    path = %unit_path.display(),
                    "failed to remove partial systemd unit file during rollback"
                );
            }
        }
        ops.systemd_daemon_reload_best_effort().await;
    }

    async fn install_xdg_autostart<O: LinuxServiceOps>(
        ops: &O,
        bin: &Path,
        custom_config_dir: Option<&Path>,
        desktop_path: &Path,
    ) -> Result<(), HostIpcError> {
        let desktop_text = render_linux_xdg_autostart_desktop(bin, custom_config_dir);
        ops.write_text_file(desktop_path, &desktop_text)?;
        if ops.is_daemon_running().await || !ops.is_hostd_lock_released() {
            ops.stop_daemon_via_ipc().await?;
        }
        ops.spawn_detached(bin, custom_config_dir)?;
        ops.wait_for_daemon_ready().await?;
        Ok(())
    }

    pub(super) async fn install<O: LinuxServiceOps>(
        ops: &O,
        bin: &Path,
        custom_config_dir: Option<&Path>,
        unit_path: &Path,
        desktop_path: &Path,
    ) -> Result<ServiceMechanism, HostIpcError> {
        if ops.is_systemd_user_available().await {
            match try_install_systemd(ops, bin, custom_config_dir, unit_path).await {
                Ok(()) => {
                    match std::fs::remove_file(desktop_path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == ErrorKind::NotFound => {}
                        Err(err) => {
                            warn!(
                                %err,
                                path = %desktop_path.display(),
                                "failed to remove stale XDG autostart entry after systemd install"
                            );
                        }
                    }
                    return Ok(ServiceMechanism::LinuxSystemdUser);
                }
                Err(err) => {
                    warn!(
                        %err,
                        unit_path = %unit_path.display(),
                        "systemd --user service installation failed; rolling back and falling back to XDG Autostart"
                    );
                    rollback_systemd_registration(ops, unit_path).await;
                }
            }
        }

        install_xdg_autostart(ops, bin, custom_config_dir, desktop_path).await?;
        Ok(ServiceMechanism::LinuxXdgAutostart)
    }

    pub(super) async fn uninstall<O: LinuxServiceOps>(
        ops: &O,
        unit_path: Option<&Path>,
        desktop_path: Option<&Path>,
    ) -> Result<(), HostIpcError> {
        let systemd_available = ops.is_systemd_user_available().await;
        if systemd_available {
            ops.systemd_disable_now_best_effort().await;
        }

        if let Some(path) = unit_path {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }

        if systemd_available {
            ops.systemd_daemon_reload_best_effort().await;
        }

        if let Some(path) = desktop_path {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }

        ops.stop_daemon_via_ipc().await?;
        Ok(())
    }

    pub(super) async fn start<O: LinuxServiceOps>(
        ops: &O,
        unit_path: Option<&Path>,
        config_dir: &Path,
        custom_config_dir: Option<&Path>,
    ) -> Result<(), HostIpcError> {
        if ops.wait_for_start_precondition().await? {
            return Ok(());
        }

        let use_systemd = ops.is_systemd_user_available().await
            && systemd_unit_targets_config_dir(unit_path, config_dir);

        if use_systemd {
            ops.systemd_start_unit().await?;
        } else {
            ops.spawn_detached_expected(custom_config_dir)?;
        }

        ops.wait_for_daemon_ready().await?;
        Ok(())
    }

    pub(super) async fn stop<O: LinuxServiceOps>(
        ops: &O,
        unit_path: Option<&Path>,
        config_dir: &Path,
    ) -> Result<(), HostIpcError> {
        let use_systemd = ops.is_systemd_user_available().await
            && systemd_unit_targets_config_dir(unit_path, config_dir);

        if use_systemd {
            stop_systemd_managed_daemon(ops).await?;
        } else {
            ops.stop_daemon_via_ipc().await?;
        }

        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::linux_orchestration::{self, LinuxServiceOps, LinuxSystemdProbe};
    use super::unix_common::{
        run_command_checked, run_command_output, spawn_detached, write_text_file_atomic,
    };
    use super::{
        ServiceManager, ServiceMechanism, ServiceStatus, LINUX_SYSTEMD_UNIT_NAME,
        LINUX_XDG_DESKTOP_NAME,
    };
    use crate::HostIpcError;

    fn xdg_config_home() -> Result<PathBuf, HostIpcError> {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            let path = PathBuf::from(xdg);
            if !path.as_os_str().is_empty() && path.is_absolute() {
                return Ok(path);
            }
        }
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                HostIpcError::Service(
                    "neither XDG_CONFIG_HOME nor HOME environment variable is set".to_string(),
                )
            })?;
        Ok(home.join(".config"))
    }

    fn systemd_unit_path() -> Result<PathBuf, HostIpcError> {
        Ok(xdg_config_home()?
            .join("systemd")
            .join("user")
            .join(LINUX_SYSTEMD_UNIT_NAME))
    }

    fn xdg_desktop_path() -> Result<PathBuf, HostIpcError> {
        Ok(xdg_config_home()?
            .join("autostart")
            .join(LINUX_XDG_DESKTOP_NAME))
    }

    async fn is_systemd_user_available() -> bool {
        matches!(
            run_command_output(
                "systemctl",
                vec![OsString::from("--user"), OsString::from("show-environment")],
            )
            .await,
            Ok(out) if out.status.success()
        )
    }

    async fn is_systemd_unit_enabled() -> bool {
        matches!(
            run_command_output(
                "systemctl",
                vec![
                    OsString::from("--user"),
                    OsString::from("is-enabled"),
                    OsString::from(LINUX_SYSTEMD_UNIT_NAME),
                ],
            )
            .await,
            Ok(out) if out.status.success()
        )
    }

    struct LiveLinuxSystemdProbe;

    impl LinuxSystemdProbe for LiveLinuxSystemdProbe {
        async fn is_systemd_user_available(&self) -> bool {
            is_systemd_user_available().await
        }

        async fn is_systemd_unit_enabled(&self) -> bool {
            is_systemd_unit_enabled().await
        }
    }

    struct LiveLinuxServiceOps<'a> {
        mgr: &'a ServiceManager,
    }

    impl LinuxSystemdProbe for LiveLinuxServiceOps<'_> {
        async fn is_systemd_user_available(&self) -> bool {
            is_systemd_user_available().await
        }

        async fn is_systemd_unit_enabled(&self) -> bool {
            is_systemd_unit_enabled().await
        }
    }

    impl LinuxServiceOps for LiveLinuxServiceOps<'_> {
        fn write_text_file(&self, path: &Path, content: &str) -> Result<(), HostIpcError> {
            write_text_file_atomic(path, content)
        }

        async fn systemd_daemon_reload(&self) -> Result<(), HostIpcError> {
            run_command_checked(
                "systemctl",
                vec![OsString::from("--user"), OsString::from("daemon-reload")],
            )
            .await
        }

        async fn systemd_daemon_reload_best_effort(&self) {
            let _ = run_command_output(
                "systemctl",
                vec![OsString::from("--user"), OsString::from("daemon-reload")],
            )
            .await;
        }

        async fn systemd_enable_now(&self) -> Result<(), HostIpcError> {
            run_command_checked(
                "systemctl",
                vec![
                    OsString::from("--user"),
                    OsString::from("enable"),
                    OsString::from("--now"),
                    OsString::from(LINUX_SYSTEMD_UNIT_NAME),
                ],
            )
            .await
        }

        async fn systemd_disable_now_best_effort(&self) {
            let _ = run_command_output(
                "systemctl",
                vec![
                    OsString::from("--user"),
                    OsString::from("disable"),
                    OsString::from("--now"),
                    OsString::from(LINUX_SYSTEMD_UNIT_NAME),
                ],
            )
            .await;
        }

        async fn systemd_start_unit(&self) -> Result<(), HostIpcError> {
            run_command_checked(
                "systemctl",
                vec![
                    OsString::from("--user"),
                    OsString::from("start"),
                    OsString::from(LINUX_SYSTEMD_UNIT_NAME),
                ],
            )
            .await
        }

        async fn systemd_stop_unit_best_effort(&self) {
            let _ = run_command_output(
                "systemctl",
                vec![
                    OsString::from("--user"),
                    OsString::from("stop"),
                    OsString::from(LINUX_SYSTEMD_UNIT_NAME),
                ],
            )
            .await;
        }

        async fn is_daemon_running(&self) -> bool {
            self.mgr.probe_daemon().await.0
        }

        fn is_hostd_lock_released(&self) -> bool {
            self.mgr.is_hostd_lock_released()
        }

        async fn wait_for_start_precondition(&self) -> Result<bool, HostIpcError> {
            self.mgr.wait_for_start_precondition().await
        }

        async fn wait_for_daemon_ready(&self) -> Result<(), HostIpcError> {
            self.mgr.wait_for_daemon_ready().await?;
            Ok(())
        }

        async fn wait_for_daemon_stopped(&self) -> Result<(), HostIpcError> {
            self.mgr.wait_for_daemon_stopped().await
        }

        async fn stop_daemon_via_ipc(&self) -> Result<(), HostIpcError> {
            self.mgr.stop_daemon_via_ipc().await
        }

        fn spawn_detached(
            &self,
            bin: &Path,
            custom_config_dir: Option<&Path>,
        ) -> Result<(), HostIpcError> {
            spawn_detached(bin, custom_config_dir)
        }

        fn spawn_detached_expected(
            &self,
            custom_config_dir: Option<&Path>,
        ) -> Result<(), HostIpcError> {
            let bin = self.mgr.require_expected_binary()?;
            spawn_detached(bin, custom_config_dir)
        }
    }

    pub async fn inspect_autostart() -> (ServiceMechanism, bool, Option<PathBuf>) {
        let unit_path = systemd_unit_path().ok();
        let desktop_path = xdg_desktop_path().ok();
        linux_orchestration::inspect_autostart(
            &LiveLinuxSystemdProbe,
            unit_path.as_deref(),
            desktop_path.as_deref(),
        )
        .await
    }

    pub async fn install(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        let bin = mgr.require_expected_binary()?;
        let unit_path = systemd_unit_path()?;
        let desktop_path = xdg_desktop_path()?;
        let ops = LiveLinuxServiceOps { mgr };
        linux_orchestration::install(
            &ops,
            bin,
            mgr.effective_custom_config_dir(),
            &unit_path,
            &desktop_path,
        )
        .await?;
        Ok(mgr.status().await)
    }

    pub async fn uninstall(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        let unit_path = systemd_unit_path().ok();
        let desktop_path = xdg_desktop_path().ok();
        let ops = LiveLinuxServiceOps { mgr };
        linux_orchestration::uninstall(&ops, unit_path.as_deref(), desktop_path.as_deref()).await?;
        Ok(mgr.status().await)
    }

    pub async fn start(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        let unit_path = systemd_unit_path().ok();
        let ops = LiveLinuxServiceOps { mgr };
        linux_orchestration::start(
            &ops,
            unit_path.as_deref(),
            mgr.config_dir(),
            mgr.effective_custom_config_dir(),
        )
        .await?;
        Ok(mgr.status().await)
    }

    pub async fn stop(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        let unit_path = systemd_unit_path().ok();
        let ops = LiveLinuxServiceOps { mgr };
        linux_orchestration::stop(&ops, unit_path.as_deref(), mgr.config_dir()).await?;
        Ok(mgr.status().await)
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod platform {
    use std::path::PathBuf;

    use super::{ServiceManager, ServiceMechanism, ServiceStatus};
    use crate::HostIpcError;

    pub async fn inspect_autostart() -> (ServiceMechanism, bool, Option<PathBuf>) {
        (ServiceMechanism::LinuxXdgAutostart, false, None)
    }

    pub async fn install(_mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        Err(HostIpcError::Service(
            "service management is not supported on this platform".to_string(),
        ))
    }

    pub async fn uninstall(_mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        Err(HostIpcError::Service(
            "service management is not supported on this platform".to_string(),
        ))
    }

    pub async fn start(_mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        Err(HostIpcError::Service(
            "service management is not supported on this platform".to_string(),
        ))
    }

    pub async fn stop(mgr: &ServiceManager) -> Result<ServiceStatus, HostIpcError> {
        mgr.stop_daemon_via_ipc().await?;
        Ok(mgr.status().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_plist_includes_aqua_interactive_keepalive_and_escapes_xml() {
        let bin = Path::new("/Applications/ScreenLink & Co/Contents/MacOS/screenlink-hostd");
        let log = Path::new("/Users/tester/Library/Logs/ScreenLink & Co/hostd.log");

        let plist = render_macos_launch_agent_plist(bin, None, log);
        assert!(plist.contains("<string>com.screenlink.hostd</string>"));
        assert!(plist.contains("<string>Aqua</string>"));
        assert!(plist.contains("<string>Interactive</string>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        let exit_idx = plist.find("<key>SuccessfulExit</key>").unwrap();
        let after_exit = &plist[exit_idx + "<key>SuccessfulExit</key>".len()..];
        assert!(after_exit.trim_start().starts_with("<false/>"));
        assert!(plist.contains("ScreenLink &amp; Co"));
        assert!(!plist.contains("--config-dir"));
        assert_eq!(
            parse_macos_plist_binary_path(&plist),
            Some(bin.to_path_buf())
        );

        let custom_dir = Path::new("/Users/tester/Custom <Config> & Dir");
        let plist_custom = render_macos_launch_agent_plist(bin, Some(custom_dir), log);
        let run_idx = plist_custom.find("<string>run</string>").unwrap();
        let flag_idx = plist_custom.find("<string>--config-dir</string>").unwrap();
        let val_idx = plist_custom
            .find("<string>/Users/tester/Custom &lt;Config&gt; &amp; Dir</string>")
            .unwrap();
        assert!(run_idx < flag_idx);
        assert!(flag_idx < val_idx);
        assert_eq!(
            parse_macos_plist_binary_path(&plist_custom),
            Some(bin.to_path_buf())
        );
    }

    #[test]
    fn macos_plist_parser_handles_empty_array_and_double_escaped_entities() {
        let empty_array = r#"<dict>
            <key>ProgramArguments</key>
            <array/>
            <key>LimitLoadToSessionType</key>
            <string>Aqua</string>
        </dict>"#;
        assert_eq!(parse_macos_plist_binary_path(empty_array), None);

        let tricky_bin = Path::new("/Applications/A&lt;B 'C' \"D\"/screenlink-hostd");
        let plist = render_macos_launch_agent_plist(tricky_bin, None, Path::new("/tmp/hostd.log"));
        assert!(plist.contains("A&amp;lt;B &apos;C&apos; &quot;D&quot;"));
        assert_eq!(
            parse_macos_plist_binary_path(&plist),
            Some(tricky_bin.to_path_buf())
        );
    }

    #[test]
    fn windows_run_command_quotes_spaces_and_unicode_and_roundtrips() {
        let bin = Path::new(r"D:\Project\屏幕互联\target\release\screenlink-hostd.exe");

        let cmd_default = format_windows_run_command(bin, None);
        assert_eq!(
            cmd_default,
            r#""D:\Project\屏幕互联\target\release\screenlink-hostd.exe" run"#
        );
        assert_eq!(
            parse_windows_run_binary_path(&cmd_default),
            Some(bin.to_path_buf())
        );

        let custom_dir = Path::new(r"D:\Project\屏幕互联\My Config Dir\");
        let cmd_custom = format_windows_run_command(bin, Some(custom_dir));
        assert!(cmd_custom.contains("--config-dir"));
        assert!(cmd_custom.contains(r#""D:\Project\屏幕互联\My Config Dir\\""#));
        assert_eq!(
            parse_windows_run_binary_path(&cmd_custom),
            Some(bin.to_path_buf())
        );

        let spaced_bin = Path::new(r"C:\Program Files\ScreenLink\screenlink-hostd.exe");
        let cmd_spaced = format_windows_run_command(spaced_bin, None);
        assert_eq!(
            parse_windows_run_binary_path(&cmd_spaced),
            Some(spaced_bin.to_path_buf())
        );

        // Also supports unquoted paths and rejects empty/malformed commands.
        assert_eq!(
            parse_windows_run_binary_path(r"C:\ScreenLink\screenlink-hostd.exe run"),
            Some(PathBuf::from(r"C:\ScreenLink\screenlink-hostd.exe"))
        );
        assert_eq!(parse_windows_run_binary_path("   "), None);
        assert_eq!(parse_windows_run_binary_path(r#""C:\unclosed.exe"#), None);
    }

    #[test]
    fn linux_systemd_unit_passes_graphical_env_and_roundtrips() {
        let bin = Path::new("/opt/ScreenLink Host/100% Real/screenlink-hostd");
        let unit = render_linux_systemd_unit(bin, None);

        assert!(unit.contains("After=graphical-session.target"));
        assert!(unit.contains(
            "PassEnvironment=DISPLAY XAUTHORITY XDG_SESSION_TYPE WAYLAND_DISPLAY XDG_RUNTIME_DIR"
        ));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("RestartSec=2"));
        assert!(unit.contains("WantedBy=graphical-session.target default.target"));
        assert!(!unit.contains("--config-dir"));
        assert_eq!(
            parse_linux_systemd_exec_start(&unit),
            Some(bin.to_path_buf())
        );

        let custom_dir = Path::new("/home/tester/my config/100%");
        let unit_custom = render_linux_systemd_unit(bin, Some(custom_dir));
        assert!(unit_custom.contains("--config-dir"));
        assert!(unit_custom.contains("100%%"));
        assert_eq!(
            parse_linux_systemd_exec_start(&unit_custom),
            Some(bin.to_path_buf())
        );

        // Dollar signs must be escaped as `$$` in ExecStart so systemd does not perform
        // environment variable expansion, and must round-trip cleanly back to `$`.
        let dollar_bin = Path::new("/opt/ScreenLink $HOST/100% $$/screenlink-hostd");
        let dollar_dir = Path::new("/home/tester/$USER config/100%");
        let dollar_unit = render_linux_systemd_unit(dollar_bin, Some(dollar_dir));
        assert!(dollar_unit.contains("$$HOST"));
        assert!(dollar_unit.contains("$$$$"));
        assert!(dollar_unit.contains("$$USER"));
        assert_eq!(
            parse_linux_systemd_exec_start(&dollar_unit),
            Some(dollar_bin.to_path_buf())
        );
        assert_eq!(
            parse_linux_systemd_config_dir(&dollar_unit),
            Some(dollar_dir.to_path_buf())
        );

        // Simple path without spaces stays clean and unquoted while still round-tripping.
        let simple_bin = Path::new("/usr/local/bin/screenlink-hostd");
        let simple_unit = render_linux_systemd_unit(simple_bin, None);
        assert!(simple_unit.contains("ExecStart=/usr/local/bin/screenlink-hostd run\n"));
        assert_eq!(
            parse_linux_systemd_exec_start(&simple_unit),
            Some(simple_bin.to_path_buf())
        );

        // Handles systemd reset + prefix markers.
        let prefixed = "[Service]\nExecStart=/old/bin\nExecStart=\nExecStart=-/new/bin run\n";
        assert_eq!(
            parse_linux_systemd_exec_start(prefixed),
            Some(PathBuf::from("/new/bin"))
        );
    }

    #[test]
    fn linux_xdg_autostart_desktop_roundtrips() {
        let bin = Path::new("/opt/ScreenLink & Co/100% Host/screenlink-hostd");
        let desktop = render_linux_xdg_autostart_desktop(bin, None);

        assert!(desktop.contains("Type=Application"));
        assert!(desktop.contains("X-GNOME-Autostart-enabled=true"));
        assert!(desktop.contains("Terminal=false"));
        assert!(!desktop.contains("--config-dir"));
        assert_eq!(
            parse_linux_xdg_exec_binary_path(&desktop),
            Some(bin.to_path_buf())
        );

        let custom_dir = Path::new("/home/tester/My Config/ScreenLink");
        let desktop_custom = render_linux_xdg_autostart_desktop(bin, Some(custom_dir));
        assert!(desktop_custom.contains("--config-dir"));
        assert_eq!(
            parse_linux_xdg_exec_binary_path(&desktop_custom),
            Some(bin.to_path_buf())
        );

        // Special characters requiring both Exec-level and Desktop-string escaping.
        let tricky = Path::new(r#"/opt/A "B" $C `D` \E 100%/screenlink-hostd"#);
        let desktop_tricky = render_linux_xdg_autostart_desktop(tricky, None);
        assert_eq!(
            parse_linux_xdg_exec_binary_path(&desktop_tricky),
            Some(tricky.to_path_buf())
        );
    }

    #[test]
    fn path_mismatch_detected_when_registered_binary_differs() {
        let path_a = Path::new("/Applications/ScreenLink.app/Contents/MacOS/screenlink-hostd");
        let path_b =
            Path::new("/Users/tester/Downloads/ScreenLink.app/Contents/MacOS/screenlink-hostd");

        assert!(!detect_path_mismatch(Some(path_a), Some(path_a)));
        assert!(detect_path_mismatch(Some(path_a), Some(path_b)));
        assert!(!detect_path_mismatch(None, Some(path_a)));
        assert!(!detect_path_mismatch(Some(path_a), None));
        assert!(!detect_path_mismatch(None, None));

        #[cfg(windows)]
        {
            let win_upper = Path::new(r"D:\Project\屏幕互联\Target\Release\ScreenLink-Hostd.exe");
            let win_lower = Path::new(r"d:\project\屏幕互联\target\release\screenlink-hostd.exe");
            let win_slash = Path::new("d:/project/屏幕互联/target/release/screenlink-hostd.exe");
            let win_verbatim =
                Path::new(r"\\?\D:\Project\屏幕互联\target\release\screenlink-hostd.exe");
            let win_other = Path::new(r"C:\Other\screenlink-hostd.exe");
            assert!(!detect_path_mismatch(Some(win_upper), Some(win_lower)));
            assert!(!detect_path_mismatch(Some(win_upper), Some(win_slash)));
            assert!(!detect_path_mismatch(Some(win_upper), Some(win_verbatim)));
            assert!(detect_path_mismatch(Some(win_upper), Some(win_other)));
        }

        let default_mgr = ServiceManager::new(default_config_dir(), None);
        assert_eq!(default_mgr.effective_custom_config_dir(), None);
    }

    #[test]
    fn service_manager_absolutizes_relative_config_dir_for_autostart_entries() {
        let relative = PathBuf::from("relative-screenlink-cfg");
        let expected_abs = absolutize_config_dir(&relative);
        assert!(expected_abs.is_absolute());

        let mgr = ServiceManager::new(relative, None);
        assert!(mgr.config_dir().is_absolute());
        assert_eq!(mgr.config_dir(), expected_abs.as_path());

        let custom_dir = mgr
            .effective_custom_config_dir()
            .expect("relative custom config dir must differ from default_config_dir");
        assert!(custom_dir.is_absolute());
        assert_eq!(custom_dir, expected_abs.as_path());

        // LaunchAgent plist embeds the absolutized --config-dir.
        let mac_bin = Path::new("/Applications/ScreenLink/screenlink-hostd");
        let mac_log = Path::new("/tmp/hostd.log");
        let plist = render_macos_launch_agent_plist(mac_bin, Some(custom_dir), mac_log);
        let parsed_mac_dir =
            parse_macos_plist_config_dir(&plist).expect("parse LaunchAgent --config-dir");
        assert!(parsed_mac_dir.is_absolute());
        assert_eq!(parsed_mac_dir, expected_abs);

        // Linux systemd unit embeds the absolutized --config-dir.
        let linux_bin = Path::new("/usr/local/bin/screenlink-hostd");
        let unit = render_linux_systemd_unit(linux_bin, Some(custom_dir));
        let parsed_linux_dir =
            parse_linux_systemd_config_dir(&unit).expect("parse systemd --config-dir");
        assert!(parsed_linux_dir.is_absolute());
        assert_eq!(parsed_linux_dir, expected_abs);

        // Linux XDG .desktop entry embeds the absolutized --config-dir.
        let desktop = render_linux_xdg_autostart_desktop(linux_bin, Some(custom_dir));
        let expected_xdg_arg = escape_desktop_string(&format!(
            "--config-dir {}",
            quote_xdg_exec_arg(&custom_dir.to_string_lossy())
        ));
        assert!(
            desktop.contains(&expected_xdg_arg),
            "XDG desktop entry must embed absolute --config-dir: {desktop}"
        );

        // Windows HKCU\...\Run entry embeds the absolutized --config-dir.
        let win_bin = Path::new(r"C:\Program Files\ScreenLink\screenlink-hostd.exe");
        let run_cmd = format_windows_run_command(win_bin, Some(custom_dir));
        let expected_win_arg = format!(
            "--config-dir {}",
            quote_windows_arg(&custom_dir.to_string_lossy())
        );
        assert!(
            run_cmd.contains(&expected_win_arg),
            "Windows Run command must embed absolute --config-dir: {run_cmd}"
        );
    }

    #[tokio::test]
    async fn service_manager_status_checked_distinguishes_stopped_from_probe_errors() {
        use std::net::{IpAddr, Ipv4Addr};
        use std::sync::Arc;

        use sl_capture::{MockCapturer, MockCursorCapturer};
        use sl_clipboard::MockClipboard;
        use sl_core::{AppPreferences, HostDaemonRuntime, HostRuntimeHooks, SystemClock};
        use sl_input::MockInjector;
        use sl_protocol::{DeviceId, DisplayInfo, OsKind, PermissionReport};

        use crate::protocol::{
            write_ipc_metadata_atomic, IpcEndpoint, IpcMetadata, IPC_PROTOCOL_VERSION,
        };
        use crate::HostIpcServer;

        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = ServiceManager::new(dir.path().to_path_buf(), None);

        // 1. Truly stopped (no IPC metadata, no held lock) -> Ok(daemon_running == false).
        let stopped = mgr
            .status_checked()
            .await
            .expect("stopped daemon should return Ok");
        assert!(!stopped.daemon_running);
        assert_eq!(stopped.daemon_pid, None);

        // 2. Held hostd.lock while IPC is absent -> Err(HostIpcError::Service(_)).
        let lock = crate::paths::acquire_hostd_lock(dir.path()).expect("acquire hostd.lock");
        let err = mgr
            .status_checked()
            .await
            .expect_err("held lock without IPC must fail status_checked");
        assert!(
            matches!(err, HostIpcError::Service(ref msg) if msg.contains("host daemon lock is held")),
            "expected Service error for held lock without IPC, got {err:?}"
        );
        // Best-effort status() remains non-failing for GUI callers.
        let best_effort = mgr.status().await;
        assert!(!best_effort.daemon_running);
        assert_eq!(best_effort.daemon_pid, None);
        drop(lock);

        // 3. Wrong protocol_version in hostd-ipc.json -> Err(HostIpcError::ProtocolMismatch).
        let wrong_proto_meta = IpcMetadata {
            protocol_version: IPC_PROTOCOL_VERSION + 99,
            pid: std::process::id(),
            started_at_unix_ms: 1,
            endpoint: IpcEndpoint::Tcp("127.0.0.1:1".to_string()),
            auth_token: "a".repeat(64),
            device_id: DeviceId::from_bytes([0x11; 32]),
            binary_version: "0.1.0".to_string(),
        };
        write_ipc_metadata_atomic(&ipc_metadata_path(dir.path()), &wrong_proto_meta)
            .expect("write mismatched protocol metadata");
        let err = mgr
            .status_checked()
            .await
            .expect_err("wrong protocol version must fail status_checked");
        assert!(
            matches!(
                err,
                HostIpcError::ProtocolMismatch { expected, actual }
                    if expected == IPC_PROTOCOL_VERSION && actual == IPC_PROTOCOL_VERSION + 99
            ),
            "expected ProtocolMismatch, got {err:?}"
        );
        assert!(!mgr.status().await.daemon_running);
        let _ = std::fs::remove_file(ipc_metadata_path(dir.path()));

        // 4. Live HostIpcServer -> Ok(daemon_running == true), then wrong token -> Err(AuthFailed).
        let prefs = AppPreferences::for_test(dir.path());
        let (runtime, ev_rx) = HostDaemonRuntime::start_with_hooks(
            dir.path().to_path_buf(),
            prefs,
            HostRuntimeHooks {
                os_kind: OsKind::current(),
                bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                enable_discovery: false,
                shared_link_rate_limit_bps: None,
                clock: Arc::new(SystemClock::new()),
                permission_checker: Arc::new(|| PermissionReport {
                    screen_recording_granted: true,
                    accessibility_granted: true,
                    wayland_host_blocked: false,
                    guidance: None,
                }),
                host_backend_factory: Arc::new(|| {
                    Ok((
                        Box::new(MockCapturer::new(vec![DisplayInfo {
                            id: 0,
                            name: "Primary".to_string(),
                            width_px: 256,
                            height_px: 192,
                            logical_width: 256,
                            logical_height: 192,
                            scale_factor: 1.0,
                            x: 0,
                            y: 0,
                            is_primary: true,
                            refresh_hz: Some(60),
                        }])),
                        Box::new(MockCursorCapturer::new()),
                        Box::new(MockInjector::new()),
                        Box::new(MockClipboard::new()),
                    ))
                }),
            },
        )
        .await
        .expect("start HostDaemonRuntime");
        let runtime = Arc::new(runtime);

        let (server, _shutdown_rx) =
            HostIpcServer::start(dir.path().to_path_buf(), Arc::clone(&runtime), ev_rx, None)
                .await
                .expect("start HostIpcServer");

        let running = mgr
            .status_checked()
            .await
            .expect("live daemon should return Ok");
        assert!(running.daemon_running);
        assert_eq!(running.daemon_pid, Some(std::process::id()));

        let original_meta = server.metadata().clone();
        let mut wrong_token_meta = original_meta.clone();
        wrong_token_meta.auth_token = "0".repeat(original_meta.auth_token.len());
        write_ipc_metadata_atomic(&ipc_metadata_path(dir.path()), &wrong_token_meta)
            .expect("write wrong token metadata");

        let err = mgr
            .status_checked()
            .await
            .expect_err("wrong auth token must fail status_checked");
        assert!(
            matches!(err, HostIpcError::AuthFailed(_)),
            "expected AuthFailed, got {err:?}"
        );
        assert!(!mgr.status().await.daemon_running);

        // Restore metadata so shutdown cleans up metadata and socket cleanly.
        write_ipc_metadata_atomic(&ipc_metadata_path(dir.path()), &original_meta)
            .expect("restore original metadata");
        server.shutdown().await;
        runtime.shutdown().await;

        // 5. Held hostd.lock with stale unreachable endpoint -> Err(HostIpcError::Service(_)).
        #[cfg(unix)]
        struct UnixPathCleanup(PathBuf);
        #[cfg(unix)]
        impl Drop for UnixPathCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
                if let Some(parent) = self
                    .0
                    .parent()
                    .filter(|p| p.to_string_lossy().starts_with("/tmp/sl-"))
                {
                    let _ = std::fs::remove_dir_all(parent);
                }
            }
        }

        #[cfg(unix)]
        let (stale_endpoint, _stale_sock_cleanup) = {
            let sock_path = crate::paths::resolve_unix_socket_path(dir.path()).expect("sock path");
            let listener =
                std::os::unix::net::UnixListener::bind(&sock_path).expect("bind dead uds");
            drop(listener);
            (IpcEndpoint::Unix(sock_path.clone()), UnixPathCleanup(sock_path))
        };
        #[cfg(not(unix))]
        let stale_endpoint = IpcEndpoint::Tcp("127.0.0.1:0".to_string());

        let stale_meta = IpcMetadata {
            protocol_version: IPC_PROTOCOL_VERSION,
            pid: 999_999,
            started_at_unix_ms: 1,
            endpoint: stale_endpoint,
            auth_token: "b".repeat(64),
            device_id: DeviceId::from_bytes([0x22; 32]),
            binary_version: "0.1.0".to_string(),
        };
        write_ipc_metadata_atomic(&ipc_metadata_path(dir.path()), &stale_meta)
            .expect("write stale metadata");

        let lock = crate::paths::acquire_hostd_lock(dir.path()).expect("acquire hostd.lock");
        let err = mgr
            .status_checked()
            .await
            .expect_err("held lock with unreachable IPC must fail status_checked");
        assert!(
            matches!(err, HostIpcError::Service(ref msg) if msg.contains("host daemon lock is held")),
            "expected Service error for held lock with unreachable IPC, got {err:?}"
        );
        drop(lock);

        // Once the lock is released, stale unreachable metadata is treated as stopped.
        let after_unlock = mgr
            .status_checked()
            .await
            .expect("stale metadata without held lock should report stopped");
        assert!(!after_unlock.daemon_running);
        assert_eq!(after_unlock.daemon_pid, None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_utf16_registry_codec_roundtrips_unicode_and_strips_nul() {
        let sample = r#""D:\Project\屏幕互联\target\release\screenlink-hostd.exe" run"#;
        let encoded = platform::encode_wide_nul(sample);
        assert_eq!(encoded.last(), Some(&0u16));
        assert_eq!(platform::decode_wide_reg_sz(&encoded), sample);

        // Handles missing trailing NUL and extra padding after the first NUL.
        let without_nul = &encoded[..encoded.len() - 1];
        assert_eq!(platform::decode_wide_reg_sz(without_nul), sample);
        let mut with_extra = encoded.clone();
        with_extra.extend_from_slice(&[b'X' as u16, 0]);
        assert_eq!(platform::decode_wide_reg_sz(&with_extra), sample);
    }

    #[tokio::test]
    async fn service_manager_probes_and_gracefully_stops_live_ipc_server() {
        use std::net::{IpAddr, Ipv4Addr};
        use std::sync::Arc;

        use sl_capture::{MockCapturer, MockCursorCapturer};
        use sl_clipboard::MockClipboard;
        use sl_core::{AppPreferences, HostDaemonRuntime, HostRuntimeHooks, SystemClock};
        use sl_input::MockInjector;
        use sl_protocol::{DisplayInfo, OsKind, PermissionReport};

        use crate::HostIpcServer;

        let dir = tempfile::tempdir().expect("tempdir");
        let expected_bin = dir.path().join("screenlink-hostd");
        let mgr = ServiceManager::new(dir.path().to_path_buf(), Some(expected_bin.clone()));
        assert_eq!(mgr.config_dir(), dir.path());
        assert_eq!(mgr.expected_binary_path(), Some(expected_bin.as_path()));
        assert_eq!(mgr.effective_custom_config_dir(), Some(dir.path()));

        // Initially no daemon is running for this isolated config dir.
        let before = mgr.status().await;
        assert!(!before.daemon_running);
        assert_eq!(before.daemon_pid, None);

        // Start a real in-process HostIpcServer in the isolated tempdir.
        let prefs = AppPreferences::for_test(dir.path());
        let (runtime, ev_rx) = HostDaemonRuntime::start_with_hooks(
            dir.path().to_path_buf(),
            prefs,
            HostRuntimeHooks {
                os_kind: OsKind::current(),
                bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                enable_discovery: false,
                shared_link_rate_limit_bps: None,
                clock: Arc::new(SystemClock::new()),
                permission_checker: Arc::new(|| PermissionReport {
                    screen_recording_granted: true,
                    accessibility_granted: true,
                    wayland_host_blocked: false,
                    guidance: None,
                }),
                host_backend_factory: Arc::new(|| {
                    Ok((
                        Box::new(MockCapturer::new(vec![DisplayInfo {
                            id: 0,
                            name: "Primary".to_string(),
                            width_px: 256,
                            height_px: 192,
                            logical_width: 256,
                            logical_height: 192,
                            scale_factor: 1.0,
                            x: 0,
                            y: 0,
                            is_primary: true,
                            refresh_hz: Some(60),
                        }])),
                        Box::new(MockCursorCapturer::new()),
                        Box::new(MockInjector::new()),
                        Box::new(MockClipboard::new()),
                    ))
                }),
            },
        )
        .await
        .expect("start HostDaemonRuntime");
        let runtime = Arc::new(runtime);

        let (server, mut shutdown_rx) =
            HostIpcServer::start(dir.path().to_path_buf(), Arc::clone(&runtime), ev_rx, None)
                .await
                .expect("start HostIpcServer");

        let server_task = tokio::spawn(async move {
            let _ = shutdown_rx.changed().await;
            runtime.shutdown().await;
            server.shutdown().await;
        });

        let running = mgr.status().await;
        assert!(running.daemon_running);
        assert_eq!(running.daemon_pid, Some(std::process::id()));

        // Stop via ServiceManager -> sends IpcRequest::ShutdownDaemon and waits for shutdown.
        let after_stop = mgr.stop().await.expect("graceful stop should succeed");
        assert!(!after_stop.daemon_running);
        assert_eq!(after_stop.daemon_pid, None);

        server_task.await.expect("server shutdown task");
    }

    #[tokio::test]
    async fn service_manager_start_errors_clearly_when_binary_missing() {
        let dir = tempfile::tempdir().expect("tempdir");

        let mgr_none = ServiceManager::new(dir.path().to_path_buf(), None);
        let err = mgr_none
            .start()
            .await
            .expect_err("start without binary must error");
        assert!(matches!(err, HostIpcError::Service(_)));

        let missing = dir.path().join("does-not-exist-hostd");
        let mgr_missing = ServiceManager::new(dir.path().to_path_buf(), Some(missing));
        let err = mgr_missing
            .start()
            .await
            .expect_err("start with missing binary must error");
        assert!(matches!(err, HostIpcError::Service(_)));
    }

    #[test]
    fn macos_plist_and_linux_systemd_parse_default_and_custom_config_dir() {
        let mac_bin = Path::new("/Applications/ScreenLink & Co/Contents/MacOS/screenlink-hostd");
        let mac_log = Path::new("/Users/tester/Library/Logs/ScreenLink/hostd.log");
        let mac_custom = Path::new("/Users/tester/Custom <Config> & Dir");

        let plist_default = render_macos_launch_agent_plist(mac_bin, None, mac_log);
        assert_eq!(
            parse_macos_plist_config_dir(&plist_default),
            Some(default_config_dir())
        );

        let plist_custom = render_macos_launch_agent_plist(mac_bin, Some(mac_custom), mac_log);
        assert_eq!(
            parse_macos_plist_config_dir(&plist_custom),
            Some(mac_custom.to_path_buf())
        );

        let plist_empty = "<dict><key>ProgramArguments</key><array/></dict>";
        assert_eq!(parse_macos_plist_config_dir(plist_empty), None);

        let linux_bin = Path::new("/opt/ScreenLink Host/screenlink-hostd");
        let linux_custom = Path::new("/home/tester/my config/100% dir");

        let unit_default = render_linux_systemd_unit(linux_bin, None);
        assert_eq!(
            parse_linux_systemd_config_dir(&unit_default),
            Some(default_config_dir())
        );

        let unit_custom = render_linux_systemd_unit(linux_bin, Some(linux_custom));
        assert_eq!(
            parse_linux_systemd_config_dir(&unit_custom),
            Some(linux_custom.to_path_buf())
        );

        let unit_equals_form =
            "[Service]\nExecStart=-/usr/bin/screenlink-hostd run --config-dir=\"/tmp/a b/100%%\"\n";
        assert_eq!(
            parse_linux_systemd_config_dir(unit_equals_form),
            Some(PathBuf::from("/tmp/a b/100%"))
        );

        assert_eq!(parse_linux_systemd_config_dir("[Service]\nExecStart=\n"), None);
    }

    #[tokio::test]
    async fn stop_daemon_via_ipc_handles_mid_handshake_disconnect_as_teardown() {
        use sl_protocol::DeviceId;

        use crate::protocol::{
            write_ipc_metadata_atomic, IpcEndpoint, IpcMetadata, IPC_PROTOCOL_VERSION,
        };

        let dir = tempfile::tempdir().expect("tempdir");

        #[cfg(unix)]
        let (endpoint, accept_task) = {
            let sock_path = crate::paths::resolve_unix_socket_path(dir.path()).expect("sock path");
            let listener = tokio::net::UnixListener::bind(&sock_path).expect("bind unix");
            let sock_cleanup = sock_path.clone();
            let task = tokio::spawn(async move {
                if let Ok((stream, _)) = listener.accept().await {
                    drop(stream);
                }
                drop(listener);
                let _ = std::fs::remove_file(sock_cleanup);
            });
            (IpcEndpoint::Unix(sock_path), task)
        };

        #[cfg(not(unix))]
        let (endpoint, accept_task) = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind tcp");
            let addr = listener.local_addr().expect("local_addr");
            let task = tokio::spawn(async move {
                if let Ok((stream, _)) = listener.accept().await {
                    drop(stream);
                }
                drop(listener);
            });
            (IpcEndpoint::Tcp(addr.to_string()), task)
        };

        let meta = IpcMetadata {
            protocol_version: IPC_PROTOCOL_VERSION,
            pid: std::process::id(),
            started_at_unix_ms: 1,
            endpoint,
            auth_token: "test-token".to_string(),
            device_id: DeviceId::from_bytes([0xAA; 32]),
            binary_version: "0.1.0".to_string(),
        };
        write_ipc_metadata_atomic(&ipc_metadata_path(dir.path()), &meta).expect("write meta");

        let mgr = ServiceManager::new(dir.path().to_path_buf(), None);
        let status = mgr
            .stop()
            .await
            .expect("mid-handshake disconnect during teardown should resolve cleanly");
        assert!(!status.daemon_running);
        assert_eq!(status.daemon_pid, None);

        accept_task.await.expect("accept task");
    }

    #[tokio::test]
    async fn wait_for_daemon_stopped_waits_for_hostd_lock_after_ipc_metadata_removed() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // 1. Fresh dir with no hostd-ipc.json and no hostd.lock returns immediately.
        let empty_dir = tempfile::tempdir().expect("tempdir");
        let empty_mgr = ServiceManager::new(empty_dir.path().to_path_buf(), None);
        empty_mgr
            .wait_for_daemon_stopped()
            .await
            .expect("missing lock file should be treated as stopped");

        // 2. When hostd-ipc.json is already gone but hostd.lock is still held,
        //    wait_for_daemon_stopped MUST block until the lock is released.
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = crate::paths::acquire_hostd_lock(dir.path()).expect("acquire hostd.lock");
        assert!(!ipc_metadata_path(dir.path()).exists());
        assert!(hostd_lock_path(dir.path()).exists());

        let mgr = ServiceManager::new(dir.path().to_path_buf(), None);
        assert!(!mgr.probe_daemon().await.0);
        assert!(!mgr.is_hostd_lock_released());

        let lock_released = Arc::new(AtomicBool::new(false));
        let lock_released_task = Arc::clone(&lock_released);
        let release_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(220)).await;
            lock_released_task.store(true, Ordering::SeqCst);
            drop(lock);
        });

        let started = tokio::time::Instant::now();
        mgr.wait_for_daemon_stopped()
            .await
            .expect("wait_for_daemon_stopped should return once hostd.lock is dropped");
        let elapsed = started.elapsed();

        release_handle.await.expect("lock release task");
        assert!(
            lock_released.load(Ordering::SeqCst),
            "wait_for_daemon_stopped returned before hostd.lock was released"
        );
        assert!(
            elapsed >= Duration::from_millis(180),
            "expected wait_for_daemon_stopped to wait for lock release, elapsed={elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "wait_for_daemon_stopped should return promptly after lock release, elapsed={elapsed:?}"
        );

        // 3. Subsequent wait while hostd.lock exists on disk (unlocked) returns immediately.
        let quick_start = tokio::time::Instant::now();
        mgr.wait_for_daemon_stopped()
            .await
            .expect("unlocked hostd.lock should return immediately");
        assert!(quick_start.elapsed() < Duration::from_millis(500));
    }

    struct MockLinuxServiceOps {
        systemd_available: bool,
        systemd_unit_enabled: std::sync::atomic::AtomicBool,
        fail_daemon_reload: bool,
        fail_enable_now: bool,
        fail_systemd_ready: std::sync::atomic::AtomicBool,
        daemon_running: std::sync::atomic::AtomicBool,
        lock_released: std::sync::atomic::AtomicBool,
        expected_binary: Option<PathBuf>,
        events: std::sync::Mutex<Vec<String>>,
        spawned: std::sync::Mutex<Vec<(PathBuf, Option<PathBuf>)>>,
    }

    impl MockLinuxServiceOps {
        fn new(systemd_available: bool) -> Self {
            Self {
                systemd_available,
                systemd_unit_enabled: std::sync::atomic::AtomicBool::new(false),
                fail_daemon_reload: false,
                fail_enable_now: false,
                fail_systemd_ready: std::sync::atomic::AtomicBool::new(false),
                daemon_running: std::sync::atomic::AtomicBool::new(false),
                lock_released: std::sync::atomic::AtomicBool::new(true),
                expected_binary: None,
                events: std::sync::Mutex::new(Vec::new()),
                spawned: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn push_event(&self, event: impl Into<String>) {
            self.events.lock().unwrap().push(event.into());
        }

        fn take_events(&self) -> Vec<String> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }

        fn take_spawned(&self) -> Vec<(PathBuf, Option<PathBuf>)> {
            std::mem::take(&mut *self.spawned.lock().unwrap())
        }
    }

    impl linux_orchestration::LinuxSystemdProbe for MockLinuxServiceOps {
        async fn is_systemd_user_available(&self) -> bool {
            self.systemd_available
        }

        async fn is_systemd_unit_enabled(&self) -> bool {
            self.systemd_unit_enabled
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl linux_orchestration::LinuxServiceOps for MockLinuxServiceOps {
        fn write_text_file(&self, path: &Path, content: &str) -> Result<(), HostIpcError> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, content)?;
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.push_event(format!("write:{name}"));
            Ok(())
        }

        async fn systemd_daemon_reload(&self) -> Result<(), HostIpcError> {
            self.push_event("systemd:daemon-reload");
            if self.fail_daemon_reload {
                return Err(HostIpcError::Service(
                    "`systemctl --user daemon-reload` failed: simulated D-Bus failure".to_string(),
                ));
            }
            Ok(())
        }

        async fn systemd_daemon_reload_best_effort(&self) {
            self.push_event("systemd:daemon-reload-best-effort");
        }

        async fn systemd_enable_now(&self) -> Result<(), HostIpcError> {
            self.push_event("systemd:enable-now");
            if self.fail_enable_now {
                return Err(HostIpcError::Service(
                    "`systemctl --user enable --now screenlink-hostd.service` failed: simulated error"
                        .to_string(),
                ));
            }
            self.systemd_unit_enabled
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.daemon_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.lock_released
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn systemd_disable_now_best_effort(&self) {
            self.push_event("systemd:disable-now");
            self.systemd_unit_enabled
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }

        async fn systemd_start_unit(&self) -> Result<(), HostIpcError> {
            self.push_event("systemd:start");
            self.daemon_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.lock_released
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn systemd_stop_unit_best_effort(&self) {
            self.push_event("systemd:stop");
            self.daemon_running
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self.lock_released
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        async fn is_daemon_running(&self) -> bool {
            self.daemon_running
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        fn is_hostd_lock_released(&self) -> bool {
            self.lock_released.load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn wait_for_start_precondition(&self) -> Result<bool, HostIpcError> {
            Ok(self
                .daemon_running
                .load(std::sync::atomic::Ordering::SeqCst))
        }

        async fn wait_for_daemon_ready(&self) -> Result<(), HostIpcError> {
            self.push_event("wait:ready");
            if self
                .fail_systemd_ready
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(HostIpcError::Service(
                    "simulated systemd daemon readiness timeout".to_string(),
                ));
            }
            Ok(())
        }

        async fn wait_for_daemon_stopped(&self) -> Result<(), HostIpcError> {
            self.push_event("wait:stopped");
            Ok(())
        }

        async fn stop_daemon_via_ipc(&self) -> Result<(), HostIpcError> {
            self.push_event("ipc:stop");
            self.daemon_running
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self.lock_released
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn spawn_detached(
            &self,
            bin: &Path,
            custom_config_dir: Option<&Path>,
        ) -> Result<(), HostIpcError> {
            self.push_event("spawn:detached");
            self.spawned.lock().unwrap().push((
                bin.to_path_buf(),
                custom_config_dir.map(Path::to_path_buf),
            ));
            self.daemon_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.lock_released
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn spawn_detached_expected(
            &self,
            custom_config_dir: Option<&Path>,
        ) -> Result<(), HostIpcError> {
            let bin = self
                .expected_binary
                .as_deref()
                .ok_or_else(|| HostIpcError::Service("expected binary not set".to_string()))?;
            self.spawn_detached(bin, custom_config_dir)
        }
    }

    #[tokio::test]
    async fn linux_install_falls_back_to_xdg_and_rolls_back_when_daemon_reload_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let unit_path = dir
            .path()
            .join("systemd")
            .join("user")
            .join(LINUX_SYSTEMD_UNIT_NAME);
        let desktop_path = dir
            .path()
            .join("autostart")
            .join(LINUX_XDG_DESKTOP_NAME);
        let bin = Path::new("/opt/ScreenLink Host/100% Real/screenlink-hostd");
        let custom_dir = Path::new("/home/tester/ScreenLink Config");

        let mut ops = MockLinuxServiceOps::new(true);
        ops.fail_daemon_reload = true;

        let mechanism =
            linux_orchestration::install(&ops, bin, Some(custom_dir), &unit_path, &desktop_path)
                .await
                .expect("daemon-reload failure should roll back systemd and fall back to XDG");

        assert_eq!(mechanism, ServiceMechanism::LinuxXdgAutostart);
        assert!(
            !unit_path.exists(),
            "partial systemd unit file must be removed during rollback"
        );
        assert!(
            desktop_path.is_file(),
            "XDG autostart .desktop file must be written on fallback"
        );
        assert_eq!(
            ops.take_spawned(),
            vec![(bin.to_path_buf(), Some(custom_dir.to_path_buf()))]
        );
        assert_eq!(
            ops.take_events(),
            vec![
                format!("write:{LINUX_SYSTEMD_UNIT_NAME}"),
                "systemd:daemon-reload".to_string(),
                "systemd:disable-now".to_string(),
                "systemd:daemon-reload-best-effort".to_string(),
                format!("write:{LINUX_XDG_DESKTOP_NAME}"),
                "spawn:detached".to_string(),
                "wait:ready".to_string(),
            ]
        );

        // Even though systemd_user_available is still true, status inspection must report the
        // active XDG Autostart registration and its exact binary path.
        let inspected = linux_orchestration::inspect_autostart(
            &ops,
            Some(&unit_path),
            Some(&desktop_path),
        )
        .await;
        assert_eq!(
            inspected,
            (
                ServiceMechanism::LinuxXdgAutostart,
                true,
                Some(bin.to_path_buf()),
            )
        );
    }

    #[tokio::test]
    async fn linux_install_falls_back_to_xdg_and_rolls_back_when_enable_now_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let unit_path = dir
            .path()
            .join("systemd")
            .join("user")
            .join(LINUX_SYSTEMD_UNIT_NAME);
        let desktop_path = dir
            .path()
            .join("autostart")
            .join(LINUX_XDG_DESKTOP_NAME);
        let bin = Path::new("/usr/local/bin/screenlink-hostd");

        let mut ops = MockLinuxServiceOps::new(true);
        ops.fail_enable_now = true;
        ops.daemon_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        ops.lock_released
            .store(false, std::sync::atomic::Ordering::SeqCst);

        let mechanism = linux_orchestration::install(&ops, bin, None, &unit_path, &desktop_path)
            .await
            .expect("enable --now failure should roll back systemd and fall back to XDG");

        assert_eq!(mechanism, ServiceMechanism::LinuxXdgAutostart);
        assert!(!unit_path.exists());
        assert!(desktop_path.is_file());
        assert_eq!(ops.take_spawned(), vec![(bin.to_path_buf(), None)]);
        assert_eq!(
            ops.take_events(),
            vec![
                format!("write:{LINUX_SYSTEMD_UNIT_NAME}"),
                "systemd:daemon-reload".to_string(),
                "systemd:stop".to_string(),
                "wait:stopped".to_string(),
                "systemd:enable-now".to_string(),
                "systemd:disable-now".to_string(),
                "systemd:daemon-reload-best-effort".to_string(),
                format!("write:{LINUX_XDG_DESKTOP_NAME}"),
                "spawn:detached".to_string(),
                "wait:ready".to_string(),
            ]
        );

        let inspected = linux_orchestration::inspect_autostart(
            &ops,
            Some(&unit_path),
            Some(&desktop_path),
        )
        .await;
        assert_eq!(
            inspected,
            (
                ServiceMechanism::LinuxXdgAutostart,
                true,
                Some(bin.to_path_buf()),
            )
        );
    }

    #[tokio::test]
    async fn linux_install_falls_back_to_xdg_when_systemd_start_fails_readiness() {
        let dir = tempfile::tempdir().expect("tempdir");
        let unit_path = dir
            .path()
            .join("systemd")
            .join("user")
            .join(LINUX_SYSTEMD_UNIT_NAME);
        let desktop_path = dir
            .path()
            .join("autostart")
            .join(LINUX_XDG_DESKTOP_NAME);
        let bin = Path::new("/opt/screenlink/screenlink-hostd");

        let ops = MockLinuxServiceOps::new(true);
        ops.fail_systemd_ready
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let mechanism = linux_orchestration::install(&ops, bin, None, &unit_path, &desktop_path)
            .await
            .expect("systemd start readiness failure should roll back and fall back to XDG");

        assert_eq!(mechanism, ServiceMechanism::LinuxXdgAutostart);
        assert!(!unit_path.exists());
        assert!(desktop_path.is_file());
        assert_eq!(ops.take_spawned(), vec![(bin.to_path_buf(), None)]);

        let inspected = linux_orchestration::inspect_autostart(
            &ops,
            Some(&unit_path),
            Some(&desktop_path),
        )
        .await;
        assert_eq!(
            inspected,
            (
                ServiceMechanism::LinuxXdgAutostart,
                true,
                Some(bin.to_path_buf()),
            )
        );
    }

    #[tokio::test]
    async fn linux_inspect_autostart_precedence_and_stale_xdg_cleanup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let unit_path = dir
            .path()
            .join("systemd")
            .join("user")
            .join(LINUX_SYSTEMD_UNIT_NAME);
        let desktop_path = dir
            .path()
            .join("autostart")
            .join(LINUX_XDG_DESKTOP_NAME);
        let systemd_bin = Path::new("/usr/bin/screenlink-hostd");
        let xdg_bin = Path::new("/opt/ScreenLink Alt/screenlink-hostd");

        // 1. Neither installed: mechanism reflects systemd availability.
        let ops_systemd = MockLinuxServiceOps::new(true);
        assert_eq!(
            linux_orchestration::inspect_autostart(
                &ops_systemd,
                Some(&unit_path),
                Some(&desktop_path),
            )
            .await,
            (ServiceMechanism::LinuxSystemdUser, false, None)
        );

        let ops_no_systemd = MockLinuxServiceOps::new(false);
        assert_eq!(
            linux_orchestration::inspect_autostart(
                &ops_no_systemd,
                Some(&unit_path),
                Some(&desktop_path),
            )
            .await,
            (ServiceMechanism::LinuxXdgAutostart, false, None)
        );

        // 2. Only XDG .desktop exists, even while systemd is available -> reports LinuxXdgAutostart.
        std::fs::create_dir_all(desktop_path.parent().unwrap()).unwrap();
        std::fs::write(&desktop_path, render_linux_xdg_autostart_desktop(xdg_bin, None)).unwrap();
        assert_eq!(
            linux_orchestration::inspect_autostart(
                &ops_systemd,
                Some(&unit_path),
                Some(&desktop_path),
            )
            .await,
            (
                ServiceMechanism::LinuxXdgAutostart,
                true,
                Some(xdg_bin.to_path_buf()),
            )
        );

        // 3. Systemd unit exists on disk but is NOT enabled -> falls through to XDG .desktop.
        std::fs::create_dir_all(unit_path.parent().unwrap()).unwrap();
        std::fs::write(&unit_path, render_linux_systemd_unit(systemd_bin, None)).unwrap();
        assert_eq!(
            linux_orchestration::inspect_autostart(
                &ops_systemd,
                Some(&unit_path),
                Some(&desktop_path),
            )
            .await,
            (
                ServiceMechanism::LinuxXdgAutostart,
                true,
                Some(xdg_bin.to_path_buf()),
            )
        );

        // 4. Systemd unit exists AND is enabled while systemd is available -> systemd takes precedence.
        ops_systemd
            .systemd_unit_enabled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            linux_orchestration::inspect_autostart(
                &ops_systemd,
                Some(&unit_path),
                Some(&desktop_path),
            )
            .await,
            (
                ServiceMechanism::LinuxSystemdUser,
                true,
                Some(systemd_bin.to_path_buf()),
            )
        );

        // 5. Same files when systemd is NOT available -> reports LinuxXdgAutostart.
        assert_eq!(
            linux_orchestration::inspect_autostart(
                &ops_no_systemd,
                Some(&unit_path),
                Some(&desktop_path),
            )
            .await,
            (
                ServiceMechanism::LinuxXdgAutostart,
                true,
                Some(xdg_bin.to_path_buf()),
            )
        );

        // 6. Successful systemd install cleans up any stale XDG .desktop file.
        let mechanism =
            linux_orchestration::install(&ops_systemd, systemd_bin, None, &unit_path, &desktop_path)
                .await
                .expect("systemd install should succeed");
        assert_eq!(mechanism, ServiceMechanism::LinuxSystemdUser);
        assert!(unit_path.is_file());
        assert!(
            !desktop_path.exists(),
            "stale XDG .desktop entry should be removed after successful systemd install"
        );
    }

    #[tokio::test]
    async fn linux_start_stop_uninstall_stay_consistent_after_xdg_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let unit_path = dir
            .path()
            .join("systemd")
            .join("user")
            .join(LINUX_SYSTEMD_UNIT_NAME);
        let desktop_path = dir
            .path()
            .join("autostart")
            .join(LINUX_XDG_DESKTOP_NAME);
        let config_dir = dir.path().join("config");
        let bin = Path::new("/opt/screenlink/screenlink-hostd");

        let mut ops = MockLinuxServiceOps::new(true);
        ops.fail_enable_now = true;
        ops.expected_binary = Some(bin.to_path_buf());

        // Install falls back to XDG while systemd_available == true.
        let mechanism = linux_orchestration::install(
            &ops,
            bin,
            Some(&config_dir),
            &unit_path,
            &desktop_path,
        )
        .await
        .expect("fallback install should succeed");
        assert_eq!(mechanism, ServiceMechanism::LinuxXdgAutostart);
        let _ = ops.take_events();
        let _ = ops.take_spawned();

        // stop() must use IPC stop (not systemctl stop) because no systemd unit exists.
        linux_orchestration::stop(&ops, Some(&unit_path), &config_dir)
            .await
            .expect("stop after XDG fallback should succeed");
        assert_eq!(ops.take_events(), vec!["ipc:stop".to_string()]);

        // start() must use spawn_detached (not systemctl start) because no systemd unit exists.
        linux_orchestration::start(&ops, Some(&unit_path), &config_dir, Some(&config_dir))
            .await
            .expect("start after XDG fallback should succeed");
        assert_eq!(
            ops.take_events(),
            vec!["spawn:detached".to_string(), "wait:ready".to_string()]
        );
        assert_eq!(
            ops.take_spawned(),
            vec![(bin.to_path_buf(), Some(config_dir.clone()))]
        );

        // uninstall() must remove XDG .desktop and stop daemon via IPC.
        linux_orchestration::uninstall(&ops, Some(&unit_path), Some(&desktop_path))
            .await
            .expect("uninstall after XDG fallback should succeed");
        assert!(!unit_path.exists());
        assert!(!desktop_path.exists());
        assert_eq!(
            linux_orchestration::inspect_autostart(&ops, Some(&unit_path), Some(&desktop_path))
                .await,
            (ServiceMechanism::LinuxSystemdUser, false, None)
        );

        // uninstall() also removes both unit and XDG .desktop even when systemd is unavailable.
        std::fs::create_dir_all(unit_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(desktop_path.parent().unwrap()).unwrap();
        std::fs::write(&unit_path, render_linux_systemd_unit(bin, Some(&config_dir))).unwrap();
        std::fs::write(
            &desktop_path,
            render_linux_xdg_autostart_desktop(bin, Some(&config_dir)),
        )
        .unwrap();

        let ops_no_systemd = MockLinuxServiceOps::new(false);
        linux_orchestration::uninstall(&ops_no_systemd, Some(&unit_path), Some(&desktop_path))
            .await
            .expect("uninstall without systemd should remove both files");
        assert!(!unit_path.exists());
        assert!(!desktop_path.exists());
        assert_eq!(ops_no_systemd.take_events(), vec!["ipc:stop".to_string()]);
    }
}

use std::ffi::OsString;
use std::path::PathBuf;

use sl_core::HostApprovalDecision;
use sl_protocol::DeviceId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliArgs {
    pub config_dir: Option<PathBuf>,
    pub json: bool,
    pub command: Command,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Run { smoke_check: bool },
    Status,
    Service(ServiceAction),
    Trust(TrustCommand),
    Approve(ApproveCommand),
    SetAccepting { accepting: bool },
    RecheckPermissions,
    Stop,
    Help,
    Version,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ServiceAction {
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    Status,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustCommand {
    List,
    Revoke { device_id: DeviceId },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ApproveCommand {
    List,
    Respond {
        request_id: u64,
        decision: HostApprovalDecision,
    },
}

pub fn parse_os_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into);

    let mut config_dir: Option<PathBuf> = None;
    let mut json = false;
    let mut smoke_check = false;
    let mut trust = false;
    let mut replace = false;
    let mut saw_version = false;
    let mut positionals: Vec<String> = Vec::new();

    while let Some(arg) = iter.next() {
        if let Some(s) = arg.to_str() {
            match s {
                "-h" | "--help" => {
                    return Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::Help,
                    });
                }
                "-V" | "--version" => {
                    saw_version = true;
                    continue;
                }
                "--json" => {
                    json = true;
                    continue;
                }
                "--smoke-check" => {
                    smoke_check = true;
                    continue;
                }
                "--trust" => {
                    trust = true;
                    continue;
                }
                "--replace" => {
                    replace = true;
                    continue;
                }
                "--config-dir" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "missing value for '--config-dir'".to_string())?;
                    config_dir = Some(parse_config_dir_value(value)?);
                    continue;
                }
                _ => {
                    if let Some(raw_val) = s.strip_prefix("--config-dir=") {
                        config_dir = Some(parse_config_dir_value(OsString::from(raw_val))?);
                        continue;
                    }
                    if s.starts_with('-') {
                        return Err(format!("unknown option '{s}'"));
                    }
                    positionals.push(s.to_string());
                    continue;
                }
            }
        }

        // Non-UTF-8 arguments are supported for `--config-dir=<path>` values; otherwise reject.
        if let Some(raw_val) = strip_os_prefix(&arg, "--config-dir=") {
            config_dir = Some(parse_config_dir_value(raw_val)?);
            continue;
        }
        return Err(format!(
            "invalid non-UTF-8 argument '{}'",
            arg.to_string_lossy()
        ));
    }

    if saw_version {
        if !positionals.is_empty() || smoke_check || trust || replace || json {
            return Err("'--version' cannot be combined with subcommands or other flags".to_string());
        }
        return Ok(CliArgs {
            config_dir,
            json: false,
            command: Command::Version,
        });
    }

    let pos_refs: Vec<&str> = positionals.iter().map(String::as_str).collect();
    match pos_refs.as_slice() {
        [] | ["run"] => {
            if trust || replace {
                return Err("'--trust' and '--replace' are only valid with 'approve allow'".into());
            }
            if json {
                return Err("'--json' is not supported with 'run'".into());
            }
            Ok(CliArgs {
                config_dir,
                json: false,
                command: Command::Run { smoke_check },
            })
        }
        ["run", extra, ..] => Err(format!("unexpected argument for 'run': '{extra}'")),
        ["help", ..] => Ok(CliArgs {
            config_dir,
            json,
            command: Command::Help,
        }),
        _ => {
            if smoke_check {
                return Err("'--smoke-check' is only valid with 'run'".into());
            }

            match pos_refs.as_slice() {
                ["status"] => {
                    reject_approve_flags(trust, replace)?;
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::Status,
                    })
                }
                ["status", extra, ..] => {
                    Err(format!("unexpected argument for 'status': '{extra}'"))
                }

                ["service"] => Err(
                    "missing service action (expected one of: install, uninstall, start, stop, restart, status)"
                        .into(),
                ),
                ["service", action] => {
                    reject_approve_flags(trust, replace)?;
                    let parsed_action = match *action {
                        "install" => ServiceAction::Install,
                        "uninstall" => ServiceAction::Uninstall,
                        "start" => ServiceAction::Start,
                        "stop" => ServiceAction::Stop,
                        "restart" => ServiceAction::Restart,
                        "status" => ServiceAction::Status,
                        other => {
                            return Err(format!(
                                "unknown service action '{other}' (expected one of: install, uninstall, start, stop, restart, status)"
                            ));
                        }
                    };
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::Service(parsed_action),
                    })
                }
                ["service", _, extra, ..] => {
                    Err(format!("unexpected argument for 'service': '{extra}'"))
                }

                ["trust"] => {
                    Err("missing trust subcommand (expected 'list' or 'revoke <device_id>')".into())
                }
                ["trust", "list"] => {
                    reject_approve_flags(trust, replace)?;
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::Trust(TrustCommand::List),
                    })
                }
                ["trust", "list", extra, ..] => {
                    Err(format!("unexpected argument for 'trust list': '{extra}'"))
                }
                ["trust", "revoke"] => Err("missing <device_id> for 'trust revoke'".into()),
                ["trust", "revoke", raw_id] => {
                    reject_approve_flags(trust, replace)?;
                    let device_id = DeviceId::parse(raw_id).map_err(|err| {
                        format!("invalid device_id '{raw_id}': {err}")
                    })?;
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::Trust(TrustCommand::Revoke { device_id }),
                    })
                }
                ["trust", "revoke", _, extra, ..] => {
                    Err(format!("unexpected argument for 'trust revoke': '{extra}'"))
                }
                ["trust", other, ..] => Err(format!(
                    "unknown trust subcommand '{other}' (expected 'list' or 'revoke')"
                )),

                ["approve"] => Err(
                    "missing approve subcommand (expected 'list', 'allow <request_id>', or 'reject <request_id>')"
                        .into(),
                ),
                ["approve", "list"] => {
                    reject_approve_flags(trust, replace)?;
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::Approve(ApproveCommand::List),
                    })
                }
                ["approve", "list", extra, ..] => {
                    Err(format!("unexpected argument for 'approve list': '{extra}'"))
                }
                ["approve", "allow"] => Err("missing <request_id> for 'approve allow'".into()),
                ["approve", "allow", raw_id] => {
                    let request_id = raw_id.parse::<u64>().map_err(|_| {
                        format!("invalid request_id '{raw_id}': expected an unsigned integer")
                    })?;
                    let decision = match (trust, replace) {
                        (false, false) => HostApprovalDecision::AllowOnce,
                        (true, false) => HostApprovalDecision::AllowAndTrust,
                        (false, true) => HostApprovalDecision::ReplaceActive,
                        (true, true) => HostApprovalDecision::ReplaceActiveAndTrust,
                    };
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::Approve(ApproveCommand::Respond {
                            request_id,
                            decision,
                        }),
                    })
                }
                ["approve", "allow", _, extra, ..] => {
                    Err(format!("unexpected argument for 'approve allow': '{extra}'"))
                }
                ["approve", "reject"] => Err("missing <request_id> for 'approve reject'".into()),
                ["approve", "reject", raw_id] => {
                    reject_approve_flags(trust, replace)?;
                    let request_id = raw_id.parse::<u64>().map_err(|_| {
                        format!("invalid request_id '{raw_id}': expected an unsigned integer")
                    })?;
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::Approve(ApproveCommand::Respond {
                            request_id,
                            decision: HostApprovalDecision::Reject,
                        }),
                    })
                }
                ["approve", "reject", _, extra, ..] => {
                    Err(format!("unexpected argument for 'approve reject': '{extra}'"))
                }
                ["approve", other, ..] => Err(format!(
                    "unknown approve subcommand '{other}' (expected 'list', 'allow', or 'reject')"
                )),

                ["set-accepting"] => {
                    Err("missing state for 'set-accepting' (expected 'on' or 'off')".into())
                }
                ["set-accepting", state] => {
                    reject_approve_flags(trust, replace)?;
                    let accepting = match *state {
                        "on" => true,
                        "off" => false,
                        other => {
                            return Err(format!(
                                "invalid state '{other}' for 'set-accepting' (expected 'on' or 'off')"
                            ));
                        }
                    };
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::SetAccepting { accepting },
                    })
                }
                ["set-accepting", _, extra, ..] => {
                    Err(format!("unexpected argument for 'set-accepting': '{extra}'"))
                }

                ["recheck-permissions"] => {
                    reject_approve_flags(trust, replace)?;
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::RecheckPermissions,
                    })
                }
                ["recheck-permissions", extra, ..] => Err(format!(
                    "unexpected argument for 'recheck-permissions': '{extra}'"
                )),

                ["stop"] => {
                    reject_approve_flags(trust, replace)?;
                    Ok(CliArgs {
                        config_dir,
                        json,
                        command: Command::Stop,
                    })
                }
                ["stop", extra, ..] => Err(format!("unexpected argument for 'stop': '{extra}'")),

                [other, ..] => Err(format!("unknown command '{other}'")),
                [] => unreachable!("empty positionals already handled"),
            }
        }
    }
}

#[cfg(test)]
pub fn parse_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    parse_os_args(args.into_iter().map(|s| OsString::from(s.as_ref())))
}

fn parse_config_dir_value(value: OsString) -> Result<PathBuf, String> {
    if value.is_empty()
        || value
            .to_str()
            .is_some_and(|text| text.trim().is_empty())
    {
        return Err("'--config-dir' requires a non-empty directory path".to_string());
    }
    Ok(PathBuf::from(value))
}

fn strip_os_prefix(arg: &OsString, prefix: &str) -> Option<OsString> {
    let encoded = arg.as_encoded_bytes();
    let prefix_bytes = prefix.as_bytes();
    let rest = encoded.strip_prefix(prefix_bytes)?;
    // SAFETY: `prefix` is valid ASCII/UTF-8 so slicing `encoded` directly after `prefix_bytes`
    // preserves the OsStr encoding boundary invariants guaranteed by `as_encoded_bytes`.
    let rest_os = unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(rest) };
    Some(rest_os.to_os_string())
}

fn reject_approve_flags(trust: bool, replace: bool) -> Result<(), String> {
    if trust || replace {
        Err("'--trust' and '--replace' are only valid with 'approve allow'".to_string())
    } else {
        Ok(())
    }
}

pub fn usage_text() -> &'static str {
    "\
ScreenLink standalone host daemon and CLI

USAGE:
    screenlink-hostd [run] [--config-dir <dir>] [--smoke-check]
    screenlink-hostd status [--config-dir <dir>] [--json]
    screenlink-hostd service <install|uninstall|start|stop|restart|status> [--config-dir <dir>] [--json]
    screenlink-hostd trust list [--config-dir <dir>] [--json]
    screenlink-hostd trust revoke <device_id> [--config-dir <dir>]
    screenlink-hostd approve list [--config-dir <dir>] [--json]
    screenlink-hostd approve allow <request_id> [--trust] [--replace] [--config-dir <dir>]
    screenlink-hostd approve reject <request_id> [--config-dir <dir>]
    screenlink-hostd set-accepting <on|off> [--config-dir <dir>]
    screenlink-hostd recheck-permissions [--config-dir <dir>] [--json]
    screenlink-hostd stop [--config-dir <dir>]
    screenlink-hostd --help | -h
    screenlink-hostd --version | -V

OPTIONS:
    --config-dir <dir>    Override configuration directory (or set SCREENLINK_CONFIG_DIR)
    --json                Emit machine-readable JSON output for status/query subcommands
    --smoke-check         Start daemon, verify local IPC round-trip, shut down, and exit
    --trust               Trust peer permanently (approve allow)
    --replace             Replace active incoming session (approve allow)
    -h, --help            Print help information
    -V, --version         Print version information"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_device_id() -> DeviceId {
        DeviceId::from_bytes([0xab; 32])
    }

    #[test]
    fn empty_args_defaults_to_run() {
        let parsed = parse_args::<[&str; 0], &str>([]).expect("empty args should default to run");
        assert_eq!(
            parsed,
            CliArgs {
                config_dir: None,
                json: false,
                command: Command::Run { smoke_check: false },
            }
        );
    }

    #[test]
    fn parses_run_and_smoke_check_with_flexible_config_dir() {
        let a = parse_args(["run", "--config-dir", "/tmp/sl", "--smoke-check"]).unwrap();
        assert_eq!(
            a,
            CliArgs {
                config_dir: Some(PathBuf::from("/tmp/sl")),
                json: false,
                command: Command::Run { smoke_check: true },
            }
        );

        let b = parse_args(["--config-dir=/tmp/sl2", "--smoke-check"]).unwrap();
        assert_eq!(
            b,
            CliArgs {
                config_dir: Some(PathBuf::from("/tmp/sl2")),
                json: false,
                command: Command::Run { smoke_check: true },
            }
        );
    }

    #[test]
    fn parses_status_with_flexible_global_flags() {
        let before = parse_args(["--config-dir", "/var/sl", "--json", "status"]).unwrap();
        let after = parse_args(["status", "--config-dir=/var/sl", "--json"]).unwrap();
        let expected = CliArgs {
            config_dir: Some(PathBuf::from("/var/sl")),
            json: true,
            command: Command::Status,
        };
        assert_eq!(before, expected);
        assert_eq!(after, expected);
    }

    #[test]
    fn parses_all_service_subcommands() {
        let cases = [
            ("install", ServiceAction::Install),
            ("uninstall", ServiceAction::Uninstall),
            ("start", ServiceAction::Start),
            ("stop", ServiceAction::Stop),
            ("restart", ServiceAction::Restart),
            ("status", ServiceAction::Status),
        ];

        for (token, expected_action) in cases {
            let parsed = parse_args(["service", token, "--json"]).unwrap();
            assert_eq!(parsed.command, Command::Service(expected_action));
            assert!(parsed.json);
        }
    }

    #[test]
    fn parses_trust_list_and_revoke() {
        let list = parse_args(["trust", "list", "--json"]).unwrap();
        assert_eq!(list.command, Command::Trust(TrustCommand::List));
        assert!(list.json);

        let id = sample_device_id();
        let revoke = parse_args(["trust", "revoke", id.as_str(), "--config-dir", "/tmp/c"]).unwrap();
        assert_eq!(
            revoke,
            CliArgs {
                config_dir: Some(PathBuf::from("/tmp/c")),
                json: false,
                command: Command::Trust(TrustCommand::Revoke { device_id: id }),
            }
        );
    }

    #[test]
    fn parses_approve_list_allow_variants_and_reject() {
        let list = parse_args(["approve", "list", "--json"]).unwrap();
        assert_eq!(list.command, Command::Approve(ApproveCommand::List));
        assert!(list.json);

        let allow_once = parse_args(["approve", "allow", "7"]).unwrap();
        assert_eq!(
            allow_once.command,
            Command::Approve(ApproveCommand::Respond {
                request_id: 7,
                decision: HostApprovalDecision::AllowOnce,
            })
        );

        let allow_trust = parse_args(["approve", "allow", "8", "--trust"]).unwrap();
        assert_eq!(
            allow_trust.command,
            Command::Approve(ApproveCommand::Respond {
                request_id: 8,
                decision: HostApprovalDecision::AllowAndTrust,
            })
        );

        let replace = parse_args(["approve", "allow", "9", "--replace"]).unwrap();
        assert_eq!(
            replace.command,
            Command::Approve(ApproveCommand::Respond {
                request_id: 9,
                decision: HostApprovalDecision::ReplaceActive,
            })
        );

        let replace_trust = parse_args([
            "--config-dir",
            "/tmp/d",
            "approve",
            "allow",
            "10",
            "--trust",
            "--replace",
        ])
        .unwrap();
        assert_eq!(
            replace_trust,
            CliArgs {
                config_dir: Some(PathBuf::from("/tmp/d")),
                json: false,
                command: Command::Approve(ApproveCommand::Respond {
                    request_id: 10,
                    decision: HostApprovalDecision::ReplaceActiveAndTrust,
                }),
            }
        );

        let reject = parse_args(["approve", "reject", "11"]).unwrap();
        assert_eq!(
            reject.command,
            Command::Approve(ApproveCommand::Respond {
                request_id: 11,
                decision: HostApprovalDecision::Reject,
            })
        );
    }

    #[test]
    fn parses_set_accepting_stop_help_and_version() {
        assert_eq!(
            parse_args(["set-accepting", "on"]).unwrap().command,
            Command::SetAccepting { accepting: true }
        );
        assert_eq!(
            parse_args(["set-accepting", "off"]).unwrap().command,
            Command::SetAccepting { accepting: false }
        );
        assert_eq!(
            parse_args(["stop", "--config-dir", "/tmp/z"]).unwrap(),
            CliArgs {
                config_dir: Some(PathBuf::from("/tmp/z")),
                json: false,
                command: Command::Stop,
            }
        );
        assert_eq!(parse_args(["--help"]).unwrap().command, Command::Help);
        assert_eq!(parse_args(["-h"]).unwrap().command, Command::Help);
        assert_eq!(parse_args(["--version"]).unwrap().command, Command::Version);
        assert_eq!(parse_args(["-V"]).unwrap().command, Command::Version);
    }

    #[test]
    fn parses_recheck_permissions_with_flexible_flags() {
        assert_eq!(
            parse_args(["recheck-permissions"]).unwrap(),
            CliArgs {
                config_dir: None,
                json: false,
                command: Command::RecheckPermissions,
            }
        );

        let expected = CliArgs {
            config_dir: Some(PathBuf::from("/tmp/sl")),
            json: true,
            command: Command::RecheckPermissions,
        };
        assert_eq!(
            parse_args(["recheck-permissions", "--json", "--config-dir", "/tmp/sl"]).unwrap(),
            expected
        );
        assert_eq!(
            parse_args(["--config-dir=/tmp/sl", "--json", "recheck-permissions"]).unwrap(),
            expected
        );
    }

    #[test]
    fn rejects_invalid_arguments_with_clear_errors() {
        assert!(parse_args(["unknown-cmd"]).unwrap_err().contains("unknown command"));
        assert!(parse_args(["--unknown-flag"]).unwrap_err().contains("unknown option"));
        assert!(parse_args(["--config-dir"]).unwrap_err().contains("--config-dir"));
        assert!(parse_args(["--config-dir="]).unwrap_err().contains("--config-dir"));
        assert!(parse_args(["status", "--smoke-check"]).unwrap_err().contains("--smoke-check"));
        assert!(parse_args(["run", "--json"]).unwrap_err().contains("--json"));
        assert!(parse_args(["service"]).unwrap_err().contains("service action"));
        assert!(parse_args(["service", "bogus"]).unwrap_err().contains("unknown service action"));
        assert!(parse_args(["trust"]).unwrap_err().contains("trust subcommand"));
        assert!(parse_args(["trust", "revoke"]).unwrap_err().contains("<device_id>"));
        assert!(parse_args(["trust", "revoke", "not-a-device-id"]).unwrap_err().contains("invalid device_id"));
        assert!(parse_args(["approve"]).unwrap_err().contains("approve subcommand"));
        assert!(parse_args(["approve", "allow"]).unwrap_err().contains("<request_id>"));
        assert!(parse_args(["approve", "allow", "not-a-number"]).unwrap_err().contains("invalid request_id"));
        assert!(parse_args(["approve", "reject", "1", "--trust"]).unwrap_err().contains("--trust"));
        assert!(parse_args(["set-accepting"]).unwrap_err().contains("set-accepting"));
        assert!(parse_args(["set-accepting", "maybe"]).unwrap_err().contains("invalid state"));
        assert!(parse_args(["recheck-permissions", "extra"])
            .unwrap_err()
            .contains("unexpected argument for 'recheck-permissions': 'extra'"));
        assert!(parse_args(["recheck-permissions", "--trust"])
            .unwrap_err()
            .contains("--trust"));
        assert!(parse_args(["recheck-permissions", "--replace"])
            .unwrap_err()
            .contains("--replace"));
        assert!(parse_args(["recheck-permissions", "--smoke-check"])
            .unwrap_err()
            .contains("--smoke-check"));
        assert!(parse_args(["stop", "extra"]).unwrap_err().contains("unexpected argument"));
    }
}

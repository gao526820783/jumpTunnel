use crate::command::build_terminal_ssh_args;
use crate::config::TunnelConfig;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum TerminalKind {
    Windows,
    MacOs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsLauncher {
    Wt,
    CmdFallback,
}

pub fn select_windows_launcher(wt_available: bool) -> WindowsLauncher {
    if wt_available {
        WindowsLauncher::Wt
    } else {
        WindowsLauncher::CmdFallback
    }
}

/// Prefer the real Windows Terminal executable over the `cmd /c start` fallback.
pub fn wt_available() -> bool {
    #[cfg(windows)]
    {
        if let Ok(output) = Command::new("where").args(["wt.exe"]).output()
            && output.status.success()
        {
            return true;
        }
        std::env::var_os("LOCALAPPDATA")
            .map(|p| {
                std::path::PathBuf::from(p)
                    .join("Microsoft")
                    .join("WindowsApps")
                    .join("wt.exe")
                    .is_file()
            })
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Reject control characters in any argument forwarded to the terminal launcher.
pub fn validate_launcher_args(config: &TunnelConfig) -> Result<(), String> {
    for arg in build_terminal_ssh_args(config) {
        if arg.chars().any(char::is_control) {
            return Err(format!("参数含控制字符，已拒绝: {arg:?}"));
        }
    }
    Ok(())
}

/// `cmd /c start` parses cmd metacharacters even inside quoted arguments, so
/// reject any such characters instead of trying to escape them unsafely.
pub fn validate_cmd_args(config: &TunnelConfig) -> Result<(), String> {
    validate_launcher_args(config)?;
    const CMD_META: &[char] = &['"', '%', '&', '|', '^', '<', '>', '!'];
    for arg in build_terminal_ssh_args(config) {
        if arg.chars().any(|c| CMD_META.contains(&c)) {
            return Err(format!("cmd 回退参数含不安全字符，已拒绝: {arg:?}"));
        }
    }
    Ok(())
}

pub fn posix_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn shell_arg(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'@' | b':' | b'.' | b'/' | b'-' | b'_' | b'=' | b'+' | b',' | b'%'
                )
        });
    if safe {
        arg.to_string()
    } else {
        posix_quote(arg)
    }
}

pub fn build_ssh_command_string(config: &TunnelConfig) -> String {
    let args = build_terminal_ssh_args(config);
    let joined = args
        .iter()
        .map(|arg| shell_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    format!("ssh {joined}")
}

fn escape_applescript(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\" & return & \"")
        .replace('\n', "\" & linefeed & \"")
}

pub fn build_launcher(kind: TerminalKind, config: &TunnelConfig) -> (String, Vec<String>) {
    match kind {
        TerminalKind::Windows => {
            let mut args = vec!["new-tab".to_string(), "--".to_string(), "ssh".to_string()];
            args.extend(build_terminal_ssh_args(config));
            ("wt.exe".to_string(), args)
        }
        TerminalKind::MacOs => {
            let script = format!(
                "tell application \"Terminal\" to do script \"{}\"",
                escape_applescript(&build_ssh_command_string(config))
            );
            ("osascript".to_string(), vec!["-e".to_string(), script])
        }
    }
}

/// Fallback when `wt.exe` is unavailable: `cmd /c start "" ssh <args...>`.
/// Every argument is validated to contain no cmd metacharacters or control
/// characters before being handed to cmd.exe.
pub fn build_fallback_launcher(config: &TunnelConfig) -> Result<(String, Vec<String>), String> {
    validate_cmd_args(config)?;
    let mut args = vec![
        "/c".to_string(),
        "start".to_string(),
        String::new(), // empty window title required by `start` before the program
        "ssh".to_string(),
    ];
    args.extend(build_terminal_ssh_args(config));
    Ok(("cmd".to_string(), args))
}

#[cfg(test)]
mod tests {
    use super::{TerminalKind, build_launcher, build_ssh_command_string, posix_quote};
    use crate::config::{TunnelConfig, TunnelMode};

    fn sample_config() -> TunnelConfig {
        TunnelConfig {
            id: "prod-mysql".into(),
            name: "生产 MySQL".into(),
            mode: TunnelMode::Terminal,
            proxy: crate::config::ProxyKind::Ssh,
            local_host: "127.0.0.1".into(),
            local_port: 13306,
            jump_host: "jump.example.com".into(),
            jump_port: 22,
            jump_user: "ops".into(),
            target_host: "10.0.0.5".into(),
            target_port: 6622,
            target_user: "deploy".into(),
            remote_host: "127.0.0.1".into(),
            remote_port: 3306,
            extra_args: vec![],
        }
    }

    #[test]
    fn ssh_command_string_contains_two_hops() {
        let cmd = build_ssh_command_string(&sample_config());
        assert!(cmd.starts_with("ssh "));
        assert!(cmd.contains("-N"));
        assert!(cmd.contains("-o ExitOnForwardFailure=yes"));
        assert!(cmd.contains("-o ServerAliveInterval=30"));
        assert!(cmd.contains("-o ServerAliveCountMax=3"));
        assert!(cmd.contains("-L 127.0.0.1:13306:127.0.0.1:3306"));
        assert!(cmd.contains("-J ops@jump.example.com:22"));
        assert!(cmd.contains("-p 6622"));
        assert!(cmd.contains("deploy@10.0.0.5"));
    }

    #[test]
    fn no_batch_mode() {
        assert!(!build_ssh_command_string(&sample_config()).contains("BatchMode=yes"));
        let (_, win_args) = build_launcher(TerminalKind::Windows, &sample_config());
        assert!(!win_args.iter().any(|arg| arg.contains("BatchMode=yes")));
        let (_, mac_args) = build_launcher(TerminalKind::MacOs, &sample_config());
        assert!(!mac_args.iter().any(|arg| arg.contains("BatchMode=yes")));
    }

    #[test]
    fn posix_quote_special_chars() {
        assert_eq!(posix_quote("plain"), "'plain'");
        assert_eq!(posix_quote("a'b"), "'a'\\''b'");
        let mut cfg = sample_config();
        cfg.extra_args = vec!["-o ProxyCommand=sh -c 'echo hi'".into()];
        let cmd = build_ssh_command_string(&cfg);
        assert!(cmd.ends_with("'-o ProxyCommand=sh -c '\\''echo hi'\\'''"));
    }

    #[test]
    fn windows_launcher_uses_wt() {
        let (program, args) = build_launcher(TerminalKind::Windows, &sample_config());
        assert_eq!(program, "wt.exe");
        assert_eq!(&args[..3], &["new-tab", "--", "ssh"]);
        assert_eq!(args[3], "-N");
        assert!(args.contains(&"127.0.0.1:13306:127.0.0.1:3306".into()));
        assert!(args.contains(&"ops@jump.example.com:22".into()));
        assert!(args.contains(&"deploy@10.0.0.5".into()));
        assert!(
            args.iter().all(|arg| !arg.contains('\'')),
            "Windows args must be passed directly without POSIX quoting"
        );
    }

    #[test]
    fn macos_launcher_uses_osascript() {
        let (program, args) = build_launcher(TerminalKind::MacOs, &sample_config());
        assert_eq!(program, "osascript");
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-e");
        assert_eq!(
            args[1],
            format!(
                "tell application \"Terminal\" to do script \"{}\"",
                build_ssh_command_string(&sample_config())
            )
        );

        let mut cfg = sample_config();
        cfg.extra_args = vec!["a\"b\\c".into()];
        let (_, args) = build_launcher(TerminalKind::MacOs, &cfg);
        assert!(args[1].contains("'a\\\"b\\\\c'"));
    }

    #[test]
    fn fallback_launcher_uses_cmd_start_with_terminal_args() {
        let (program, args) = super::build_fallback_launcher(&sample_config()).unwrap();
        assert_eq!(program, "cmd");
        assert_eq!(
            args,
            vec![
                "/c",
                "start",
                "",
                "ssh",
                "-N",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=3",
                "-L",
                "127.0.0.1:13306:127.0.0.1:3306",
                "-J",
                "ops@jump.example.com:22",
                "-p",
                "6622",
                "deploy@10.0.0.5",
            ]
        );
        assert!(!args.iter().any(|arg| arg.contains("BatchMode=yes")));
    }

    #[test]
    fn fallback_launcher_rejects_cmd_metacharacters_and_control_chars() {
        for dangerous in [
            "-oProxyCommand=foo & calc",
            "-oProxyCommand=foo | bar",
            "-oProxyCommand=echo %COMSPEC%",
            "-oProxyCommand=a ^ b",
            "-oProxyCommand=\"quoted\"",
            "-oProxyCommand=a < nul",
            "-oProxyCommand=a > nul",
            "-oProxyCommand=line1\ncalc",
            "-oProxyCommand=line1\rcalc",
        ] {
            let mut cfg = sample_config();
            cfg.extra_args = vec![dangerous.to_string()];
            let err = super::build_fallback_launcher(&cfg).unwrap_err();
            assert!(
                err.contains("不安全") || err.contains("控制字符") || err.contains("cmd"),
                "expected rejection for {dangerous:?}, got {err}"
            );
        }
    }

    #[test]
    fn fallback_launcher_accepts_safe_extra_args() {
        let mut cfg = sample_config();
        cfg.extra_args = vec!["-v".into(), "-o ConnectTimeout=10".into()];
        let (program, args) = super::build_fallback_launcher(&cfg).unwrap();
        assert_eq!(program, "cmd");
        assert_eq!(&args[args.len() - 2..], &["-v", "-o ConnectTimeout=10"]);
    }

    #[test]
    fn windows_launcher_selection_prefers_wt_only_when_available() {
        assert_eq!(
            super::select_windows_launcher(true),
            super::WindowsLauncher::Wt
        );
        assert_eq!(
            super::select_windows_launcher(false),
            super::WindowsLauncher::CmdFallback
        );
    }

    #[test]
    fn escape_applescript_handles_line_breaks() {
        assert_eq!(
            super::escape_applescript("a\nb\rc\\d\"e"),
            "a\" & linefeed & \"b\" & return & \"c\\\\d\\\"e"
        );
    }

    #[test]
    fn jumpserver_terminal_launcher_uses_encoded_destination() {
        let mut cfg = sample_config();
        cfg.proxy = crate::config::ProxyKind::JumpServer;
        cfg.jump_host = "js.example.com".into();
        cfg.jump_port = 2222;
        cfg.jump_user = "alice".into();
        cfg.target_host = "10.0.0.5".into();
        cfg.target_port = 0;
        cfg.target_user = "root".into();
        let cmd = build_ssh_command_string(&cfg);
        assert!(!cmd.contains("BatchMode=yes"));
        assert!(!cmd.contains("-J"));
        assert!(cmd.contains("-p 2222 'alice#root#10.0.0.5@js.example.com'"));
        let (_, wt_args) = build_launcher(TerminalKind::Windows, &cfg);
        assert_eq!(
            wt_args.last().unwrap(),
            "alice#root#10.0.0.5@js.example.com"
        );
        let (_, fallback_args) = super::build_fallback_launcher(&cfg).unwrap();
        assert_eq!(fallback_args.last().unwrap(), wt_args.last().unwrap());
    }

    #[test]
    fn fallback_launcher_args_match_wt_ssh_args() {
        let cfg = sample_config();
        let (_, wt_args) = build_launcher(TerminalKind::Windows, &cfg);
        let (_, fallback_args) = super::build_fallback_launcher(&cfg).unwrap();
        assert_eq!(&fallback_args[4..], &wt_args[3..]);
    }
}

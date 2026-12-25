use crate::config::{ProxyKind, TunnelConfig};

pub fn build_background_args(config: &TunnelConfig) -> Vec<String> {
    if config.proxy == ProxyKind::JumpServer {
        return build_jumpserver_args(config);
    }
    let mut args = vec![
        "-N".to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=30".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=3".to_string(),
        "-L".to_string(),
        format!(
            "{}:{}:{}:{}",
            config.local_host, config.local_port, config.remote_host, config.remote_port
        ),
        "-J".to_string(),
        format!(
            "{}@{}:{}",
            config.jump_user, config.jump_host, config.jump_port
        ),
        "-p".to_string(),
        config.target_port.to_string(),
        format!("{}@{}", config.target_user, config.target_host),
    ];
    args.extend(config.extra_args.iter().cloned());
    args
}

/// JumpServer KoKo direct asset login. The target asset's SSH port and private
/// key are managed by JumpServer, so we connect to KoKo's SSH port (`jump_port`,
/// usually 2222) and encode the asset routing into the SSH destination.
/// Local port forwarding requires `ENABLE_LOCAL_PORT_FORWARD=true` on KoKo.
pub fn build_jumpserver_args(config: &TunnelConfig) -> Vec<String> {
    let mut args = vec![
        "-N".to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=30".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=3".to_string(),
        "-L".to_string(),
        format!(
            "{}:{}:{}:{}",
            config.local_host, config.local_port, config.remote_host, config.remote_port
        ),
        "-p".to_string(),
        config.jump_port.to_string(),
        format!(
            "{}#{}#{}@{}",
            config.jump_user, config.target_user, config.target_host, config.jump_host
        ),
    ];
    args.extend(config.extra_args.iter().cloned());
    args
}

pub fn build_terminal_ssh_args(config: &TunnelConfig) -> Vec<String> {
    let mut args = build_background_args(config);
    if let Some(pos) = args.windows(2).position(|w| w == ["-o", "BatchMode=yes"]) {
        args.drain(pos..pos + 2);
    }
    args
}

#[cfg(test)]
mod tests {
    use crate::config::{TunnelConfig, TunnelMode};

    fn sample_config() -> TunnelConfig {
        TunnelConfig {
            id: "prod-mysql".into(),
            name: "生产 MySQL".into(),
            mode: TunnelMode::Background,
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
    fn exact_args_for_two_hop() {
        let args = super::build_background_args(&sample_config());
        assert_eq!(
            args,
            vec![
                "-N",
                "-o",
                "BatchMode=yes",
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
    }

    #[test]
    fn extra_args_appended() {
        let mut cfg = sample_config();
        cfg.extra_args = vec!["-v".into(), "-o ConnectTimeout=10".into()];
        let args = super::build_background_args(&cfg);
        assert_eq!(&args[args.len() - 2..], &["-v", "-o ConnectTimeout=10"]);
        assert_eq!(args.len(), 18);
    }

    #[test]
    fn no_password_in_args() {
        let args = super::build_background_args(&sample_config());
        assert!(
            args.iter()
                .all(|arg| !arg.to_lowercase().contains("password"))
        );
        assert!(
            args.iter()
                .all(|arg| !arg.to_lowercase().contains("secret"))
        );
    }

    #[test]
    fn jumpserver_args_encode_asset_and_use_koko_port() {
        let mut cfg = sample_config();
        cfg.proxy = crate::config::ProxyKind::JumpServer;
        cfg.jump_host = "js.example.com".into();
        cfg.jump_port = 2222;
        cfg.jump_user = "alice".into();
        cfg.target_host = "10.0.0.5".into();
        cfg.target_port = 0;
        cfg.target_user = "root".into();
        cfg.extra_args = vec!["-v".into()];
        let args = super::build_background_args(&cfg);
        assert_eq!(
            args,
            vec![
                "-N",
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=3",
                "-L",
                "127.0.0.1:13306:127.0.0.1:3306",
                "-p",
                "2222",
                "alice#root#10.0.0.5@js.example.com",
                "-v",
            ]
        );
        assert!(!args.iter().any(|a| a == "-J"));
        let terminal_args = super::build_terminal_ssh_args(&cfg);
        assert!(!terminal_args.iter().any(|a| a == "BatchMode=yes"));
    }

    #[test]
    fn custom_remote_target() {
        let mut cfg = sample_config();
        cfg.local_host = "localhost".into();
        cfg.local_port = 23306;
        cfg.remote_host = "db.internal".into();
        cfg.remote_port = 5432;
        let args = super::build_background_args(&cfg);
        assert_eq!(
            args.windows(2)
                .find(|w| w[0] == "-L")
                .map(|w| w[1].as_str()),
            Some("localhost:23306:db.internal:5432")
        );
    }
}

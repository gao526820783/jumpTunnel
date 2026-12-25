//! In-process SSH local port forward authenticated by a JumpServer one-shot
//! connection token. Using russh avoids spawning an external ssh/plink process
//! or terminal, so the user never types a JumpServer password or MFA code per
//! database. Each local TCP connection opens its own `direct-tcpip` channel
//! over the same authenticated SSH session (KoKo's `vsReq` path). KoKo only
//! registers `vsReq` after a session channel requests a shell, so a silent
//! session channel is kept alive for the tunnel's lifetime.

use crate::config::TunnelConfig;
use crate::jumpserver::{ConnectToken, JumpServerApiConfig, expire_connection_token};
use russh::ChannelMsg;
use russh::Disconnect;
use russh::client::{self, Config, Handle};
use russh::keys::PublicKeyOrCertificate;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LOG_LINES: usize = 500;
const SHELL_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

struct TokenHandler;

impl client::Handler for TokenHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

fn push_log(log: &Arc<Mutex<VecDeque<String>>>, line: impl Into<String>) {
    let mut guard = log.lock().unwrap();
    if guard.len() >= MAX_LOG_LINES {
        guard.pop_front();
    }
    guard.push_back(line.into());
}

/// KoKo writes human-readable errors into the shell channel when it refuses to
/// enter tunnel mode (`No support vscode like requested.`,
/// `not ssh asset connection token`, ...). Convert them into actionable errors
/// instead of letting the user hit a bare `AdministrativelyProhibited` later.
fn classify_shell_rejection(text: &str, closed: bool) -> Result<(), String> {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("no support vscode like requested") {
        return Err(
            "JumpServer 服务端未开启 KoKo 端口转发：请在服务器 /opt/jumpserver/config/config.txt 添加 ENABLE_LOCAL_PORT_FORWARD=true 与 ENABLE_VSCODE_SUPPORT=true，执行 ./jmsctl restart，并用 docker exec jms_koko env 确认两项都已生效".into(),
        );
    }
    if lower.contains("not ssh asset connection token") {
        return Err(
            "连接令牌不是 SSH 资产令牌：KoKo 只能借可 SSH 的 Linux 主机做端口转发，请把「资产 IP/ID」改成 Linux/SSH 资产，数据库地址填在「远端目标」".into(),
        );
    }
    if lower.contains("not found ctx id") {
        return Err("JumpServer 未识别到连接令牌会话（not found ctx id），请重新启动隧道".into());
    }
    if closed {
        if trimmed.is_empty() {
            return Err(
                "JumpServer 建立隧道会话后立即关闭了连接：通常是因为 KoKo 未开启 ENABLE_LOCAL_PORT_FORWARD / ENABLE_VSCODE_SUPPORT，或连接令牌无法登录目标资产".into(),
            );
        }
        return Err(format!("JumpServer 拒绝建立隧道会话: {trimmed}"));
    }
    Ok(())
}

/// Opens the silent session channel KoKo needs before it accepts `direct-tcpip`,
/// then watches its first output so server-side refusals surface immediately.
async fn open_tunnel_session(
    ssh: &Arc<Handle<TokenHandler>>,
) -> Result<russh::Channel<client::Msg>, String> {
    let mut shell = ssh
        .channel_open_session()
        .await
        .map_err(|err| format!("打开 JumpServer 资产会话失败: {err}"))?;
    shell
        .request_shell(false)
        .await
        .map_err(|err| format!("请求 JumpServer 资产会话失败: {err}"))?;
    let deadline = tokio::time::Instant::now() + SHELL_PROBE_TIMEOUT;
    let mut text = String::new();
    let mut closed = false;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, shell.wait()).await {
            Err(_) => break,
            Ok(None) => {
                closed = true;
                break;
            }
            Ok(Some(ChannelMsg::Data { data }))
            | Ok(Some(ChannelMsg::ExtendedData { data, .. })) => {
                text.push_str(&String::from_utf8_lossy(&data));
                if text.len() > 2048 {
                    text.truncate(2048);
                }
                classify_shell_rejection(&text, false)?;
            }
            Ok(Some(ChannelMsg::Eof)) | Ok(Some(ChannelMsg::Close)) => {
                closed = true;
                break;
            }
            Ok(Some(_)) => {}
        }
    }
    classify_shell_rejection(&text, closed)?;
    Ok(shell)
}

async fn forward_one(
    ssh: Arc<Handle<TokenHandler>>,
    mut local: TcpStream,
    peer: std::net::SocketAddr,
    remote_host: String,
    remote_port: u32,
    log: Arc<Mutex<VecDeque<String>>>,
    mut stop: watch::Receiver<bool>,
) {
    let opened = tokio::time::timeout(
        Duration::from_secs(10),
        ssh.channel_open_direct_tcpip(
            remote_host.clone(),
            remote_port,
            peer.ip().to_string(),
            peer.port() as u32,
        ),
    )
    .await;
    let channel = match opened {
        Ok(Ok(channel)) => channel,
        Ok(Err(err)) => {
            let msg = err.to_string();
            if msg.contains("AdministrativelyProhibited") {
                push_log(
                    &log,
                    "打开转发通道失败: JumpServer 拒绝端口转发（AdministrativelyProhibited），请确认服务器已开启 ENABLE_LOCAL_PORT_FORWARD 与 ENABLE_VSCODE_SUPPORT 并重启 KoKo",
                );
            } else if msg.contains("ConnectFailed") {
                push_log(
                    &log,
                    format!(
                        "跳板资产无法连接远端目标 {remote_host}:{remote_port}：请换一台能访问该地址的 Linux 资产，或检查目标安全组/白名单"
                    ),
                );
            } else {
                push_log(&log, format!("打开转发通道失败: {err}"));
            }
            return;
        }
        Err(_) => {
            push_log(
                &log,
                format!(
                    "连接远端目标 {remote_host}:{remote_port} 超时：跳板资产访问不到该地址，请换一台能连通的 Linux 资产，或检查安全组/白名单"
                ),
            );
            return;
        }
    };
    let mut remote = channel.into_stream();
    tokio::select! {
        _ = copy_bidirectional(&mut local, &mut remote) => {}
        _ = stop.changed() => {}
    }
}

#[derive(Debug)]
pub struct JsTokenTunnel {
    stop_tx: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
    exited: Arc<AtomicBool>,
    exit_reason: Arc<Mutex<String>>,
    log: Arc<Mutex<VecDeque<String>>>,
    api: JumpServerApiConfig,
    token_id: String,
}

impl JsTokenTunnel {
    /// Connects to KoKo with `JMS-<token id>` / `token.value` and starts
    /// listening on `cfg.local_host:cfg.local_port`.
    pub fn start(
        cfg: &TunnelConfig,
        token: &ConnectToken,
        api: &JumpServerApiConfig,
    ) -> io::Result<Self> {
        if crate::probe::is_port_in_use(&cfg.local_host, cfg.local_port) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "local port {}:{} is already in use; choose another port",
                    cfg.local_host, cfg.local_port
                ),
            ));
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        let log: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let exited = Arc::new(AtomicBool::new(false));
        let exit_reason: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let (ready_tx, ready_rx) = std_mpsc::channel::<Result<(), String>>();

        let host = cfg.jump_host.clone();
        let port = cfg.jump_port;
        let local_host = cfg.local_host.clone();
        let local_port = cfg.local_port;
        let remote_host = cfg.remote_host.clone();
        let remote_port = cfg.remote_port;
        let username = token.ssh_username();
        let password = token.value.clone();
        let log_thread = Arc::clone(&log);
        let exited_thread = Arc::clone(&exited);
        let reason_thread = Arc::clone(&exit_reason);

        let thread = thread::spawn(move || {
            let log_result = Arc::clone(&log_thread);
            let ready_tx_inner = ready_tx.clone();
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(format!("创建异步运行时失败: {err}")));
                    *reason_thread.lock().unwrap() = format!("创建异步运行时失败: {err}");
                    exited_thread.store(true, Ordering::Release);
                    return;
                }
            };
            let result = runtime.block_on(async move {
                let ssh_config = Config {
                    nodelay: true,
                    ..Default::default()
                };
                let handler = TokenHandler;
                let mut ssh = client::connect(Arc::new(ssh_config), (host.as_str(), port), handler)
                    .await
                    .map_err(|err| format!("连接 JumpServer 失败: {err}"))?;
                let auth = ssh
                    .authenticate_password(username, password)
                    .await
                    .map_err(|err| format!("连接令牌认证失败: {err}"))?;
                if !auth.success() {
                    return Err("连接令牌被 JumpServer 拒绝（可能已过期或资产账号不匹配）".into());
                }
                push_log(&log_result, "已通过连接令牌认证 JumpServer");
                let listener = TcpListener::bind((local_host.as_str(), local_port))
                    .await
                    .map_err(|err| format!("监听本地端口 {local_port} 失败: {err}"))?;
                let ssh = Arc::new(ssh);
                // KoKo's DirectTCPIPChannelHandler rejects every direct-tcpip
                // channel (AdministrativelyProhibited) unless `vsReq` was
                // registered by SessionHandler -> proxyTokenInfo, which only
                // happens after a session channel requests a shell.
                let shell = open_tunnel_session(&ssh).await?;
                push_log(&log_result, "已建立 KoKo 隧道会话（vsReq）");
                // Drain the shell for the tunnel's lifetime: dropping it closes
                // the session and KoKo immediately unregisters `vsReq`.
                let (shell_closed_tx, mut shell_closed_rx) = watch::channel(false);
                tokio::spawn(async move {
                    let mut shell = shell;
                    while let Some(msg) = shell.wait().await {
                        if matches!(msg, ChannelMsg::Close | ChannelMsg::Eof) {
                            break;
                        }
                    }
                    let _ = shell_closed_tx.send(true);
                });
                push_log(
                    &log_result,
                    format!("本地转发已就绪 127.0.0.1:{local_port} -> {remote_host}:{remote_port}"),
                );
                let _ = ready_tx_inner.send(Ok(()));

                let mut stop_rx = stop_rx;
                loop {
                    tokio::select! {
                        _ = stop_rx.changed() => break,
                        _ = shell_closed_rx.changed() => {
                            return Err("JumpServer 资产会话已断开（连接令牌可能已过期或权限被收回）".into());
                        }
                        accepted = listener.accept() => {
                            let (local, peer) = match accepted {
                                Ok(pair) => pair,
                                Err(err) => {
                                    push_log(&log_result, format!("接受本地连接失败: {err}"));
                                    continue;
                                }
                            };
                            let ssh = Arc::clone(&ssh);
                            let target_host = remote_host.clone();
                            let log = Arc::clone(&log_result);
                            let child_stop = stop_rx.clone();
                            tokio::spawn(forward_one(
                                ssh, local, peer, target_host, remote_port as u32, log, child_stop,
                            ));
                        }
                    }
                }
                let _ = ssh
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
                push_log(&log_result, "连接令牌会话已关闭");
                Ok::<(), String>(())
            });
            if let Err(err) = &result {
                push_log(&log_thread, err.clone());
                let _ = ready_tx.send(Err(err.clone()));
                *reason_thread.lock().unwrap() = err.clone();
            }
            exited_thread.store(true, Ordering::Release);
        });

        match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                stop_tx,
                thread: Some(thread),
                exited,
                exit_reason,
                log,
                api: api.clone(),
                token_id: token.id.clone(),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(io::Error::other(err))
            }
            Err(err) => {
                let _ = stop_tx.send(true);
                let _ = thread.join();
                Err(io::Error::other(format!(
                    "JumpServer 隧道启动超时（{} 秒）: {err}",
                    READY_TIMEOUT.as_secs()
                )))
            }
        }
    }

    pub fn logs(&self) -> Vec<String> {
        self.log.lock().unwrap().iter().cloned().collect()
    }

    pub fn poll_exit(&self) -> Option<String> {
        if self.exited.load(Ordering::Acquire) {
            Some(self.exit_reason.lock().unwrap().clone())
        } else {
            None
        }
    }

    pub fn stop(&mut self) -> io::Result<()> {
        let _ = self.stop_tx.send(true);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if let Err(err) = expire_connection_token(&self.api, &self.token_id) {
            push_log(&self.log, format!("失效连接令牌失败: {err}"));
        } else {
            push_log(&self.log, "连接令牌已失效");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProxyKind, TunnelMode};
    use russh::server::{self, Auth, ChannelOpenHandle, Msg as ServerMsg, Server as _, Session};
    use russh::{Channel, ChannelId, ChannelOpenFailure};
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Mutex as AsyncMutex;

    const TEST_HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACBDOHZdLr+4xNZpic88wJ0uVuGl1GTBi+rNIKBUMcbQKQAAAJh3mof1d5qH
9QAAAAtzc2gtZWQyNTUxOQAAACBDOHZdLr+4xNZpic88wJ0uVuGl1GTBi+rNIKBUMcbQKQ
AAAEAiyfi0/f5XE6w8xM+AfMTPXz/IS0DikYL8HVJL40ty1UM4dl0uv7jE1mmJzzzAnS5W
4aXUZMGL6s0goFQxxtApAAAAFWdhNTI2QERFU0tUT1AtTExCT0tBSQ==
-----END OPENSSH PRIVATE KEY-----";

    type Upstreams = Arc<AsyncMutex<HashMap<ChannelId, tokio::net::tcp::OwnedWriteHalf>>>;

    #[derive(Clone)]
    struct MockKoko {
        upstreams: Upstreams,
        session_opened: Arc<AtomicBool>,
        shell_opened: Arc<AtomicBool>,
        vscode_supported: bool,
    }

    impl server::Server for MockKoko {
        type Handler = Self;

        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl server::Handler for MockKoko {
        type Error = russh::Error;

        async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
            if user == "JMS-tok-1" && password == "tok-secret" {
                Ok(Auth::Accept)
            } else {
                Ok(Auth::reject())
            }
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<ServerMsg>,
            reply: ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.session_opened.store(true, Ordering::Release);
            reply.accept().await;
            Ok(())
        }

        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if self.vscode_supported {
                self.shell_opened.store(true, Ordering::Release);
            } else {
                let _ = session.data(channel, "No support vscode like requested.\n");
                let _ = session.close(channel);
            }
            Ok(())
        }

        async fn channel_open_direct_tcpip(
            &mut self,
            channel: Channel<ServerMsg>,
            host: &str,
            port: u32,
            _: &str,
            _: u32,
            reply: ChannelOpenHandle,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if !self.session_opened.load(Ordering::Acquire)
                || !self.shell_opened.load(Ordering::Acquire)
            {
                reply
                    .reject(ChannelOpenFailure::AdministrativelyProhibited)
                    .await;
                return Ok(());
            }
            let upstream = TcpStream::connect((host, port as u16))
                .await
                .map_err(|_| russh::Error::Disconnect)?;
            reply.accept().await;
            let (mut reader, writer) = upstream.into_split();
            self.upstreams.lock().await.insert(channel.id(), writer);
            let handle = session.handle();
            let id = channel.id();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if handle.data(id, buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
                let _ = handle.eof(id).await;
            });
            Ok(())
        }

        async fn data(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            if let Some(writer) = self.upstreams.lock().await.get_mut(&channel) {
                let _ = writer.write_all(data).await;
            }
            Ok(())
        }

        async fn channel_close(
            &mut self,
            channel: ChannelId,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.upstreams.lock().await.remove(&channel);
            Ok(())
        }
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn token_tunnel_forwards_multiple_local_connections() {
        let echo_port = free_port();
        let ssh_port = free_port();
        let local_port = free_port();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let server_task = runtime.spawn(async move {
            let echo = TcpListener::bind(("127.0.0.1", echo_port)).await.unwrap();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = echo.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 256];
                        while let Ok(n) = sock.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            if sock.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            });

            let cfg = russh::server::Config {
                keys: vec![russh::keys::PrivateKey::from_openssh(TEST_HOST_KEY).unwrap()],
                auth_rejection_time_initial: Some(Duration::from_millis(0)),
                ..Default::default()
            };
            let socket = TcpListener::bind(("127.0.0.1", ssh_port)).await.unwrap();
            let mut handler = MockKoko {
                upstreams: Arc::new(AsyncMutex::new(HashMap::new())),
                session_opened: Arc::new(AtomicBool::new(false)),
                shell_opened: Arc::new(AtomicBool::new(false)),
                vscode_supported: true,
            };
            handler.run_on_socket(Arc::new(cfg), &socket).await.unwrap();
        });

        let cfg = TunnelConfig {
            id: "js-token".into(),
            name: "JS 令牌隧道".into(),
            mode: TunnelMode::Background,
            proxy: ProxyKind::JumpServer,
            local_host: "127.0.0.1".into(),
            local_port,
            jump_host: "127.0.0.1".into(),
            jump_port: ssh_port,
            jump_user: String::new(),
            target_host: "asset-uuid".into(),
            target_port: 22,
            target_user: String::new(),
            remote_host: "127.0.0.1".into(),
            remote_port: echo_port,
            extra_args: Vec::new(),
        };
        let token = ConnectToken {
            id: "tok-1".into(),
            value: "tok-secret".into(),
        };
        let api = JumpServerApiConfig::default();
        let mut tunnel = JsTokenTunnel::start(&cfg, &token, &api).unwrap();
        assert!(tunnel.poll_exit().is_none());

        runtime.block_on(async move {
            for msg in ["hello", "world"] {
                let mut sock = TcpStream::connect(("127.0.0.1", local_port)).await.unwrap();
                sock.write_all(msg.as_bytes()).await.unwrap();
                let mut buf = vec![0u8; msg.len()];
                sock.read_exact(&mut buf).await.unwrap();
                assert_eq!(String::from_utf8(buf).unwrap(), msg);
            }
        });
        tunnel.stop().unwrap();
        server_task.abort();
    }

    #[test]
    fn rejects_bad_token() {
        let ssh_port = free_port();
        let local_port = free_port();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let server_task = runtime.spawn(async move {
            let cfg = russh::server::Config {
                keys: vec![russh::keys::PrivateKey::from_openssh(TEST_HOST_KEY).unwrap()],
                auth_rejection_time_initial: Some(Duration::from_millis(0)),
                ..Default::default()
            };
            let socket = TcpListener::bind(("127.0.0.1", ssh_port)).await.unwrap();
            let mut handler = MockKoko {
                upstreams: Arc::new(AsyncMutex::new(HashMap::new())),
                session_opened: Arc::new(AtomicBool::new(false)),
                shell_opened: Arc::new(AtomicBool::new(false)),
                vscode_supported: true,
            };
            handler.run_on_socket(Arc::new(cfg), &socket).await.unwrap();
        });
        let cfg = TunnelConfig {
            id: "js-bad".into(),
            name: "JS 令牌隧道".into(),
            mode: TunnelMode::Background,
            proxy: ProxyKind::JumpServer,
            local_host: "127.0.0.1".into(),
            local_port,
            jump_host: "127.0.0.1".into(),
            jump_port: ssh_port,
            jump_user: String::new(),
            target_host: "asset-uuid".into(),
            target_port: 22,
            target_user: String::new(),
            remote_host: "127.0.0.1".into(),
            remote_port: 22,
            extra_args: Vec::new(),
        };
        let token = ConnectToken {
            id: "tok-1".into(),
            value: "wrong-secret".into(),
        };
        let err = JsTokenTunnel::start(&cfg, &token, &JumpServerApiConfig::default()).unwrap_err();
        assert!(
            err.to_string().contains("连接令牌"),
            "unexpected error: {err}"
        );
        server_task.abort();
    }

    #[test]
    fn reports_disabled_vscode_support_from_koko_shell() {
        let ssh_port = free_port();
        let local_port = free_port();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let server_task = runtime.spawn(async move {
            let cfg = russh::server::Config {
                keys: vec![russh::keys::PrivateKey::from_openssh(TEST_HOST_KEY).unwrap()],
                auth_rejection_time_initial: Some(Duration::from_millis(0)),
                ..Default::default()
            };
            let socket = TcpListener::bind(("127.0.0.1", ssh_port)).await.unwrap();
            let mut handler = MockKoko {
                upstreams: Arc::new(AsyncMutex::new(HashMap::new())),
                session_opened: Arc::new(AtomicBool::new(false)),
                shell_opened: Arc::new(AtomicBool::new(false)),
                vscode_supported: false,
            };
            handler.run_on_socket(Arc::new(cfg), &socket).await.unwrap();
        });
        let cfg = TunnelConfig {
            id: "js-disabled".into(),
            name: "JS 令牌隧道".into(),
            mode: TunnelMode::Background,
            proxy: ProxyKind::JumpServer,
            local_host: "127.0.0.1".into(),
            local_port,
            jump_host: "127.0.0.1".into(),
            jump_port: ssh_port,
            jump_user: String::new(),
            target_host: "asset-uuid".into(),
            target_port: 22,
            target_user: String::new(),
            remote_host: "127.0.0.1".into(),
            remote_port: 22,
            extra_args: Vec::new(),
        };
        let token = ConnectToken {
            id: "tok-1".into(),
            value: "tok-secret".into(),
        };
        let err = JsTokenTunnel::start(&cfg, &token, &JumpServerApiConfig::default()).unwrap_err();
        assert!(
            err.to_string().contains("ENABLE_VSCODE_SUPPORT"),
            "unexpected error: {err}"
        );
        server_task.abort();
    }

    #[test]
    #[ignore = "hits the real JumpServer configured in the user's config.toml"]
    fn real_koko_forward_smoke() {
        let path = crate::config::ConfigFile::default_path().expect("config path");
        let file = crate::config::ConfigFile::load(&path).unwrap();
        let cfg = file.tunnels.first().expect("tunnel").clone();
        let api = file.jumpserver_api.clone();
        let assets = crate::jumpserver::list_assets_by_key(&api).unwrap();
        let asset = crate::jumpserver::pick_asset(&assets, &cfg.target_host).unwrap();
        let accounts = crate::jumpserver::list_accounts_by_key(&api, &asset.id).unwrap();
        let account = accounts
            .iter()
            .find(|a| a.username == cfg.target_user || a.alias == cfg.target_user)
            .expect("account");
        let alias = if account.alias.is_empty() {
            account.username.clone()
        } else {
            account.alias.clone()
        };
        let token = crate::jumpserver::create_connection_token(&api, &asset.id, &alias).unwrap();
        let mut tunnel = JsTokenTunnel::start(&cfg, &token, &api).unwrap();
        for line in tunnel.logs() {
            println!("LOG: {line}");
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut received = 0usize;
        rt.block_on(async {
            let mut sock = TcpStream::connect((cfg.local_host.as_str(), cfg.local_port))
                .await
                .unwrap();
            let mut buf = vec![0u8; 256];
            match tokio::time::timeout(Duration::from_secs(8), sock.read(&mut buf)).await {
                Ok(Ok(n)) => received = n,
                Ok(Err(e)) => println!("READ ERR: {e}"),
                Err(_) => println!("READ TIMEOUT"),
            }
        });
        for line in tunnel.logs() {
            println!("LOG2: {line}");
        }
        tunnel.stop().unwrap();
        assert!(received > 0, "no bytes received through the real tunnel");
    }

    #[test]
    fn classifies_koko_shell_rejections() {
        assert!(
            classify_shell_rejection("No support vscode like requested.\n", true)
                .unwrap_err()
                .contains("ENABLE_LOCAL_PORT_FORWARD")
        );
        assert!(
            classify_shell_rejection("not ssh asset connection token", true)
                .unwrap_err()
                .contains("SSH 资产")
        );
        assert!(
            classify_shell_rejection("Last login: Fri Dec 25\n[ec2-user@host ~]$ ", false).is_ok()
        );
        assert!(classify_shell_rejection("", false).is_ok());
        assert!(classify_shell_rejection("", true).is_err());
    }
}

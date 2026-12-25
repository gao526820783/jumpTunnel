use crate::command::build_background_args;
use crate::config::TunnelConfig;
use crate::js_tunnel::JsTokenTunnel;
use crate::jumpserver::{ConnectToken, JumpServerApiConfig};
use crate::probe;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_LOG_LINES: usize = 500;
const START_GRACE: Duration = Duration::from_millis(300);
const STOP_WAIT_TIMEOUT: Duration = Duration::from_millis(2000);

#[cfg(unix)]
unsafe extern "C" {
    fn killpg(pgrp: i32, sig: i32) -> i32;
}

pub trait SshSpawner: Send + Sync {
    fn spawn(&self, program: &str, args: &[String]) -> io::Result<Child>;
}

pub struct SystemSpawner;

impl SshSpawner for SystemSpawner {
    fn spawn(&self, program: &str, args: &[String]) -> io::Result<Child> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd.spawn()
    }
}

#[derive(Debug)]
pub struct TunnelHandle {
    backend: TunnelBackend,
    log: Arc<Mutex<VecDeque<String>>>,
}

#[derive(Debug)]
enum TunnelBackend {
    Child(Child),
    Token(JsTokenTunnel),
}

impl TunnelHandle {
    pub fn start_js_token(
        config: &TunnelConfig,
        token: &ConnectToken,
        api: &JumpServerApiConfig,
    ) -> io::Result<Self> {
        let tunnel = JsTokenTunnel::start(config, token, api)?;
        Ok(Self {
            backend: TunnelBackend::Token(tunnel),
            log: Arc::new(Mutex::new(VecDeque::new())),
        })
    }

    pub fn start(config: &TunnelConfig, spawner: &dyn SshSpawner) -> io::Result<Self> {
        if probe::is_port_in_use(&config.local_host, config.local_port) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "local port {}:{} is already in use; choose another port",
                    config.local_host, config.local_port
                ),
            ));
        }

        let args = build_background_args(config);
        let mut child = spawner.spawn("ssh", &args)?;
        let log = Arc::new(Mutex::new(VecDeque::new()));
        drop([
            spawn_log_reader(child.stdout.take(), Arc::clone(&log)),
            spawn_log_reader(child.stderr.take(), Arc::clone(&log)),
        ]);

        let deadline = Instant::now() + START_GRACE;
        loop {
            if let Some(status) = child.try_wait()? {
                thread::sleep(Duration::from_millis(50));
                let last = log.lock().unwrap().back().cloned().unwrap_or_default();
                return Err(io::Error::other(format!(
                    "ssh exited immediately with status {status}: {last}"
                )));
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        Ok(Self {
            backend: TunnelBackend::Child(child),
            log,
        })
    }

    pub fn logs(&self) -> Vec<String> {
        match &self.backend {
            TunnelBackend::Child(_) => self.log.lock().unwrap().iter().cloned().collect(),
            TunnelBackend::Token(tunnel) => tunnel.logs(),
        }
    }

    /// Non-blocking poll for tunnel exit, used by the GUI runtime.
    pub fn try_wait(&mut self) -> io::Result<Option<String>> {
        match &mut self.backend {
            TunnelBackend::Child(child) => Ok(child.try_wait()?.map(|status| status.to_string())),
            TunnelBackend::Token(tunnel) => Ok(tunnel.poll_exit()),
        }
    }

    /// Bounded reap of the direct child; never blocks the GUI thread forever.
    fn wait_for_exit(child: &mut Child, timeout: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            if child.try_wait()?.is_some() {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn stop(&mut self) -> io::Result<()> {
        let TunnelBackend::Child(child) = &mut self.backend else {
            let TunnelBackend::Token(tunnel) = &mut self.backend else {
                unreachable!()
            };
            return tunnel.stop().map_err(io::Error::other);
        };
        let pid = child.id();
        #[cfg(windows)]
        {
            // taskkill 可能失败（例如进程已退出），此时不能直接返回而跳过 child.wait()。
            let taskkill = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .output();
            if !Self::wait_for_exit(child, Duration::from_millis(100))?
                && let Err(err) = child.kill()
                && err.kind() != io::ErrorKind::InvalidInput
            {
                return Err(err);
            }
            if !Self::wait_for_exit(child, STOP_WAIT_TIMEOUT)? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("进程 {pid} 停止超时"),
                ));
            }
            if let Ok(output) = taskkill
                && !output.status.success()
            {
                let already_exited = child.try_wait()?.is_some();
                if !already_exited {
                    // 进程已被 fallback kill 回收，taskkill 的失败信息仅作诊断。
                    let _ = String::from_utf8_lossy(&output.stderr);
                }
            }
            child.wait()?;
            Ok(())
        }
        #[cfg(unix)]
        {
            const SIGTERM: i32 = 15;
            const SIGKILL: i32 = 9;
            const ESRCH: i32 = 3; // Linux / macOS
            const TERM_GRACE: Duration = Duration::from_millis(300);

            let pgrp = pid as i32;
            let mut signal_error: Option<io::Error> = None;
            unsafe {
                if killpg(pgrp, SIGTERM) != 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(ESRCH) {
                        signal_error = Some(err);
                    }
                }
            }
            if !Self::wait_for_exit(child, TERM_GRACE)? {
                unsafe {
                    if killpg(pgrp, SIGKILL) != 0 {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() != Some(ESRCH) && signal_error.is_none() {
                            signal_error = Some(err);
                        }
                    }
                }
                if !Self::wait_for_exit(child, STOP_WAIT_TIMEOUT)? {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("进程 {pid} 停止超时"),
                    ));
                }
            }
            child.wait()?;
            if let Some(err) = signal_error {
                return Err(err);
            }
            Ok(())
        }
    }
}

fn spawn_log_reader<R: Read + Send + 'static>(
    reader: Option<R>,
    log: Arc<Mutex<VecDeque<String>>>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let Some(reader) = reader else { return };
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            let mut guard = log.lock().unwrap();
            if guard.len() >= MAX_LOG_LINES {
                guard.pop_front();
            }
            guard.push_back(line);
        }
    })
}

#[cfg(test)]
mod tests {
    use crate::config::{TunnelConfig, TunnelMode};
    use std::fs;
    use std::io;
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "jump-process-test-{}-{}-{}",
                label,
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        #[cfg(windows)]
        let (file, content) = (
            dir.join(format!("{name}.bat")),
            format!("@echo off\n{body}\n"),
        );
        #[cfg(unix)]
        let (file, content) = (
            dir.join(format!("{name}.sh")),
            format!("#!/bin/sh\n{body}\n"),
        );
        fs::write(&file, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        file
    }

    struct ScriptSpawner {
        script: PathBuf,
        heartbeat: PathBuf,
        calls: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl ScriptSpawner {
        fn new(script: PathBuf, heartbeat: PathBuf) -> Self {
            Self {
                script,
                heartbeat,
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl super::SshSpawner for ScriptSpawner {
        fn spawn(&self, program: &str, args: &[String]) -> io::Result<Child> {
            let mut call = vec![program.to_string()];
            call.extend_from_slice(args);
            self.calls.lock().unwrap().push(call);

            #[cfg(windows)]
            let mut cmd = {
                let mut c = Command::new("cmd");
                c.args(["/c", &self.script.to_string_lossy()]);
                c
            };
            #[cfg(unix)]
            let mut cmd = {
                let mut c = Command::new("sh");
                c.arg(&self.script);
                c
            };
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .env("JUMP_TEST_HEARTBEAT", &self.heartbeat);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                cmd.process_group(0);
            }
            cmd.spawn()
        }
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn sample_config(port: u16) -> TunnelConfig {
        TunnelConfig {
            id: "test-tunnel".into(),
            name: "fake ssh".into(),
            mode: TunnelMode::Background,
            proxy: crate::config::ProxyKind::Ssh,
            local_host: "127.0.0.1".into(),
            local_port: port,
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

    fn wait_for(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        predicate()
    }

    #[test]
    fn start_returns_handle_and_captures_log() {
        let tmp = TempDir::new("start_log");
        #[cfg(windows)]
        let body = "echo fake-ssh-stdout\necho fake-ssh-stderr 1>&2\nping -n 30 127.0.0.1 >nul\n";
        #[cfg(unix)]
        let body = "echo fake-ssh-stdout\necho fake-ssh-stderr >&2\nsleep 30\n";
        let script = write_script(tmp.path(), "fake_ssh", body);
        let spawner = ScriptSpawner::new(script, tmp.path().join("heartbeat.txt"));
        let port = free_port();
        let cfg = sample_config(port);

        let mut handle = super::TunnelHandle::start(&cfg, &spawner).unwrap();
        assert!(
            wait_for(
                || {
                    let logs = handle.logs();
                    logs.iter().any(|l| l.contains("fake-ssh-stdout"))
                        && logs.iter().any(|l| l.contains("fake-ssh-stderr"))
                },
                Duration::from_secs(3)
            ),
            "expected both stdout and stderr in logs, got {:?}",
            handle.logs()
        );
        let calls = spawner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0][0], "ssh");
        assert!(calls[0].contains(&format!("127.0.0.1:{port}:127.0.0.1:3306")));

        handle.stop().unwrap();
    }

    #[test]
    fn stop_kills_process_tree() {
        let tmp = TempDir::new("stop_tree");
        #[cfg(windows)]
        let body = "if \"%1\"==\"child\" goto child\necho ready\nstart /B cmd /c \"%~f0\" child\nping -n 60 127.0.0.1 >nul\nexit /b\n:child\nfor /L %%i in (1,1,600) do (\n echo tick>> \"%JUMP_TEST_HEARTBEAT%\"\n ping -n 2 127.0.0.1 >nul\n)\n";
        #[cfg(unix)]
        let body = "echo ready\n(\n while :; do\n  echo tick >> \"$JUMP_TEST_HEARTBEAT\"\n  sleep 0.1\n done\n) &\nwait\n";
        let script = write_script(tmp.path(), "fake_ssh_tree", body);
        let heartbeat = tmp.path().join("heartbeat.txt");
        let spawner = ScriptSpawner::new(script, heartbeat.clone());
        let cfg = sample_config(free_port());

        let mut handle = super::TunnelHandle::start(&cfg, &spawner).unwrap();
        assert!(
            wait_for(
                || fs::read_to_string(&heartbeat).is_ok_and(|s| s.contains("tick")),
                Duration::from_secs(3)
            ),
            "child process did not start"
        );

        handle.stop().unwrap();
        let before = fs::read_to_string(&heartbeat).unwrap_or_default();
        std::thread::sleep(Duration::from_millis(500));
        let after = fs::read_to_string(&heartbeat).unwrap_or_default();
        assert_eq!(
            after, before,
            "child process kept writing after stop; process tree was not killed"
        );
    }

    #[test]
    fn start_rejects_busy_port() {
        let tmp = TempDir::new("busy_port");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = write_script(tmp.path(), "unused", "exit /b 0\n");
        let spawner = ScriptSpawner::new(script, tmp.path().join("heartbeat.txt"));
        let cfg = sample_config(port);

        let err = super::TunnelHandle::start(&cfg, &spawner).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(err.to_string().contains("already in use"), "{err}");
        assert!(
            spawner.calls().is_empty(),
            "spawn must not run on busy port"
        );
    }

    #[test]
    fn stop_after_process_already_exited_succeeds() {
        let tmp = TempDir::new("stop_after_exit");
        #[cfg(windows)]
        let body = "ping -n 3 127.0.0.1 >nul\nexit /b 0\n";
        #[cfg(unix)]
        let body = "sleep 0.5\nexit 0\n";
        let script = write_script(tmp.path(), "fake_ssh_short", body);
        let spawner = ScriptSpawner::new(script, tmp.path().join("heartbeat.txt"));
        let cfg = sample_config(free_port());

        let mut handle = super::TunnelHandle::start(&cfg, &spawner).unwrap();
        assert!(
            wait_for(
                || matches!(handle.try_wait(), Ok(Some(_))),
                Duration::from_secs(5)
            ),
            "fake ssh did not exit before stop"
        );
        handle.stop().unwrap();
    }

    #[test]
    fn immediate_exit_returns_error() {
        let tmp = TempDir::new("immediate_exit");
        #[cfg(windows)]
        let body = "echo fatal: authentication failed 1>&2\nexit /b 255\n";
        #[cfg(unix)]
        let body = "echo fatal: authentication failed >&2\nexit 255\n";
        let script = write_script(tmp.path(), "fake_ssh_fail", body);
        let spawner = ScriptSpawner::new(script, tmp.path().join("heartbeat.txt"));
        let cfg = sample_config(free_port());

        let err = super::TunnelHandle::start(&cfg, &spawner).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("exited"), "{msg}");
        assert!(msg.contains("fatal: authentication failed"), "{msg}");
    }
}

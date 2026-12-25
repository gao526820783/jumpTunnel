# 实施计划 — Jump Tunnel Manager

依据 `DESIGN.md`。每个任务 2–5 分钟，严格 RED → GREEN → REFACTOR → 提交。
依赖渐进引入：前 8 个任务只依赖 `serde/toml/dirs/thiserror`，保证测试循环秒级；GUI 依赖留到最后。

## 任务 1：初始化 Cargo 项目与干净基线
- 文件路径：`Cargo.toml`、`src/main.rs`、`.gitignore`
- 要做的：
  - `Cargo.toml`：`edition = "2024"`，依赖仅 `serde = { version = "1", features = ["derive"] }`、`toml = "0.9"`、`dirs = "6"`、`thiserror = "2"`。
  - `src/main.rs`：`fn main() { println!("jump-tunnel"); }`
  - `.gitignore`：`/target`、`*.log`
- 验证：`cargo test` 通过（0 tests），`cargo build` 成功，`git status` 干净基线。

## 任务 2：TunnelConfig 数据结构与字段校验（TDD）
- 文件路径：`src/config.rs`
- 要做的：
  - 定义 `TunnelMode { Background, Terminal }`（serde 小写重命名）与 `TunnelConfig { id, name, mode, local_host, local_port, jump_host, jump_port, jump_user, target_host, target_port, target_user, remote_host, remote_port, extra_args }`，全部 `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]`。
  - `TunnelConfig::validate(&self) -> Result<(), ConfigError>`：所有端口 ∈ 1..=65535；`jump_host`/`target_host`/`jump_user`/`target_user`/`name` 非空；`local_host` 只允许 `127.0.0.1` 或 `localhost`。
  - 先写测试：`valid_config_passes`、`rejects_zero_port`、`rejects_empty_host`、`rejects_non_loopback_local_host`、`mode_serde_lowercase`。
- 验证：`cargo test config::tests` 先 RED（未实现），补实现后全 GREEN。

## 任务 3：配置持久化与默认路径（TDD）
- 文件路径：`src/config.rs`
- 要做的：
  - `ConfigFile { version: u32, tunnels: Vec<TunnelConfig> }`，实现 `ConfigFile::default_path() -> Option<PathBuf>`（Windows `%APPDATA%/jump-tunnel/config.toml`；macOS `~/Library/Application Support/jump-tunnel/config.toml`；其他平台 `~/.config/jump-tunnel/config.toml`）。
  - `ConfigFile::load(path: &Path) -> Result<Self, ConfigError>`：文件不存在返回默认空列表；损坏 TOML 返回 `ConfigError::Parse(String)`。
  - `ConfigFile::save(&self, path: &Path) -> Result<(), ConfigError>`：自动创建父目录，原子写（写临时文件后 rename）。
  - 先写测试：`round_trip`、`missing_file_is_empty`、`corrupt_toml_returns_parse_error`、`save_creates_parent_dir`、`default_path_uses_app_data`。
- 验证：`cargo test config::tests` 全 GREEN。

## 任务 4：后台模式 ssh 参数构造（TDD）
- 文件路径：`src/command.rs`
- 要做的：
  - `build_background_args(config: &TunnelConfig) -> Vec<String>`，精确顺序：
    `-N`, `-o BatchMode=yes`, `-o ExitOnForwardFailure=yes`, `-o ServerAliveInterval=30`, `-o ServerAliveCountMax=3`,
    `-L <local_host>:<local_port>:<remote_host>:<remote_port>`,
    `-J <jump_user>@<jump_host>:<jump_port>`,
    `-p <target_port>`, `<target_user>@<target_host>`,
    最后追加 `extra_args`。
  - 先写测试：`exact_args_for_two_hop`、`extra_args_appended`、`no_password_in_args`、`custom_remote_target`。
- 验证：`cargo test command::tests` 全 GREEN。

## 任务 5：终端模式命令构造与转义（TDD）
- 文件路径：`src/terminal.rs`
- 要做的：
  - `build_ssh_command_string(config: &TunnelConfig) -> String`：与任务 4 等价但**不带** `BatchMode=yes`，参数用 POSIX 单引号安全转义（`'` → `'\''`）。
  - `enum TerminalKind { Windows, MacOs }` + `build_launcher(kind, config) -> (String, Vec<String>)`：
    - Windows: `("wt.exe", vec!["new-tab", "--", "ssh", ...args])`（单引号转义不适用 Windows，Windows 分支用参数数组直接传，无需 shell 拼接）
    - MacOs: `("osascript", vec!["-e", "tell application \"Terminal\" to do script \"<escaped>\"" ])`
  - 先写测试：`ssh_command_string_contains_two_hops`、`no_batch_mode`、`posix_quote_special_chars`、`windows_launcher_uses_wt`、`macos_launcher_uses_osascript`。
- 验证：`cargo test terminal::tests` 全 GREEN。

## 任务 6：本地端口检测（TDD）
- 文件路径：`src/probe.rs`
- 要做的：
  - `is_port_in_use(host: &str, port: u16) -> bool`：尝试 `TcpListener::bind((host, port))`，成功说明空闲（丢弃 listener 后返回 false），失败返回 true。
  - `is_tunnel_listening(host: &str, port: u16, timeout: Duration) -> bool`：`TcpStream::connect_timeout`。
  - 先写测试：`binds_ephemeral_port_then_reports_free`、`held_listener_reports_in_use`、`connect_to_listener_succeeds`、`connect_to_closed_port_fails`。
- 验证：`cargo test probe::tests` 全 GREEN。

## 任务 7：后台进程启停与日志采集（TDD + fake ssh）
- 文件路径：`src/process.rs`
- 要做的：
  - `trait SshSpawner: Send + Sync { fn spawn(&self, program: &str, args: &[String]) -> io::Result<Child>; }`，生产实现用 `Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()`；测试注入 fake spawner。
  - `TunnelHandle { child: Child, log: Arc<Mutex<VecDeque<String>>>, config_id: String }`，`start` 前调用 `probe::is_port_in_use` 拦截占用；后台线程读 stdout/stderr 写入有界日志（上限 500 行）。
  - `stop(&mut self) -> io::Result<()>`：Windows 执行 `taskkill /PID <pid> /T /F`；Unix 用 `libc`/`std` 进程组信号（启动前 `process_group(0)` 需 `std::os::unix::process::CommandExt`，Windows 不需要）；随后 `child.wait()`。
  - 先写测试（fake ssh 脚本，Windows `.bat` / Unix `.sh`）：`start_returns_handle_and_captures_log`、`stop_kills_process_tree`、`start_rejects_busy_port`、`immediate_exit_returns_error`。
- 验证：`cargo test process::tests` 全 GREEN。

## 任务 8：开机自启抽象（TDD）
- 文件路径：`src/autostart.rs`（引入 `auto-launch`）
- 要做的：
  - `trait AutoStart: Send + Sync { fn is_enabled(&self) -> bool; fn set_enabled(&self, enabled: bool) -> Result<(), String>; }`
  - `SystemAutoStart` 实现调用 `auto_launch::AutoLaunchBuilder::new().set_app_name("jump-tunnel").set_app_path(<current_exe>).build()` 的 `is_enabled()` / `enable()` / `disable()`。
  - `fn sync_autostart(manager: &dyn AutoStart, enabled: bool) -> Result<bool, String>`：仅当状态不一致时调用注册/注销，返回最终状态。
  - 先写测试：`sync_skips_when_already_matching`、`sync_enables_when_disabled`、`sync_disables_when_enabled`（用 `FakeAutoStart`）。
- 验证：`cargo test autostart::tests` 全 GREEN。

## 任务 9a：eframe 主窗口与隧道管理交互
- 文件路径：`Cargo.toml`（引入 `eframe = "0.32.3"`）、`src/app.rs`、`src/main.rs`
- 要做的：
  - `JumpApp` 实现 `eframe::App`：左侧隧道列表（名称 + 状态徽标 + 启停按钮）；右侧表单（全部 `TunnelConfig` 字段 + 模式单选 + extra_args）、「新建/保存/删除」、日志区（ScrollView）、「复制连接信息」（`egui::ClipboardManager`，输出 `127.0.0.1:<local_port>` 及 MySQL 主机/端口提示）。
  - 启动时调用 `ConfigFile::load(default_path)`；保存时调用 `ConfigFile::save`。
  - `TunnelRuntime` 按 id 管理 `TunnelHandle` 与终端模式状态；`update()` 里非阻塞轮询日志与进程退出状态，终端模式用 `probe::is_tunnel_listening` 判定状态。
  - 状态切换逻辑抽成纯函数 `fn status_label(...) -> &'static str` 并写测试。
- 验证：`cargo test` 全 GREEN，`cargo build` 成功，Windows 本机启动窗口无 panic。

## 任务 9b：托盘常驻与开机自启开关
- 文件路径：`Cargo.toml`（引入 `tray-icon = "0.24"`）、`src/tray.rs`、`src/app.rs`
- 要做的：
  - `TrayController` 用 `tray_icon::TrayIconBuilder` 创建托盘图标，菜单包含「显示/隐藏窗口」、每个隧道的「启动/停止」、「开机自启」勾选、「退出」。
  - `TrayIconEvent::set_event_handler` 将事件转入 `std::sync::mpsc::channel`，`JumpApp::update()` 中 `try_recv()` 非阻塞消费；关闭窗口时隐藏而非退出，托盘「退出」才 `ctx.request_close()`。
  - 开机自启勾选调用 `autostart::sync_autostart`。
  - 托盘菜单构建（给定隧道列表与状态）抽成纯函数并写测试，避免测试触碰系统托盘。
- 验证：`cargo test` 全 GREEN，`cargo build` 成功，Windows 实机验证托盘显隐与启停。

## 任务 10：代码评审与收尾验证
- 文件路径：全项目
- 要做的：运行 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all`；对照 `DESIGN.md` 做规格符合度与代码质量两段式评审；用 fake ssh 脚本做一次真实进程启停冒烟。
- 验证：三项检查全通过，无 Critical 级问题；git 分支 `feat/tunnel-manager` 保留，向用户给出合并/保留选项。

## 已知验证边界
- macOS 端在本机无法实机运行，仅保证按 macOS API 编写、代码审查与条件编译检查；托盘与自启在 macOS 上需用户在真机验证。

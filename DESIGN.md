# Jump Tunnel Manager — 设计文档

面向「客户端 → 跳板机 → 目标主机 SSH(:6622) → 目标主机本机 MySQL(127.0.0.1:3306)」场景的跨平台多跳 SSH 隧道管理器。

## 1. 目标与非目标

**目标**
- 以 GUI 管理多组两级 SSH 隧道配置，一键启停，供 HeidiSQL / Navicat 等客户端通过本地端口直连内网 MySQL。
- Windows 优先，macOS 兼容，纯 Rust 单二进制。

**非目标**
- 不实现数据库客户端、SQL 编辑器、SSH 终端、SFTP（沿用 HeidiSQL / Navicat / 系统终端）。
- 不实现 3 跳以上链式跳板、动态 SOCKS、SSH 协议栈本身。
- 不在 GUI 内模拟交互式密码/MFA 终端。

## 2. 技术选型（已确认）

| 层 | 选择 | 理由 |
|---|---|---|
| 语言 | Rust 2024 | 单二进制、低内存、跨平台 |
| GUI | `eframe` / `egui` | 纯 Rust、API 稳定、编译快、适合配置表单与状态列表 |
| 隧道引擎 | 系统 OpenSSH (`ssh`) | 复用 `~/.ssh/config`、密钥、known_hosts、MFA、堡垒机兼容 |
| 托盘 | `tray-icon` | 跨平台原生托盘 |
| 开机自启 | `auto-launch` | 跨平台自启注册 |
| 配置格式 | TOML (`toml` crate) | 可读、跨平台、易做 TDD |

## 3. 配置模型

配置文件路径：
- Windows: `%APPDATA%/jump-tunnel/config.toml`
- macOS: `~/Library/Application Support/jump-tunnel/config.toml`

```toml
[[tunnels]]
id = "prod-mysql"
name = "生产 MySQL"
mode = "background"          # background | terminal
local_host = "127.0.0.1"
local_port = 13306
jump_host = "jump.example.com"
jump_port = 22
jump_user = "ops"
target_host = "10.0.0.5"
target_port = 6622
target_user = "deploy"
remote_host = "127.0.0.1"    # 从目标主机视角解析
remote_port = 3306
extra_args = []              # 透传给 ssh 的额外参数
```

不存储密码、动态口令或私钥内容；凭据由系统 ssh-agent / 密钥文件管理。

## 4. 隧道启动机制

### 4.1 后台模式（密钥 / ssh-agent 免密）

构造命令：

```
ssh -N
    -o BatchMode=yes
    -o ExitOnForwardFailure=yes
    -o ServerAliveInterval=30
    -o ServerAliveCountMax=3
    -L 127.0.0.1:<local_port>:<remote_host>:<remote_port>
    -J <jump_user>@<jump_host>:<jump_port>
    -p <target_port>
    <target_user>@<target_host>
```

- stdin 置空，stdout/stderr 管道采集到 GUI 日志区。
- 启动前检测 `127.0.0.1:<local_port>` 是否已被占用，占用则报错并提示换端口。
- `-L` 的目标地址由隧道终点（目标主机）解析，因此 `127.0.0.1:3306` 指向目标主机本机 MySQL。

### 4.2 终端模式（密码 / MFA / 堡垒机）

- Windows: 通过 `wt.exe`（回退 `cmd /c start`）打开新终端窗口执行同一条命令，去掉 `BatchMode=yes`。
- macOS: 通过 `osascript` 让 Terminal.app 执行同一条命令。
- 该模式不持有子进程句柄，状态由本地端口 TCP 探测判定（监听中 / 未监听）。

### 4.3 停止隧道

- 后台模式：`-J` 会派生子进程，停止时必须终止整个进程树。
  - Windows: `taskkill /PID <pid> /T /F`
  - macOS: 进程组 SIGTERM（`setsid` / `process_group(0)`），超时后 SIGKILL
- 终端模式：用户在终端内 Ctrl+C，或 GUI 提供「探测端口确认已停止」。

## 5. GUI 与托盘

- 主窗口：左侧隧道列表（名称 + 状态徽标 + 启停按钮），右侧配置表单、启动模式切换、日志区、「复制连接信息」按钮（输出 `127.0.0.1:<local_port>` 及 MySQL 主机/端口提示）。
- 托盘：左键显示/隐藏主窗口；右键菜单列出各隧道快捷启停与退出。
- 最小化到托盘而非退出；开机自启开关写入配置并通过 `auto-launch` 注册/注销。

## 6. 平台差异与限制

- Windows 需 OpenSSH Client（Win10 1809+ 自带）；启动时检测 `ssh` 是否存在，缺失给出明确提示。
- macOS 端当前无实体机可运行验证，仅按 macOS API 编写并做代码审查；签名与 Gatekeeper 不在 MVP 内。
- 托盘、开机自启、终端启动在不同系统版本的行为需实机验证。

## 7. 测试策略（强制 TDD，RED → GREEN → REFACTOR）

纯逻辑与副作用分离，GUI 层保持薄：

1. `config` 模块：TOML 读写、默认路径解析、字段校验、旧配置兼容 — 单元测试。
2. `command` 模块：后台/终端两种模式的命令参数构造（含参数转义、端口、`-J` 顺序）— 单元测试。
3. `probe` 模块：本地端口占用检测、隧道存活探测 — 单元测试 + 本地 loopback 集成测试。
4. `process` 模块：进程启停与日志采集 — 用跨平台 fake ssh 脚本做集成测试，不依赖真实内网。
5. `tray` / `autostart`：注册与注销逻辑做成可注入 trait，避免测试触碰系统注册表/plist。

每个任务先写失败测试，看到 RED 再写最小实现，看到 GREEN 再重构；测试未写的实现一律删除。

## 8. 实施顺序

1. 项目初始化与干净测试基线（Cargo workspace、依赖、CI 检查命令）
2. `config` + `command` 纯逻辑（TDD）
3. `probe` 端口检测（TDD）
4. `process` 后台模式启停与日志（TDD + fake ssh）
5. `terminal` 启动通道（Win/macOS 分支，TDD）
6. `eframe` GUI 主窗口与托盘常驻、开机自启
7. 端到端冒烟验证（Windows 本机）+ 代码评审 + 收尾

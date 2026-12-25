use eframe::egui;

use crate::autostart::{SystemAutoStart, sync_autostart};
use crate::config::{ConfigFile, ProxyKind, TunnelConfig, TunnelMode};
use crate::jumpserver::{self, AuthStep, JsAccount, JsAsset, JumpServerApiConfig};
use crate::probe;
use crate::process::{SystemSpawner, TunnelHandle};
use crate::terminal::{
    TerminalKind, WindowsLauncher, build_fallback_launcher, build_launcher,
    select_windows_launcher, validate_launcher_args, wt_available,
};
use crate::tray::{TrayController, TrayEvent, TrayMenuSpec};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[cfg(windows)]
mod win32 {
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_APPWINDOW: i32 = 0x0004_0000;
    const WS_EX_TOOLWINDOW: i32 = 0x0000_0080;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    unsafe extern "system" fn enum_windows_cb(hwnd: isize, lparam: isize) -> i32 {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == GetCurrentProcessId() && IsWindowVisible(hwnd) != 0 {
                let out = &mut *(lparam as *mut Option<isize>);
                if out.is_none() {
                    *out = Some(hwnd);
                }
            }
        }
        1
    }

    pub fn find_main_hwnd() -> Option<isize> {
        let mut found = None;
        unsafe {
            EnumWindows(Some(enum_windows_cb), &mut found as *mut _ as isize);
        }
        found
    }

    /// Remove the window from the taskbar (but keep it visible to Win32 so
    /// `RedrawWindow(RDW_INTERNALPAINT)` still emits `WM_PAINT`).
    pub fn set_taskbar_visible(hwnd: isize, visible: bool) {
        unsafe {
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
            let updated = if visible {
                (ex_style & !WS_EX_TOOLWINDOW) | WS_EX_APPWINDOW
            } else {
                (ex_style & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW
            };
            if updated != ex_style {
                SetWindowLongW(hwnd, GWL_EXSTYLE, updated);
                SetWindowPos(
                    hwnd,
                    0,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
    }

    unsafe extern "system" {
        fn EnumWindows(
            lp_enum_func: Option<unsafe extern "system" fn(isize, isize) -> i32>,
            lparam: isize,
        ) -> i32;
        fn GetCurrentProcessId() -> u32;
        fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: isize) -> i32;
        fn GetWindowLongW(hwnd: isize, n_index: i32) -> i32;
        fn SetWindowLongW(hwnd: isize, n_index: i32, dw_new_long: i32) -> i32;
        fn SetWindowPos(
            hwnd: isize,
            hwnd_insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
    }
}

const POLL_INTERVAL: Duration = Duration::from_millis(200);
const PROBE_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelStatus {
    Stopped,
    Starting,
    Running,
}

pub fn status_label(status: TunnelStatus) -> &'static str {
    match status {
        TunnelStatus::Stopped => "已停止",
        TunnelStatus::Starting => "启动中",
        TunnelStatus::Running => "运行中",
    }
}

fn tunnel_button_actions(mode: TunnelMode, status: TunnelStatus) -> &'static [&'static str] {
    match mode {
        TunnelMode::Terminal => match status {
            TunnelStatus::Stopped => &["启动"],
            TunnelStatus::Starting | TunnelStatus::Running => &["探测", "停止"],
        },
        TunnelMode::Background => match status {
            TunnelStatus::Stopped => &["启动"],
            TunnelStatus::Starting | TunnelStatus::Running => &["停止"],
        },
    }
}

/// 后台模式：handle 存活 + 本地端口监听；终端模式：仅看本地端口监听。
pub fn compute_status(handle_alive: bool, listening: bool, terminal_mode: bool) -> TunnelStatus {
    if terminal_mode {
        return if listening {
            TunnelStatus::Running
        } else {
            TunnelStatus::Stopped
        };
    }
    if !handle_alive {
        return TunnelStatus::Stopped;
    }
    if listening {
        TunnelStatus::Running
    } else {
        TunnelStatus::Starting
    }
}

pub fn connection_hint(config: &TunnelConfig) -> String {
    format!(
        "127.0.0.1:{}\nMySQL 主机: {}:{}",
        config.local_port, config.remote_host, config.remote_port
    )
}

pub fn extra_args_from_text(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim();
    h == "127.0.0.1" || h.eq_ignore_ascii_case("localhost") || h == "::1"
}

pub fn extra_args_to_text(args: &[String]) -> String {
    args.join(" ")
}

#[cfg(not(windows))]
fn current_terminal_kind() -> Result<TerminalKind, String> {
    #[cfg(windows)]
    {
        Ok(TerminalKind::Windows)
    }
    #[cfg(target_os = "macos")]
    {
        Ok(TerminalKind::MacOs)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Err("当前操作系统不支持终端模式启动".into())
    }
}

fn ssh_available() -> bool {
    Command::new("ssh")
        .arg("-V")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn append_error(error: &mut Option<String>, message: String) {
    match error {
        Some(existing) => existing.push_str(&format!("\n{message}")),
        None => *error = Some(message),
    }
}

fn spawn_terminal_launcher(cfg: &TunnelConfig) -> Result<(), String> {
    validate_launcher_args(cfg)?;
    #[cfg(windows)]
    {
        let mut wt_err = None;
        if select_windows_launcher(wt_available()) == WindowsLauncher::Wt {
            let (program, args) = build_launcher(TerminalKind::Windows, cfg);
            match Command::new(&program).args(&args).spawn() {
                Ok(mut child) => {
                    // wt.exe may be an App Execution Alias that spawns successfully
                    // but exits with an error without opening a terminal.
                    let deadline = Instant::now() + Duration::from_millis(250);
                    loop {
                        match child.try_wait() {
                            Ok(Some(status)) if !status.success() => {
                                wt_err = Some(format!("{program} 退出码 {status}"));
                                break;
                            }
                            Ok(Some(_)) => return Ok(()),
                            Ok(None) if Instant::now() < deadline => {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            _ => return Ok(()),
                        }
                    }
                }
                Err(err) => wt_err = Some(format!("{program}: {err}")),
            }
        }
        let (program, args) = build_fallback_launcher(cfg)?;
        Command::new(&program)
            .args(&args)
            .spawn()
            .map(|_| ())
            .map_err(|fallback_err| {
                format!(
                    "{program} 回退启动失败 ({}{fallback_err})",
                    wt_err
                        .as_deref()
                        .map(|e| format!("{e}; "))
                        .unwrap_or_default()
                )
            })
    }
    #[cfg(not(windows))]
    {
        let (program, args) = build_launcher(current_terminal_kind()?, cfg);
        Command::new(&program)
            .args(&args)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("{program}: {err}"))
    }
}

/// Adjusts form defaults when switching between OpenSSH two-hop and JumpServer
/// direct asset login. JumpServer uses KoKo's port (2222) and does not need the
/// target asset's SSH port; MFA typically requires the interactive terminal mode.
pub fn apply_proxy_kind(form: &mut TunnelConfig, proxy: ProxyKind) {
    form.proxy = proxy;
    match proxy {
        ProxyKind::JumpServer => {
            if form.jump_port == 22 || form.jump_port == 0 {
                form.jump_port = 2222;
            }
            form.target_port = 0;
            form.mode = TunnelMode::Terminal;
        }
        ProxyKind::Ssh => {
            if form.jump_port == 2222 {
                form.jump_port = 22;
            }
            if form.target_port == 0 {
                form.target_port = 6622;
            }
        }
    }
}

fn default_form(tunnels: &[TunnelConfig]) -> TunnelConfig {
    let mut n = tunnels.len() + 1;
    let mut id = format!("tunnel-{n}");
    while tunnels.iter().any(|t| t.id == id) {
        n += 1;
        id = format!("tunnel-{n}");
    }
    TunnelConfig {
        id,
        name: format!("新隧道 {n}"),
        mode: TunnelMode::Background,
        proxy: ProxyKind::Ssh,
        local_host: "127.0.0.1".into(),
        local_port: 13306,
        jump_host: String::new(),
        jump_port: 22,
        jump_user: String::new(),
        target_host: String::new(),
        target_port: 6622,
        target_user: String::new(),
        remote_host: "127.0.0.1".into(),
        remote_port: 3306,
        extra_args: Vec::new(),
    }
}

struct TunnelRuntime {
    handle: Option<TunnelHandle>,
    terminal_mode: bool,
    status: TunnelStatus,
    last_poll: Option<Instant>,
    logs: Vec<String>,
}

impl TunnelRuntime {
    fn new() -> Self {
        Self {
            handle: None,
            terminal_mode: false,
            status: TunnelStatus::Stopped,
            last_poll: None,
            logs: Vec::new(),
        }
    }

    fn poll(&mut self, config: &TunnelConfig) {
        if self
            .last_poll
            .is_some_and(|last| last.elapsed() < POLL_INTERVAL)
        {
            return;
        }
        self.last_poll = Some(Instant::now());
        if let Some(handle) = self.handle.as_mut() {
            match handle.try_wait() {
                Ok(Some(status)) => {
                    self.logs = handle.logs();
                    self.logs.push(format!("进程已退出: {status}"));
                    self.handle = None;
                }
                Ok(None) => self.logs = handle.logs(),
                Err(err) => self.logs.push(format!("进程轮询失败: {err}")),
            }
        }
        let listening =
            probe::is_tunnel_listening(&config.local_host, config.local_port, PROBE_TIMEOUT);
        self.status = compute_status(self.handle.is_some(), listening, self.terminal_mode);
    }

    fn force_probe(&mut self, config: &TunnelConfig) {
        self.last_poll = None;
        self.poll(config);
    }
}

pub struct JumpApp {
    config_path: Option<PathBuf>,
    tunnels: Vec<TunnelConfig>,
    runtimes: HashMap<String, TunnelRuntime>,
    selected: Option<String>,
    creating: bool,
    form: TunnelConfig,
    extra_args_text: String,
    form_dirty: bool,
    error: Option<String>,
    notice: Option<String>,
    tray: Option<TrayController>,
    tray_events: Option<mpsc::Receiver<TrayEvent>>,
    autostart_enabled: bool,
    window_visible: bool,
    hidden_window_pos: Option<egui::Pos2>,
    #[cfg(windows)]
    main_hwnd: Option<isize>,
    quitting: bool,
    // JumpServer Access Key (persisted in config.toml) for token-based tunnels.
    js_api: JumpServerApiConfig,
    // JumpServer password/MFA discovery state: strictly in-memory, never saved.
    js_password: String,
    js_otp: String,
    js_mfa_seed: Option<(String, String)>,
    js_session: Option<jumpserver::AuthSession>,
    js_assets: Vec<JsAsset>,
    js_asset_filter: String,
    js_accounts: Vec<JsAccount>,
    js_discovery_error: Option<String>,
    js_discovery_notice: Option<String>,
}

impl JumpApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        if let Some(fonts) = crate::fonts::cjk_font_definitions() {
            cc.egui_ctx.set_fonts(fonts);
        }
        let config_path = ConfigFile::default_path();
        let mut error = None;
        let loaded = match &config_path {
            Some(path) => match ConfigFile::load(path) {
                Ok(file) => file,
                Err(err) => {
                    error = Some(format!("加载配置失败: {err}"));
                    ConfigFile {
                        version: 1,
                        autostart: false,
                        jumpserver_api: JumpServerApiConfig::default(),
                        tunnels: Vec::new(),
                    }
                }
            },
            None => {
                error = Some("无法确定配置文件路径".into());
                ConfigFile {
                    version: 1,
                    autostart: false,
                    jumpserver_api: JumpServerApiConfig::default(),
                    tunnels: Vec::new(),
                }
            }
        };
        if !ssh_available() {
            append_error(&mut error, "未检测到 ssh，请安装 OpenSSH Client".into());
        }
        let js_api = loaded.jumpserver_api.clone();
        let tunnels = loaded.tunnels;
        let form = tunnels
            .first()
            .cloned()
            .unwrap_or_else(|| default_form(&tunnels));
        let extra_args_text = extra_args_to_text(&form.extra_args);
        let selected = tunnels.first().map(|t| t.id.clone());
        // An empty config starts in "new tunnel" mode so the first form can be saved.
        let creating = tunnels.is_empty();
        // 配置中的开机自启开关为准：系统状态与配置不一致时同步系统状态。
        let autostart_enabled = loaded.autostart;
        match SystemAutoStart::new() {
            Ok(manager) => {
                if let Err(err) = sync_autostart(&manager, autostart_enabled) {
                    append_error(&mut error, format!("同步开机自启状态失败: {err}"));
                }
            }
            Err(err) => append_error(&mut error, format!("读取开机自启状态失败: {err}")),
        }
        let menu_spec = TrayMenuSpec {
            tunnels: tunnels
                .iter()
                .map(|t| (t.id.clone(), t.name.clone(), false))
                .collect(),
            autostart_enabled,
        };
        let (tray, tray_events) = match TrayController::new(menu_spec) {
            Ok((controller, rx)) => (Some(controller), Some(rx)),
            Err(err) => {
                append_error(&mut error, format!("托盘初始化失败: {err}"));
                (None, None)
            }
        };
        Self {
            config_path,
            tunnels,
            runtimes: HashMap::new(),
            selected,
            creating,
            form,
            extra_args_text,
            form_dirty: false,
            error,
            notice: None,
            tray,
            tray_events,
            autostart_enabled,
            window_visible: true,
            hidden_window_pos: None,
            #[cfg(windows)]
            main_hwnd: None,
            quitting: false,
            js_api,
            js_password: String::new(),
            js_otp: String::new(),
            js_mfa_seed: None,
            js_session: None,
            js_assets: Vec::new(),
            js_asset_filter: String::new(),
            js_accounts: Vec::new(),
            js_discovery_error: None,
            js_discovery_notice: None,
        }
    }

    fn selected_config(&self) -> Option<&TunnelConfig> {
        self.selected
            .as_deref()
            .and_then(|id| self.tunnels.iter().find(|t| t.id == id))
    }

    fn sync_form_to_selected(&mut self) {
        if let Some(cfg) = self.selected_config().cloned() {
            self.form = cfg.clone();
            self.extra_args_text = extra_args_to_text(&cfg.extra_args);
        } else {
            self.form = default_form(&self.tunnels);
            self.extra_args_text.clear();
        }
        self.form_dirty = false;
    }

    fn select_tunnel(&mut self, id: &str) {
        if !self.creating && self.selected.as_deref() == Some(id) {
            return;
        }
        if self.form_dirty {
            self.notice = Some("已切换隧道，未保存的表单修改已丢弃".into());
        }
        self.selected = Some(id.to_string());
        self.creating = false;
        self.sync_form_to_selected();
    }

    fn new_tunnel(&mut self) {
        if self.form_dirty {
            self.notice = Some("新建隧道，未保存的表单修改已丢弃".into());
        }
        self.creating = true;
        self.selected = None;
        self.form = default_form(&self.tunnels);
        self.extra_args_text.clear();
        self.form_dirty = false;
    }

    fn persist(&mut self, tunnels: Vec<TunnelConfig>) -> bool {
        let Some(path) = &self.config_path else {
            self.error = Some("无法确定配置文件路径".into());
            return false;
        };
        let file = ConfigFile {
            version: 1,
            autostart: self.autostart_enabled,
            jumpserver_api: self.js_api.clone(),
            tunnels: tunnels.clone(),
        };
        match file.save(path) {
            Ok(()) => {
                self.tunnels = tunnels;
                true
            }
            Err(err) => {
                self.error = Some(format!("保存配置失败: {err}"));
                false
            }
        }
    }

    fn save_form(&mut self) {
        self.error = None;
        let mut form = self.form.clone();
        form.extra_args = extra_args_from_text(&self.extra_args_text);
        if let Err(err) = form.validate() {
            self.error = Some(format!("配置校验失败: {err}"));
            return;
        }

        let mut new_tunnels = self.tunnels.clone();
        let mut runtime_key_change: Option<(String, String)> = None;
        let creating = self.creating || self.selected.is_none();
        if creating {
            if new_tunnels.iter().any(|t| t.id == form.id) {
                let mut n = 2;
                while new_tunnels
                    .iter()
                    .any(|t| t.id == format!("{}-{}", form.id, n))
                {
                    n += 1;
                }
                form.id = format!("{}-{}", form.id, n);
            }
            new_tunnels.push(form.clone());
        } else {
            let Some(old_id) = self.selected.clone() else {
                return;
            };
            let Some(index) = new_tunnels.iter().position(|t| t.id == old_id) else {
                return;
            };
            if form.id != old_id && new_tunnels.iter().any(|t| t.id == form.id) {
                self.error = Some("隧道 id 已存在".into());
                return;
            }
            if form.id != old_id {
                runtime_key_change = Some((old_id, form.id.clone()));
            }
            new_tunnels[index] = form.clone();
        }

        if !self.persist(new_tunnels) {
            return;
        }
        self.creating = false;
        self.selected = Some(form.id.clone());
        if let Some((old_id, new_id)) = runtime_key_change
            && let Some(rt) = self.runtimes.remove(&old_id)
        {
            self.runtimes.insert(new_id, rt);
        }
        self.form = form;
        self.extra_args_text = extra_args_to_text(&self.form.extra_args);
        self.form_dirty = false;
        self.notice = Some("配置已保存".into());
    }

    fn delete_selected(&mut self) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        if !self.creating {
            if let Some(rt) = self.runtimes.get_mut(&id)
                && let Some(mut handle) = rt.handle.take()
                && let Err(err) = handle.stop()
            {
                self.error = Some(format!("停止进程失败: {err}"));
                return;
            }
            let mut new_tunnels = self.tunnels.clone();
            new_tunnels.retain(|t| t.id != id);
            let next_selected = new_tunnels.first().map(|t| t.id.clone());
            if !self.persist(new_tunnels) {
                return;
            }
            self.runtimes.remove(&id);
            self.selected = next_selected;
        }
        self.sync_form_to_selected();
        self.notice = Some("隧道已删除".into());
    }

    fn js_base_url(&self) -> String {
        jumpserver::api_base_from_host(&self.form.jump_host)
    }

    fn js_discover(&mut self, with_otp: bool) {
        if self.form.proxy != ProxyKind::JumpServer {
            return;
        }
        let base_url = self.js_base_url();
        let username = self.form.jump_user.trim().to_string();
        if username.is_empty() {
            self.js_discovery_error = Some("请先填写「JS 登录用户」".into());
            return;
        }
        self.js_discovery_error = None;
        self.js_discovery_notice = None;
        let result = if with_otp {
            let Some((seed, otp_url)) = self.js_mfa_seed.clone() else {
                return;
            };
            let otp = self.js_otp.trim().to_string();
            if otp.is_empty() {
                self.js_discovery_error = Some("请输入 6 位 MFA 动态验证码".into());
                return;
            }
            self.js_otp.clear();
            jumpserver::login_with_otp(&base_url, &seed, &otp_url, &otp)
        } else {
            let password = self.js_password.clone();
            if password.is_empty() {
                self.js_discovery_error = Some("请输入 JumpServer 登录密码".into());
                return;
            }
            self.js_password.clear();
            match jumpserver::login(&base_url, &username, &password) {
                Ok(AuthStep::Done(session)) => Ok(session),
                Ok(AuthStep::NeedOtp { seed, otp_url }) => {
                    self.js_mfa_seed = Some((seed, otp_url));
                    self.js_discovery_notice =
                        Some("需要 MFA 二次验证：请输入动态码后点「验证 MFA 并拉取资产」".into());
                    return;
                }
                Err(err) => Err(err),
            }
        };

        let session = match result {
            Ok(session) => session,
            Err(err) => {
                self.js_discovery_error = Some(err);
                return;
            }
        };
        self.js_mfa_seed = None;
        match jumpserver::list_assets(&session, &base_url, &username) {
            Ok(assets) => {
                let total = assets.len();
                let ssh_count = assets.iter().filter(|a| a.is_ssh_host()).count();
                let ssh_assets: Vec<_> =
                    assets.iter().filter(|a| a.is_ssh_host()).cloned().collect();
                self.js_assets = assets;
                self.js_session = Some(session);
                let matched = jumpserver::pick_asset(&ssh_assets, &self.form.target_host).ok();
                if let Some(asset) = matched {
                    self.form.target_host = asset.address.clone();
                    self.form_dirty = true;
                    self.js_load_accounts(&asset.id);
                } else {
                    self.js_accounts.clear();
                }
                self.js_discovery_notice = Some(format!(
                    "已拉取 {total} 台授权资产（{ssh_count} 台 Linux/SSH 跳板主机，{} 台数据库资产）；临时 Token 仅保存在内存中，不会写入配置文件",
                    total - ssh_count
                ));
            }
            Err(err) => self.js_discovery_error = Some(err),
        }
    }

    /// Discovers assets and system accounts using the configured Access Key.
    /// No JumpServer password or MFA is required, and no token is persisted.
    fn js_discover_by_key(&mut self) {
        if !self.js_api.is_configured() {
            self.js_discovery_error =
                Some("请先填写 JumpServer 站点地址、Access Key ID 与 Secret".into());
            return;
        }
        self.js_discovery_error = None;
        self.js_discovery_notice = None;
        self.js_session = None;
        if let Some(host) = self.js_api.ssh_host()
            && self.form.jump_host.trim() != host
        {
            self.form.jump_host = host;
            self.form_dirty = true;
        }
        match jumpserver::list_assets_by_key(&self.js_api) {
            Ok(assets) => {
                let total = assets.len();
                let ssh_count = assets.iter().filter(|a| a.is_ssh_host()).count();
                let ssh_assets: Vec<_> =
                    assets.iter().filter(|a| a.is_ssh_host()).cloned().collect();
                self.js_assets = assets;
                let matched = jumpserver::pick_asset(&ssh_assets, &self.form.target_host).ok();
                if let Some(asset) = matched {
                    self.form.target_host = asset.address.clone();
                    self.form_dirty = true;
                    self.js_load_accounts(&asset.id);
                } else {
                    self.js_accounts.clear();
                }
                if self.js_discovery_notice.is_none() {
                    self.js_discovery_notice = Some(format!(
                        "已拉取 {total} 台授权资产（{ssh_count} 台 Linux/SSH 跳板主机，{} 台数据库资产，可在下方下拉框直接选择）",
                        total - ssh_count
                    ));
                }
            }
            Err(err) => self.js_discovery_error = Some(err),
        }
    }

    fn js_load_accounts(&mut self, asset_id: &str) {
        self.js_discovery_error = None;
        let result = if self.js_api.is_configured() {
            jumpserver::list_accounts_by_key(&self.js_api, asset_id)
        } else {
            let Some(session) = self.js_session.clone() else {
                return;
            };
            let base_url = jumpserver::api_base_from_host(&self.form.jump_host);
            let username = self.form.jump_user.clone();
            jumpserver::list_accounts(&session, &base_url, &username, asset_id)
        };
        match result {
            Ok(accounts) => {
                self.js_accounts = accounts;
                match self.js_accounts.len() {
                    1 => {
                        self.form.target_user = self.js_accounts[0].username.clone();
                        self.form_dirty = true;
                        self.js_discovery_notice = Some(format!(
                            "已自动识别资产系统用户：{}（无需手填）",
                            self.form.target_user
                        ));
                    }
                    0 => self.js_discovery_error = Some("该资产没有可用的自动登录系统用户".into()),
                    _ => {
                        self.js_discovery_notice =
                            Some("该资产有多个系统用户，请在下拉列表中选择".into())
                    }
                }
            }
            Err(err) => self.js_discovery_error = Some(err),
        }
    }

    /// Starts a JumpServer tunnel using a one-shot connection token obtained
    /// with the user's Access Key. No password, MFA or external ssh is needed.
    fn start_jumpserver_token_tunnel(
        &mut self,
        id: &str,
        cfg: &TunnelConfig,
    ) -> Result<(), String> {
        let assets = jumpserver::list_assets_by_key(&self.js_api)?;
        let asset = jumpserver::pick_asset(&assets, &cfg.target_host)?;
        if !asset.is_ssh_host() {
            return Err(format!(
                "资产「{}」是数据库资产，KoKo 的端口转发要求跳板资产本身支持 SSH，不能直接做隧道。请在「资产 IP/ID」改选一台 Linux/SSH 主机（如 newdata、taihu05、geili01），再把数据库地址填到「远端目标」。",
                asset.name
            ));
        }
        let accounts = jumpserver::list_accounts_by_key(&self.js_api, &asset.id)?;
        let wanted = cfg.target_user.trim();
        let account = if wanted.is_empty() {
            match accounts.len() {
                1 => accounts.into_iter().next().expect("length checked"),
                0 => return Err(format!("资产「{}」没有可用的自动登录系统用户", asset.name)),
                _ => {
                    return Err(format!(
                        "资产「{}」有多个系统用户（{}），请在表单中选择",
                        asset.name,
                        accounts
                            .iter()
                            .map(|a| a.username.as_str())
                            .collect::<Vec<_>>()
                            .join("、")
                    ));
                }
            }
        } else {
            accounts
                .into_iter()
                .find(|a| a.username == wanted || a.alias == wanted)
                .ok_or_else(|| format!("资产「{}」上没有系统用户「{wanted}」", asset.name))?
        };
        let alias = if account.alias.is_empty() {
            account.username.clone()
        } else {
            account.alias
        };
        let token = jumpserver::create_connection_token(&self.js_api, &asset.id, &alias)?;
        match TunnelHandle::start_js_token(cfg, &token, &self.js_api) {
            Ok(handle) => {
                let rt = self
                    .runtimes
                    .entry(id.to_string())
                    .or_insert_with(TunnelRuntime::new);
                rt.handle = Some(handle);
                rt.terminal_mode = false;
                rt.status = TunnelStatus::Starting;
                rt.logs = vec![format!(
                    "已通过访问密钥申请连接令牌 {}（免 MFA，资产：{}，系统用户：{}）",
                    token.id, asset.name, account.username
                )];
                rt.last_poll = None;
                Ok(())
            }
            Err(err) => {
                let _ = jumpserver::expire_connection_token(&self.js_api, &token.id);
                Err(format!("启动「{}」失败: {err}", cfg.name))
            }
        }
    }

    /// Resolves a blank JumpServer asset account at launch time using the
    /// in-memory session, so the user never has to type it manually.
    fn resolve_launch_config(&mut self, cfg: &mut TunnelConfig) -> bool {
        if cfg.proxy != ProxyKind::JumpServer
            || self.js_api.is_configured()
            || !cfg.target_user.trim().is_empty()
        {
            return true;
        }
        let Some(session) = self.js_session.clone() else {
            self.error =
                Some("请先在「自动获取资产与系统用户」中登录拉取，或手填资产系统用户".into());
            return false;
        };
        let base_url = jumpserver::api_base_from_host(&cfg.jump_host);
        match jumpserver::resolve_account(&session, &base_url, &cfg.jump_user, &cfg.target_host) {
            Ok(account) => {
                cfg.target_user = account.username.clone();
                self.form.target_user = account.username;
                self.form_dirty = true;
                true
            }
            Err(err) => {
                self.error = Some(format!("自动识别资产系统用户失败: {err}"));
                false
            }
        }
    }

    fn start_tunnel(&mut self, id: &str) {
        let Some(mut cfg) = self.tunnels.iter().find(|t| t.id == id).cloned() else {
            return;
        };
        if self
            .runtimes
            .get(id)
            .is_some_and(|rt| rt.handle.is_some() || rt.status != TunnelStatus::Stopped)
        {
            self.notice = Some("隧道已在运行中".into());
            return;
        }
        self.error = None;
        if let Err(err) = cfg.validate() {
            self.error = Some(format!("配置校验失败: {err}"));
            return;
        }
        if cfg.proxy == ProxyKind::JumpServer && self.js_api.is_configured() {
            if let Err(err) = self.start_jumpserver_token_tunnel(id, &cfg) {
                self.error = Some(err);
            }
            return;
        }
        if !self.resolve_launch_config(&mut cfg) {
            return;
        }
        let result: Result<(), String> = match cfg.mode {
            TunnelMode::Background => TunnelHandle::start(&cfg, &SystemSpawner)
                .map(|handle| {
                    let rt = self
                        .runtimes
                        .entry(id.to_string())
                        .or_insert_with(TunnelRuntime::new);
                    rt.handle = Some(handle);
                    rt.terminal_mode = false;
                    rt.status = TunnelStatus::Starting;
                    rt.logs.clear();
                    rt.last_poll = None;
                })
                .map_err(|err| format!("启动「{}」失败: {err}", cfg.name)),
            TunnelMode::Terminal => spawn_terminal_launcher(&cfg)
                .map(|_| {
                    let rt = self
                        .runtimes
                        .entry(id.to_string())
                        .or_insert_with(TunnelRuntime::new);
                    rt.terminal_mode = true;
                    rt.status = TunnelStatus::Starting;
                    rt.logs = vec!["已在外部终端启动，等待本地端口监听...".into()];
                    rt.last_poll = None;
                })
                .map_err(|err| format!("启动终端模式失败: {err}")),
        };
        if let Err(err) = result {
            self.error = Some(err);
        }
    }

    fn stop_tunnel(&mut self, id: &str) {
        if !self.tunnels.iter().any(|t| t.id == id) {
            return;
        }
        // Access Key tunnels are always in-process (background) even when the
        // saved config still says "terminal" for the password/MFA fallback.
        if self.runtimes.get(id).is_some_and(|rt| rt.terminal_mode) {
            let note = "已清除 GUI 状态；外部终端需用户自行 Ctrl+C 停止";
            if let Some(rt) = self.runtimes.get_mut(id) {
                rt.status = TunnelStatus::Stopped;
                rt.last_poll = Some(Instant::now());
                rt.logs.push(note.into());
            }
            self.notice = Some(note.into());
            return;
        }
        let result = if let Some(rt) = self.runtimes.get_mut(id) {
            if let Some(mut handle) = rt.handle.take() {
                handle.stop().map_err(|err| format!("停止进程失败: {err}"))
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        if let Err(err) = result {
            self.error = Some(err);
            return;
        }
        if let Some(rt) = self.runtimes.get_mut(id) {
            rt.status = TunnelStatus::Stopped;
            rt.last_poll = None;
            rt.logs.push("已停止".into());
        }
    }

    fn probe_tunnel(&mut self, id: &str) {
        if let (Some(cfg), Some(rt)) = (
            self.tunnels.iter().find(|t| t.id == id),
            self.runtimes.get_mut(id),
        ) {
            rt.force_probe(cfg);
        }
    }

    fn stop_all_background_tunnels(&mut self) {
        let ids: Vec<String> = self.runtimes.keys().cloned().collect();
        for id in ids {
            self.stop_tunnel(&id);
        }
    }

    fn toggle_autostart(&mut self) {
        let target = !self.autostart_enabled;
        match SystemAutoStart::new().and_then(|manager| sync_autostart(&manager, target)) {
            Ok(enabled) => {
                if let Some(path) = &self.config_path {
                    let file = ConfigFile {
                        version: 1,
                        autostart: enabled,
                        jumpserver_api: self.js_api.clone(),
                        tunnels: self.tunnels.clone(),
                    };
                    if let Err(err) = file.save(path) {
                        append_error(&mut self.error, format!("保存开机自启配置失败: {err}"));
                    }
                }
                self.autostart_enabled = enabled;
                self.notice = Some(if enabled {
                    "已开启开机自启".into()
                } else {
                    "已关闭开机自启".into()
                });
            }
            Err(err) => append_error(&mut self.error, format!("设置开机自启失败: {err}")),
        }
    }

    fn set_window_visible(&mut self, visible: bool, ctx: &egui::Context) {
        if self.window_visible == visible {
            return;
        }
        self.window_visible = visible;
        #[cfg(windows)]
        {
            if self.main_hwnd.is_none() {
                self.main_hwnd = win32::find_main_hwnd();
            }
            if let Some(hwnd) = self.main_hwnd {
                if visible {
                    win32::set_taskbar_visible(hwnd, true);
                    if let Some(pos) = self.hidden_window_pos.take() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
                    }
                } else {
                    if let Some(rect) = ctx.input(|i| i.viewport().outer_rect) {
                        self.hidden_window_pos = Some(rect.min);
                    }
                    win32::set_taskbar_visible(hwnd, false);
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                        -32000.0, -32000.0,
                    )));
                }
            }
            // winit 0.30.13 on Windows uses RDW_INTERNALPAINT for request_redraw,
            // which never emits WM_PAINT once the HWND is hidden (Visible(false)).
            // Keep the HWND WS_VISIBLE off-screen so the frame loop and tray events
            // keep being pumped; remove the taskbar button via WS_EX_TOOLWINDOW.
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }
        #[cfg(not(windows))]
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(visible));
        if visible {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn handle_tray_event(&mut self, event: TrayEvent, ctx: &egui::Context) {
        match event {
            TrayEvent::ToggleWindow => self.set_window_visible(!self.window_visible, ctx),
            TrayEvent::Start(id) => self.start_tunnel(&id),
            TrayEvent::Stop(id) => self.stop_tunnel(&id),
            TrayEvent::ToggleAutostart => self.toggle_autostart(),
            TrayEvent::Quit => {
                self.quitting = true;
                self.stop_all_background_tunnels();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn sync_tray_menu(&mut self) {
        if self.tray.is_none() {
            return;
        }
        let spec = TrayMenuSpec {
            tunnels: self
                .tunnels
                .iter()
                .map(|t| {
                    let running = self
                        .runtimes
                        .get(&t.id)
                        .is_some_and(|rt| rt.status != TunnelStatus::Stopped);
                    (t.id.clone(), t.name.clone(), running)
                })
                .collect(),
            autostart_enabled: self.autostart_enabled,
        };
        if let Some(tray) = self.tray.as_mut()
            && let Err(err) = tray.sync_menu(&spec)
        {
            self.error = Some(err);
        }
    }

    fn copy_connection(&mut self, ctx: &egui::Context) {
        let text = connection_hint(&self.form);
        ctx.copy_text(text.clone());
        self.notice = Some(format!("已复制连接信息: {}", text.replace('\n', " | ")));
    }

    fn draw_messages(&mut self, ui: &mut egui::Ui) {
        if let Some(err) = self.error.clone() {
            ui.horizontal(|ui| {
                ui.colored_label(egui::Color32::RED, err);
                if ui.button("关闭").clicked() {
                    self.error = None;
                }
            });
        }
        if let Some(notice) = self.notice.clone() {
            ui.horizontal(|ui| {
                ui.label(notice);
                if ui.button("关闭").clicked() {
                    self.notice = None;
                }
            });
        }
    }

    fn draw_tunnel_list(&mut self, ui: &mut egui::Ui) {
        ui.heading(format!("隧道列表（{}）", self.tunnels.len()));
        ui.separator();
        let ids: Vec<String> = self.tunnels.iter().map(|t| t.id.clone()).collect();
        egui::ScrollArea::vertical()
            .id_salt("tunnel_list_scroll")
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                if ids.is_empty() {
                    ui.label("暂无隧道，点击「新建」添加");
                }
                for id in ids {
                    let Some(cfg) = self.tunnels.iter().find(|t| t.id == id).cloned() else {
                        continue;
                    };
                    let status = self
                        .runtimes
                        .get(&id)
                        .map(|rt| rt.status)
                        .unwrap_or(TunnelStatus::Stopped);
                    let selected = !self.creating && self.selected.as_deref() == Some(id.as_str());
                    let color = match status {
                        TunnelStatus::Running => egui::Color32::from_rgb(46, 160, 67),
                        TunnelStatus::Starting => egui::Color32::from_rgb(230, 160, 30),
                        TunnelStatus::Stopped => egui::Color32::GRAY,
                    };
                    let mut action = None;
                    ui.horizontal(|ui| {
                        if ui.selectable_label(selected, &cfg.name).clicked() {
                            action = Some("select");
                        }
                        ui.colored_label(color, status_label(status));
                        for button in tunnel_button_actions(cfg.mode, status) {
                            if ui.button(*button).clicked() {
                                action = Some(*button);
                            }
                        }
                    });
                    match action {
                        Some("select") => self.select_tunnel(&id),
                        Some("启动") => self.start_tunnel(&id),
                        Some("停止") => self.stop_tunnel(&id),
                        Some("探测") => self.probe_tunnel(&id),
                        _ => {}
                    }
                }
            });
    }

    fn draw_toolbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if ui.button("新建").clicked() {
                self.new_tunnel();
            }
            if ui.button("保存").clicked() {
                self.save_form();
            }
            if ui.button("删除").clicked() {
                self.delete_selected();
            }
            if ui.button("复制连接信息").clicked() {
                self.copy_connection(ctx);
            }
            if let Some(err) = &self.error {
                let preview: String = err.chars().take(90).collect();
                ui.colored_label(egui::Color32::RED, preview);
            }
        });
    }

    fn draw_form(&mut self, ui: &mut egui::Ui) {
        ui.heading(if self.creating {
            "新建隧道"
        } else {
            "配置"
        });
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label("ID");
            changed |= ui.text_edit_singleline(&mut self.form.id).changed();
        });
        ui.horizontal(|ui| {
            ui.label("名称");
            changed |= ui.text_edit_singleline(&mut self.form.name).changed();
        });
        let previous_proxy = self.form.proxy;
        ui.horizontal(|ui| {
            ui.label("连接方式");
            changed |= ui
                .radio_value(&mut self.form.proxy, ProxyKind::Ssh, "常规 SSH (-J)")
                .changed();
            changed |= ui
                .radio_value(
                    &mut self.form.proxy,
                    ProxyKind::JumpServer,
                    "JumpServer 直连",
                )
                .changed();
        });
        let new_proxy = self.form.proxy;
        if new_proxy != previous_proxy {
            apply_proxy_kind(&mut self.form, new_proxy);
            changed = true;
        }
        ui.horizontal(|ui| {
            ui.label("启动模式");
            changed |= ui
                .radio_value(&mut self.form.mode, TunnelMode::Background, "后台")
                .changed();
            changed |= ui
                .radio_value(&mut self.form.mode, TunnelMode::Terminal, "终端")
                .changed();
        });
        ui.horizontal(|ui| {
            ui.label("本地地址");
            changed |= ui.text_edit_singleline(&mut self.form.local_host).changed();
            ui.label("端口");
            changed |= ui
                .add(egui::DragValue::new(&mut self.form.local_port).range(1..=65535))
                .changed();
        });
        let jumpserver = self.form.proxy == ProxyKind::JumpServer;
        ui.horizontal(|ui| {
            ui.label(if jumpserver {
                "JumpServer"
            } else {
                "跳板机"
            });
            changed |= ui.text_edit_singleline(&mut self.form.jump_host).changed();
            ui.label("端口");
            changed |= ui
                .add(egui::DragValue::new(&mut self.form.jump_port).range(1..=65535))
                .changed();
            ui.label(if jumpserver {
                "JS 登录用户"
            } else {
                "用户"
            })
            .on_hover_text(if jumpserver {
                "登录 JumpServer 网页/SSH 的账号（如 zhangsan，也支持邮箱账号）"
            } else {
                "跳板机 SSH 登录用户名"
            });
            changed |= ui.text_edit_singleline(&mut self.form.jump_user).changed();
        });
        ui.horizontal(|ui| {
            ui.label(if jumpserver {
                "资产 IP/ID"
            } else {
                "目标主机"
            })
            .on_hover_text(if jumpserver {
                "用于 SSH 跳板的资产 IP / 名称 / ID（必须是 Linux/SSH 主机，不能是 MySQL/Redis 等数据库资产）；数据库地址填在下方「远端目标」"
            } else {
                "目标主机地址"
            });
            changed |= ui
                .text_edit_singleline(&mut self.form.target_host)
                .changed();
            if !jumpserver {
                ui.label("端口");
                changed |= ui
                    .add(egui::DragValue::new(&mut self.form.target_port).range(1..=65535))
                    .changed();
            }
            ui.label(if jumpserver {
                "资产系统用户"
            } else {
                "用户"
            })
            .on_hover_text(if jumpserver {
                "JumpServer 为该资产授权的系统用户（如 root / deploy）；不知道就点上方「登录并拉取资产」自动识别，留空也可在启动时自动解析"
            } else {
                "目标主机 SSH 登录用户名"
            });
            changed |= ui
                .text_edit_singleline(&mut self.form.target_user)
                .changed();
        });
        if jumpserver {
            ui.separator();
            let api_before = self.js_api.clone();
            ui.collapsing("访问密钥（推荐：免 MFA、自动识别系统用户）", |ui| {
                ui.horizontal(|ui| {
                    ui.label("站点地址")
                        .on_hover_text("JumpServer 网页地址，如 https://js.company.com");
                    ui.text_edit_singleline(&mut self.js_api.base_url);
                });
                ui.horizontal(|ui| {
                    ui.label("Access Key ID");
                    ui.text_edit_singleline(&mut self.js_api.key_id);
                });
                ui.horizontal(|ui| {
                    ui.label("Access Key Secret");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.js_api.key_secret).password(true),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("组织 ID")
                        .on_hover_text("默认 DEFAULT 组织；多组织时可从浏览器 F12 请求头 X-JMS-ORG 获取");
                    ui.text_edit_singleline(&mut self.js_api.org_id);
                });
                if ui.button("用访问密钥拉取资产").clicked() {
                    self.js_discover_by_key();
                }
                ui.label("密钥仅保存在本机 config.toml；启动隧道时自动申请一次性连接令牌，无需密码与 MFA。");
            });
            if self.js_api != api_before {
                self.persist(self.tunnels.clone());
            }
            ui.collapsing(
                "密码 + MFA 查询（兜底，不配访问密钥时使用）",
                |ui| {
                    ui.label(format!("JumpServer 网页地址：{}", self.js_base_url()));
                    ui.horizontal(|ui| {
                        ui.label("登录密码")
                            .on_hover_text("仅用于换取临时 Token 查询资产，不写入配置文件");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.js_password)
                                .password(true)
                                .hint_text("JumpServer 登录密码"),
                        );
                    });
                    if self.js_mfa_seed.is_some() {
                        ui.horizontal(|ui| {
                            ui.label("MFA 动态码");
                            changed |= ui.text_edit_singleline(&mut self.js_otp).changed();
                            if ui.button("验证 MFA 并拉取资产").clicked() {
                                self.js_discover(true);
                            }
                        });
                    } else if ui.button("登录并拉取资产").clicked() {
                        self.js_discover(false);
                    }
                    ui.label("密码与临时 Token 仅保存在本次运行内存中，重启应用即清除。");
                },
            );
            if let Some(err) = &self.js_discovery_error {
                ui.colored_label(egui::Color32::from_rgb(190, 50, 50), err);
            }
            if let Some(notice) = &self.js_discovery_notice {
                ui.colored_label(egui::Color32::from_rgb(40, 120, 60), notice);
            }
            if !self.js_assets.is_empty() {
                let all = self.js_assets.clone();
                let ssh_total = all.iter().filter(|a| a.is_ssh_host()).count();
                let db_total = all.len() - ssh_total;
                ui.horizontal(|ui| {
                    ui.label("筛选资产");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.js_asset_filter)
                            .hint_text("输入名称或 IP 过滤，如 newdata、aliMysql"),
                    );
                    if ui.button("清空").clicked() {
                        self.js_asset_filter.clear();
                    }
                });
                let filter = self.js_asset_filter.trim().to_lowercase();
                let matches = |a: &JsAsset| {
                    filter.is_empty()
                        || a.name.to_lowercase().contains(&filter)
                        || a.address.to_lowercase().contains(&filter)
                        || a.r#type
                            .as_ref()
                            .is_some_and(|t| t.label.to_lowercase().contains(&filter))
                };
                let ssh_assets: Vec<JsAsset> = all
                    .iter()
                    .filter(|a| a.is_ssh_host() && matches(a))
                    .cloned()
                    .collect();
                let db_assets: Vec<JsAsset> = all
                    .iter()
                    .filter(|a| a.is_database() && matches(a))
                    .cloned()
                    .collect();

                let current = self.form.target_host.trim().to_string();
                let selected = all
                    .iter()
                    .find(|a| {
                        a.is_ssh_host()
                            && (a.id == current || a.address == current || a.name == current)
                    })
                    .map(|a| a.id.clone())
                    .unwrap_or_default();
                let selected_text = all
                    .iter()
                    .find(|a| a.id == selected)
                    .map(|a| a.picker_label())
                    .unwrap_or_else(|| "请选择 Linux/SSH 跳板主机".into());
                let mut pending_asset = None;
                egui::ComboBox::from_label(format!(
                    "跳板资产（Linux/SSH 主机 · 共 {ssh_total} 台）"
                ))
                .selected_text(selected_text)
                .show_ui(ui, |ui| {
                    if ssh_assets.is_empty() {
                        ui.label("没有匹配的 Linux/SSH 主机");
                    }
                    for asset in &ssh_assets {
                        let label = asset.picker_label();
                        if ui.selectable_label(selected == asset.id, label).clicked() {
                            self.form.target_host = asset.address.clone();
                            self.form_dirty = true;
                            pending_asset = Some(asset.id.clone());
                        }
                    }
                });
                if let Some(asset_id) = pending_asset {
                    self.js_load_accounts(&asset_id);
                }

                if db_total > 0 {
                    let current_remote = self.form.remote_host.trim().to_string();
                    let selected_db = all
                        .iter()
                        .find(|a| a.is_database() && a.address == current_remote)
                        .map(|a| a.id.clone())
                        .unwrap_or_default();
                    let selected_db_text = all
                        .iter()
                        .find(|a| a.id == selected_db)
                        .map(|a| a.picker_label())
                        .unwrap_or_else(|| {
                            format!("请选择数据库资产（共 {db_total} 台，自动填远端目标）")
                        });
                    let mut pending_db: Option<JsAsset> = None;
                    egui::ComboBox::from_label("数据库资产（自动填远端目标）")
                        .selected_text(selected_db_text)
                        .show_ui(ui, |ui| {
                            if db_assets.is_empty() {
                                ui.label("没有匹配的数据库资产");
                            }
                            for asset in &db_assets {
                                let label = asset.picker_label();
                                if ui
                                    .selectable_label(selected_db == asset.id, label)
                                    .clicked()
                                {
                                    pending_db = Some(asset.clone());
                                }
                            }
                        });
                    if let Some(db) = pending_db {
                        let port = db.db_port();
                        self.form.remote_host = db.address.clone();
                        self.form.remote_port = port;
                        self.form_dirty = true;
                        let same_host = all
                            .iter()
                            .find(|a| a.is_ssh_host() && a.address == db.address)
                            .cloned();
                        if let Some(host) = same_host {
                            self.form.target_host = host.address.clone();
                            self.js_load_accounts(&host.id);
                            self.js_discovery_notice = Some(format!(
                                "已选数据库「{}」：远端目标 {}:{}；跳板主机自动匹配为同地址的「{}」",
                                db.name, db.address, port, host.name
                            ));
                        } else {
                            let current_is_ssh = all.iter().any(|a| {
                                a.is_ssh_host()
                                    && (a.id == current
                                        || a.address == current
                                        || a.name == current)
                            });
                            self.js_discovery_notice = Some(if current_is_ssh {
                                format!(
                                    "已选数据库「{}」：远端目标设为 {}:{}",
                                    db.name, db.address, port
                                )
                            } else {
                                format!(
                                    "已选数据库「{}」：远端目标设为 {}:{}；请再在上方选择一台能访问该数据库的 Linux/SSH 跳板主机",
                                    db.name, db.address, port
                                )
                            });
                        }
                    }
                }
            }
            if self.js_accounts.len() > 1 {
                let accounts = self.js_accounts.clone();
                let current = self.form.target_user.clone();
                egui::ComboBox::from_label("资产系统用户")
                    .selected_text(if current.is_empty() {
                        "请选择系统用户".to_string()
                    } else {
                        current.clone()
                    })
                    .show_ui(ui, |ui| {
                        for account in &accounts {
                            let label = if account.alias.is_empty() {
                                account.username.clone()
                            } else {
                                format!("{} ({})", account.username, account.alias)
                            };
                            if ui
                                .selectable_label(current == account.username, label)
                                .clicked()
                            {
                                self.form.target_user = account.username.clone();
                                self.form_dirty = true;
                            }
                        }
                    });
            }
            if self.js_api.is_configured() {
                ui.colored_label(
                    egui::Color32::from_rgb(40, 120, 60),
                    "已启用访问密钥：启动隧道自动申请一次性连接令牌，无需密码与 MFA；服务端需开启 ENABLE_LOCAL_PORT_FORWARD 与 ENABLE_VSCODE_SUPPORT。",
                );
            } else {
                ui.colored_label(
                    egui::Color32::from_rgb(40, 100, 180),
                    "登录名将拼成「JS 登录用户#资产系统用户#资产 IP/ID」；资产端口与证书由 JumpServer 托管。",
                );
                ui.colored_label(
                    egui::Color32::from_rgb(40, 100, 180),
                    "服务端需开启 ENABLE_LOCAL_PORT_FORWARD；需要 MFA/验证码请选择「终端」模式。",
                );
            }
        }
        ui.horizontal(|ui| {
            ui.label("远端目标")
                .on_hover_text("相对跳板资产解析的最终访问地址：要连数据库就填数据库真实地址（如 rm-xxx.mysql.rds.aliyuncs.com），不是 127.0.0.1");
            changed |= ui
                .text_edit_singleline(&mut self.form.remote_host)
                .on_hover_text("如 RDS 域名或内网数据库 IP；127.0.0.1 表示跳板机自己")
                .changed();
            ui.label("端口");
            changed |= ui
                .add(egui::DragValue::new(&mut self.form.remote_port).range(1..=65535))
                .changed();
        });
        if jumpserver && is_loopback_host(&self.form.remote_host) {
            ui.colored_label(
                egui::Color32::from_rgb(200, 120, 20),
                "提示：远端目标是 127.0.0.1，隧道会连到跳板机自己的 3306；要访问数据库请把它改成数据库真实地址。",
            );
        }
        ui.horizontal(|ui| {
            ui.label("额外参数");
            changed |= ui.text_edit_singleline(&mut self.extra_args_text).changed();
        });
        if changed {
            self.form_dirty = true;
        }
        if self.form_dirty {
            ui.colored_label(egui::Color32::from_rgb(200, 120, 20), "有未保存的修改");
        }
    }

    fn draw_logs(&self, ui: &mut egui::Ui) {
        ui.heading("日志");
        let logs: &[String] = self
            .selected
            .as_deref()
            .and_then(|id| self.runtimes.get(id))
            .map(|rt| rt.logs.as_slice())
            .unwrap_or(&[]);
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                if logs.is_empty() {
                    ui.label("（暂无日志）");
                }
                for line in logs {
                    ui.label(line);
                }
            });
    }
}

impl eframe::App for JumpApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let tray_events: Vec<TrayEvent> = self
            .tray_events
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for event in tray_events {
            self.handle_tray_event(event, ctx);
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.quitting {
                self.stop_all_background_tunnels();
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.set_window_visible(false, ctx);
            }
        }

        let configs: Vec<TunnelConfig> = self.tunnels.clone();
        for cfg in &configs {
            if let Some(rt) = self.runtimes.get_mut(&cfg.id) {
                rt.poll(cfg);
            }
        }
        self.sync_tray_menu();
        if self.tray_events.is_some() || !self.runtimes.is_empty() {
            ctx.request_repaint_after(POLL_INTERVAL);
        }

        egui::TopBottomPanel::top("messages").show(ctx, |ui| {
            self.draw_messages(ui);
        });
        egui::SidePanel::left("tunnel_list_panel")
            .resizable(true)
            .default_width(300.0)
            .show(ctx, |ui| self.draw_tunnel_list(ui));
        egui::CentralPanel::default().show(ctx, |ui| {
            self.draw_toolbar(ui, ctx);
            ui.separator();
            self.draw_form(ui);
            ui.separator();
            self.draw_logs(ui);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::TunnelStatus;
    use crate::config::{ConfigFile, ProxyKind, TunnelConfig, TunnelMode};
    use crate::jumpserver::JumpServerApiConfig;

    fn sample_config() -> TunnelConfig {
        TunnelConfig {
            id: "prod-mysql".into(),
            name: "生产 MySQL".into(),
            mode: TunnelMode::Background,
            proxy: ProxyKind::Ssh,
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

    fn app_with_tunnel(cfg: TunnelConfig) -> super::JumpApp {
        super::JumpApp {
            config_path: None,
            tunnels: vec![cfg.clone()],
            runtimes: std::collections::HashMap::new(),
            selected: None,
            creating: false,
            form: cfg,
            extra_args_text: String::new(),
            form_dirty: false,
            error: None,
            notice: None,
            tray: None,
            tray_events: None,
            autostart_enabled: false,
            window_visible: true,
            hidden_window_pos: None,
            #[cfg(windows)]
            main_hwnd: None,
            quitting: false,
            js_api: JumpServerApiConfig::default(),
            js_password: String::new(),
            js_otp: String::new(),
            js_mfa_seed: None,
            js_session: None,
            js_assets: Vec::new(),
            js_asset_filter: String::new(),
            js_accounts: Vec::new(),
            js_discovery_error: None,
            js_discovery_notice: None,
        }
    }

    #[test]
    fn start_tunnel_rejects_invalid_config_before_spawn() {
        let mut cfg = sample_config();
        cfg.local_host = "0.0.0.0".into();
        let mut app = app_with_tunnel(cfg);
        app.start_tunnel("prod-mysql");
        assert!(
            app.error
                .as_deref()
                .is_some_and(|e| e.contains("配置校验失败")),
            "expected validation error, got {:?}",
            app.error
        );
        assert!(
            app.runtimes.is_empty(),
            "invalid config must not create a runtime"
        );
    }

    #[test]
    fn persist_writes_autostart_state() {
        let dir = std::env::temp_dir().join(format!(
            "jump-app-autostart-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let mut app = app_with_tunnel(sample_config());
        app.config_path = Some(path.clone());
        app.autostart_enabled = true;
        assert!(app.persist(app.tunnels.clone()));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("autostart = true"), "{saved}");
        app.autostart_enabled = false;
        assert!(app.persist(app.tunnels.clone()));
        assert!(!ConfigFile::load(&path).unwrap().autostart);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_form_without_selection_creates_tunnel() {
        let dir = std::env::temp_dir().join(format!(
            "jump-app-save-new-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let mut app = app_with_tunnel(sample_config());
        app.tunnels.clear();
        app.selected = None;
        app.creating = false;
        app.config_path = Some(path.clone());
        app.save_form();
        assert_eq!(app.tunnels.len(), 1);
        assert!(app.error.is_none(), "unexpected error: {:?}", app.error);
        assert_eq!(app.notice.as_deref(), Some("配置已保存"));
        assert_eq!(app.selected.as_deref(), Some("prod-mysql"));
        assert_eq!(ConfigFile::load(&path).unwrap().tunnels.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn status_label_matches_statuses() {
        assert_eq!(super::status_label(TunnelStatus::Stopped), "已停止");
        assert_eq!(super::status_label(TunnelStatus::Starting), "启动中");
        assert_eq!(super::status_label(TunnelStatus::Running), "运行中");
    }

    #[test]
    fn background_status_requires_handle_and_listening() {
        assert_eq!(
            super::compute_status(false, false, false),
            TunnelStatus::Stopped
        );
        assert_eq!(
            super::compute_status(false, true, false),
            TunnelStatus::Stopped
        );
        assert_eq!(
            super::compute_status(true, false, false),
            TunnelStatus::Starting
        );
        assert_eq!(
            super::compute_status(true, true, false),
            TunnelStatus::Running
        );
    }

    #[test]
    fn terminal_status_depends_only_on_listening() {
        assert_eq!(
            super::compute_status(false, false, true),
            TunnelStatus::Stopped
        );
        assert_eq!(
            super::compute_status(false, true, true),
            TunnelStatus::Running
        );
        assert_eq!(
            super::compute_status(true, false, true),
            TunnelStatus::Stopped
        );
        assert_eq!(
            super::compute_status(true, true, true),
            TunnelStatus::Running
        );
    }

    #[test]
    fn connection_hint_includes_local_endpoint_and_mysql_target() {
        assert_eq!(
            super::connection_hint(&sample_config()),
            "127.0.0.1:13306\nMySQL 主机: 127.0.0.1:3306"
        );
        let mut cfg = sample_config();
        cfg.local_port = 23306;
        cfg.remote_host = "db.internal".into();
        cfg.remote_port = 5432;
        assert_eq!(
            super::connection_hint(&cfg),
            "127.0.0.1:23306\nMySQL 主机: db.internal:5432"
        );
    }

    #[test]
    fn background_button_actions_follow_status() {
        assert_eq!(
            super::tunnel_button_actions(TunnelMode::Background, TunnelStatus::Stopped),
            &["启动"]
        );
        assert_eq!(
            super::tunnel_button_actions(TunnelMode::Background, TunnelStatus::Starting),
            &["停止"]
        );
        assert_eq!(
            super::tunnel_button_actions(TunnelMode::Background, TunnelStatus::Running),
            &["停止"]
        );
    }

    #[test]
    fn terminal_stopped_offers_start_and_active_offers_probe_and_stop() {
        assert_eq!(
            super::tunnel_button_actions(TunnelMode::Terminal, TunnelStatus::Stopped),
            &["启动"]
        );
        assert_eq!(
            super::tunnel_button_actions(TunnelMode::Terminal, TunnelStatus::Starting),
            &["探测", "停止"]
        );
        assert_eq!(
            super::tunnel_button_actions(TunnelMode::Terminal, TunnelStatus::Running),
            &["探测", "停止"]
        );
    }

    #[test]
    fn switching_proxy_kind_updates_defaults_and_preserves_custom_port() {
        let mut cfg = sample_config();
        super::apply_proxy_kind(&mut cfg, ProxyKind::JumpServer);
        assert_eq!(cfg.proxy, ProxyKind::JumpServer);
        assert_eq!(cfg.jump_port, 2222);
        assert_eq!(cfg.target_port, 0);
        assert_eq!(cfg.mode, TunnelMode::Terminal);
        assert_eq!(cfg.validate(), Ok(()));

        super::apply_proxy_kind(&mut cfg, ProxyKind::Ssh);
        assert_eq!(cfg.proxy, ProxyKind::Ssh);
        assert_eq!(cfg.jump_port, 22);
        assert_eq!(cfg.target_port, 6622);

        let mut custom = sample_config();
        custom.jump_port = 2223;
        super::apply_proxy_kind(&mut custom, ProxyKind::JumpServer);
        assert_eq!(custom.jump_port, 2223);

        // egui::radio_value mutates form.proxy before we adjust defaults.
        let mut after_radio = sample_config();
        after_radio.proxy = ProxyKind::JumpServer;
        super::apply_proxy_kind(&mut after_radio, ProxyKind::JumpServer);
        assert_eq!(after_radio.jump_port, 2222);
        assert_eq!(after_radio.mode, TunnelMode::Terminal);
    }

    #[test]
    fn extra_args_text_round_trip() {
        assert_eq!(
            super::extra_args_from_text("  -v   -o ConnectTimeout=10\n"),
            vec!["-v", "-o", "ConnectTimeout=10"]
        );
        assert_eq!(
            super::extra_args_to_text(&["-v".into(), "-o".into()]),
            "-v -o"
        );
        assert!(super::extra_args_from_text("   ").is_empty());
        assert_eq!(
            super::extra_args_to_text(&super::extra_args_from_text("-v -o ConnectTimeout=10")),
            "-v -o ConnectTimeout=10"
        );
    }
}

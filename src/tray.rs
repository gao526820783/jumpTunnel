use std::sync::{Once, OnceLock, mpsc};
use tray_icon::menu::{CheckMenuItem, ContextMenu, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub const MENU_TOGGLE_WINDOW: &str = "toggle-window";
pub const MENU_AUTOSTART: &str = "autostart";
pub const MENU_QUIT: &str = "quit";
const START_PREFIX: &str = "start:";
const STOP_PREFIX: &str = "stop:";

static EVENT_SENDER: OnceLock<mpsc::Sender<TrayEvent>> = OnceLock::new();
static HANDLER_ONCE: Once = Once::new();

pub fn start_id(id: &str) -> String {
    format!("{START_PREFIX}{id}")
}

pub fn stop_id(id: &str) -> String {
    format!("{STOP_PREFIX}{id}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuSpec {
    /// (id, name, is_running)
    pub tunnels: Vec<(String, String, bool)>,
    pub autostart_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuItemSpec {
    Action {
        id: String,
        text: String,
    },
    Check {
        id: String,
        text: String,
        checked: bool,
    },
    Separator,
}

/// Escape `&` so muda does not treat it as a Windows mnemonic marker.
fn escape_mnemonic(text: &str) -> String {
    text.replace('&', "&&")
}

pub fn build_menu_items(spec: &TrayMenuSpec) -> Vec<MenuItemSpec> {
    let mut items = vec![MenuItemSpec::Action {
        id: MENU_TOGGLE_WINDOW.into(),
        text: "显示/隐藏窗口".into(),
    }];
    for (id, name, running) in &spec.tunnels {
        let (action_id, text) = if *running {
            (stop_id(id), format!("停止 {name}"))
        } else {
            (start_id(id), format!("启动 {name}"))
        };
        items.push(MenuItemSpec::Separator);
        items.push(MenuItemSpec::Action {
            id: action_id,
            text: escape_mnemonic(&text),
        });
    }
    items.push(MenuItemSpec::Separator);
    items.push(MenuItemSpec::Check {
        id: MENU_AUTOSTART.into(),
        text: "开机自启".into(),
        checked: spec.autostart_enabled,
    });
    items.push(MenuItemSpec::Separator);
    items.push(MenuItemSpec::Action {
        id: MENU_QUIT.into(),
        text: "退出".into(),
    });
    items
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayEvent {
    ToggleWindow,
    Start(String),
    Stop(String),
    ToggleAutostart,
    Quit,
}

fn event_from_menu_id(id: &str) -> Option<TrayEvent> {
    match id {
        MENU_TOGGLE_WINDOW => Some(TrayEvent::ToggleWindow),
        MENU_AUTOSTART => Some(TrayEvent::ToggleAutostart),
        MENU_QUIT => Some(TrayEvent::Quit),
        id if id.starts_with(START_PREFIX) => {
            Some(TrayEvent::Start(id[START_PREFIX.len()..].into()))
        }
        id if id.starts_with(STOP_PREFIX) => Some(TrayEvent::Stop(id[STOP_PREFIX.len()..].into())),
        _ => None,
    }
}

fn install_event_handlers() {
    HANDLER_ONCE.call_once(|| {
        TrayIconEvent::set_event_handler(Some(|event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
                && let Some(tx) = EVENT_SENDER.get()
            {
                let _ = tx.send(TrayEvent::ToggleWindow);
            }
        }));
        MenuEvent::set_event_handler(Some(|event: MenuEvent| {
            if let Some(tx) = EVENT_SENDER.get()
                && let Some(ev) = event_from_menu_id(&event.id.0)
            {
                let _ = tx.send(ev);
            }
        }));
    });
}

fn default_icon() -> Result<tray_icon::Icon, String> {
    const SIZE: usize = 16;
    let mut rgba = Vec::with_capacity(SIZE * SIZE * 4);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let border = x == 0 || y == 0 || x == SIZE - 1 || y == SIZE - 1;
            let bar = (4..12).contains(&y)
                && (3..13).contains(&x)
                && (y == 4 || y == 11 || x == 3 || x == 12);
            let pixel = if border {
                [20, 80, 160, 255]
            } else if bar {
                [255, 255, 255, 255]
            } else {
                [40, 130, 220, 255]
            };
            rgba.extend_from_slice(&pixel);
        }
    }
    tray_icon::Icon::from_rgba(rgba, SIZE as u32, SIZE as u32)
        .map_err(|err| format!("生成托盘图标失败: {err}"))
}

fn build_native_menu(spec: &TrayMenuSpec) -> Result<Box<dyn ContextMenu>, String> {
    let menu = Menu::new();
    for item in build_menu_items(spec) {
        let result = match item {
            MenuItemSpec::Action { id, text } => {
                menu.append(&MenuItem::with_id(id, text, true, None))
            }
            MenuItemSpec::Check { id, text, checked } => {
                menu.append(&CheckMenuItem::with_id(id, text, true, checked, None))
            }
            MenuItemSpec::Separator => menu.append(&PredefinedMenuItem::separator()),
        };
        result.map_err(|err| format!("构建托盘菜单失败: {err}"))?;
    }
    Ok(Box::new(menu))
}

pub struct TrayController {
    icon: TrayIcon,
    spec: TrayMenuSpec,
}

impl TrayController {
    pub fn new(spec: TrayMenuSpec) -> Result<(Self, mpsc::Receiver<TrayEvent>), String> {
        let (tx, rx) = mpsc::channel();
        EVENT_SENDER
            .set(tx)
            .map_err(|_| "托盘事件通道已初始化".to_string())?;
        install_event_handlers();
        let icon = TrayIconBuilder::new()
            .with_icon(default_icon()?)
            .with_tooltip("Jump Tunnel")
            .with_menu(build_native_menu(&spec)?)
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .build()
            .map_err(|err| format!("创建托盘图标失败: {err}"))?;
        Ok((Self { icon, spec }, rx))
    }

    /// Rebuild the native menu only when the logical spec changed.
    pub fn sync_menu(&mut self, spec: &TrayMenuSpec) -> Result<(), String> {
        if &self.spec == spec {
            return Ok(());
        }
        self.icon.set_menu(Some(build_native_menu(spec)?));
        self.spec = spec.clone();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{MENU_AUTOSTART, MENU_QUIT, MENU_TOGGLE_WINDOW, MenuItemSpec, TrayMenuSpec};

    #[test]
    fn empty_tunnels_menu_has_toggle_autostart_and_quit() {
        let spec = TrayMenuSpec {
            tunnels: vec![],
            autostart_enabled: false,
        };
        assert_eq!(
            super::build_menu_items(&spec),
            vec![
                MenuItemSpec::Action {
                    id: MENU_TOGGLE_WINDOW.into(),
                    text: "显示/隐藏窗口".into(),
                },
                MenuItemSpec::Separator,
                MenuItemSpec::Check {
                    id: MENU_AUTOSTART.into(),
                    text: "开机自启".into(),
                    checked: false,
                },
                MenuItemSpec::Separator,
                MenuItemSpec::Action {
                    id: MENU_QUIT.into(),
                    text: "退出".into(),
                },
            ]
        );
    }

    #[test]
    fn running_tunnel_gets_stop_and_stopped_gets_start() {
        let spec = TrayMenuSpec {
            tunnels: vec![
                ("prod".into(), "生产 MySQL".into(), true),
                ("dev".into(), "测试 & 开发".into(), false),
            ],
            autostart_enabled: true,
        };
        assert_eq!(
            super::build_menu_items(&spec),
            vec![
                MenuItemSpec::Action {
                    id: MENU_TOGGLE_WINDOW.into(),
                    text: "显示/隐藏窗口".into(),
                },
                MenuItemSpec::Separator,
                MenuItemSpec::Action {
                    id: "stop:prod".into(),
                    text: "停止 生产 MySQL".into(),
                },
                MenuItemSpec::Separator,
                MenuItemSpec::Action {
                    id: "start:dev".into(),
                    text: "启动 测试 && 开发".into(),
                },
                MenuItemSpec::Separator,
                MenuItemSpec::Check {
                    id: MENU_AUTOSTART.into(),
                    text: "开机自启".into(),
                    checked: true,
                },
                MenuItemSpec::Separator,
                MenuItemSpec::Action {
                    id: MENU_QUIT.into(),
                    text: "退出".into(),
                },
            ]
        );
    }

    #[test]
    fn menu_ids_are_unique() {
        let spec = TrayMenuSpec {
            tunnels: vec![
                ("a".into(), "A".into(), true),
                ("b".into(), "B".into(), false),
            ],
            autostart_enabled: false,
        };
        let ids: Vec<String> = super::build_menu_items(&spec)
            .into_iter()
            .filter_map(|item| match item {
                MenuItemSpec::Action { id, .. } | MenuItemSpec::Check { id, .. } => Some(id),
                MenuItemSpec::Separator => None,
            })
            .collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(ids.len(), unique.len());
        assert!(ids.contains(&"stop:a".to_string()));
        assert!(ids.contains(&"start:b".to_string()));
    }

    #[test]
    fn menu_event_ids_dispatch_to_tray_events() {
        assert_eq!(
            super::event_from_menu_id("toggle-window"),
            Some(super::TrayEvent::ToggleWindow)
        );
        assert_eq!(
            super::event_from_menu_id("autostart"),
            Some(super::TrayEvent::ToggleAutostart)
        );
        assert_eq!(
            super::event_from_menu_id("quit"),
            Some(super::TrayEvent::Quit)
        );
        assert_eq!(
            super::event_from_menu_id("start:prod-mysql"),
            Some(super::TrayEvent::Start("prod-mysql".into()))
        );
        assert_eq!(
            super::event_from_menu_id("stop:dev"),
            Some(super::TrayEvent::Stop("dev".into()))
        );
        assert_eq!(super::event_from_menu_id("unknown"), None);
    }
}

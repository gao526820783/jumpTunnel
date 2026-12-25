pub trait AutoStart: Send + Sync {
    fn is_enabled(&self) -> bool;
    fn set_enabled(&self, enabled: bool) -> Result<(), String>;
}

pub struct SystemAutoStart {
    inner: auto_launch::AutoLaunch,
}

impl SystemAutoStart {
    pub fn new() -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let mut builder = auto_launch::AutoLaunchBuilder::new();
        builder
            .set_app_name("jump-tunnel")
            .set_app_path(&exe.to_string_lossy());
        #[cfg(windows)]
        builder.set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser);
        let inner = builder.build().map_err(|e| e.to_string())?;
        Ok(Self { inner })
    }
}

impl AutoStart for SystemAutoStart {
    fn is_enabled(&self) -> bool {
        self.inner.is_enabled().unwrap_or(false)
    }

    fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            self.inner.enable().map_err(|e| e.to_string())
        } else {
            self.inner.disable().map_err(|e| e.to_string())
        }
    }
}

pub fn sync_autostart(manager: &dyn AutoStart, enabled: bool) -> Result<bool, String> {
    if manager.is_enabled() != enabled {
        manager.set_enabled(enabled)?;
    }
    Ok(manager.is_enabled())
}

#[cfg(test)]
mod tests {
    use super::{AutoStart, sync_autostart};
    use std::sync::Mutex;

    struct FakeAutoStart {
        enabled: Mutex<bool>,
        calls: Mutex<Vec<bool>>,
    }

    impl FakeAutoStart {
        fn new(enabled: bool) -> Self {
            Self {
                enabled: Mutex::new(enabled),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<bool> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl AutoStart for FakeAutoStart {
        fn is_enabled(&self) -> bool {
            *self.enabled.lock().unwrap()
        }

        fn set_enabled(&self, enabled: bool) -> Result<(), String> {
            self.calls.lock().unwrap().push(enabled);
            *self.enabled.lock().unwrap() = enabled;
            Ok(())
        }
    }

    #[test]
    fn sync_skips_when_already_matching() {
        let off = FakeAutoStart::new(false);
        assert_eq!(sync_autostart(&off, false), Ok(false));
        assert!(off.calls().is_empty());

        let on = FakeAutoStart::new(true);
        assert_eq!(sync_autostart(&on, true), Ok(true));
        assert!(on.calls().is_empty());
    }

    #[test]
    fn sync_enables_when_disabled() {
        let fake = FakeAutoStart::new(false);
        assert_eq!(sync_autostart(&fake, true), Ok(true));
        assert_eq!(fake.calls(), vec![true]);
        assert!(fake.is_enabled());
    }

    #[test]
    fn sync_disables_when_enabled() {
        let fake = FakeAutoStart::new(true);
        assert_eq!(sync_autostart(&fake, false), Ok(false));
        assert_eq!(fake.calls(), vec![false]);
        assert!(!fake.is_enabled());
    }
}

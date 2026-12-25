use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

const DEFAULT_VERSION: u32 = 1;

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    unsafe extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }

    let from_wide: Vec<u16> = OsStr::new(from).encode_wide().chain(Some(0)).collect();
    let to_wide: Vec<u16> = OsStr::new(to).encode_wide().chain(Some(0)).collect();
    for attempt in 0..10 {
        let ok = unsafe {
            MoveFileExW(
                from_wide.as_ptr(),
                to_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        // Windows Defender / indexers can briefly hold a handle on the target.
        let transient = err.raw_os_error() == Some(5) || err.raw_os_error() == Some(32);
        if !transient || attempt == 9 {
            return Err(err);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unreachable!()
}

#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

fn default_version() -> u32 {
    DEFAULT_VERSION
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelMode {
    Background,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyKind {
    /// Standard two-hop OpenSSH connection using `-J jump -p target_port user@target`.
    #[default]
    Ssh,
    /// JumpServer KoKo direct asset login: encodes `jump_user@target_user@target_host`
    /// into the SSH destination and connects to JumpServer's SSH port (usually 2222).
    JumpServer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelConfig {
    pub id: String,
    pub name: String,
    pub mode: TunnelMode,
    #[serde(default)]
    pub proxy: ProxyKind,
    pub local_host: String,
    pub local_port: u16,
    pub jump_host: String,
    pub jump_port: u16,
    pub jump_user: String,
    pub target_host: String,
    pub target_port: u16,
    pub target_user: String,
    pub remote_host: String,
    pub remote_port: u16,
    pub extra_args: Vec<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("invalid port: {0}")]
    InvalidPort(u16),
    #[error("field must not be empty: {0}")]
    EmptyField(&'static str),
    #[error("local_host must be 127.0.0.1 or localhost, got: {0}")]
    InvalidLocalHost(String),
    #[error("field contains characters reserved for KoKo asset routing: {0}")]
    InvalidField(&'static str),
    #[error("failed to parse config TOML: {0}")]
    Parse(String),
    #[error("failed to serialize config TOML: {0}")]
    Serialize(String),
    #[error("config io error: {0}")]
    Io(String),
}

impl From<io::Error> for ConfigError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFile {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub jumpserver_api: crate::jumpserver::JumpServerApiConfig,
    pub tunnels: Vec<TunnelConfig>,
}

impl ConfigFile {
    pub fn default_path() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            dirs::data_dir().map(|d| d.join("jump-tunnel").join("config.toml"))
        }
        #[cfg(target_os = "macos")]
        {
            dirs::home_dir().map(|h| h.join("Library/Application Support/jump-tunnel/config.toml"))
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            dirs::home_dir().map(|h| h.join(".config/jump-tunnel/config.toml"))
        }
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self {
                version: DEFAULT_VERSION,
                jumpserver_api: crate::jumpserver::JumpServerApiConfig::default(),
                autostart: false,
                tunnels: Vec::new(),
            });
        }
        let content = fs::read_to_string(path)?;
        let file: Self =
            toml::from_str(&content).map_err(|err| ConfigError::Parse(err.to_string()))?;
        for tunnel in &file.tunnels {
            tunnel.validate()?;
        }
        Ok(file)
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content =
            toml::to_string_pretty(self).map_err(|err| ConfigError::Serialize(err.to_string()))?;
        let tmp = path.with_extension(format!("toml.tmp-{}", std::process::id()));
        let result = (|| -> Result<(), ConfigError> {
            fs::write(&tmp, content).map_err(|err| ConfigError::Io(format!("write tmp: {err}")))?;
            replace_file(&tmp, path)
                .map_err(|err| ConfigError::Io(format!("replace config: {err}")))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
}

impl TunnelConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut ports = vec![self.local_port, self.jump_port, self.remote_port];
        if self.proxy == ProxyKind::Ssh {
            ports.push(self.target_port);
        }
        for port in ports {
            if !(1..=65535).contains(&port) {
                return Err(ConfigError::InvalidPort(port));
            }
        }

        for (field, value) in [
            ("name", &self.name),
            ("jump_host", &self.jump_host),
            ("target_host", &self.target_host),
        ] {
            if value.trim().is_empty() {
                return Err(ConfigError::EmptyField(field));
            }
        }
        // JumpServer connection-token tunnels derive the user from the Access
        // Key and discover the asset system account automatically, so both
        // fields may be blank in that mode.
        if self.proxy == ProxyKind::Ssh {
            for (field, value) in [
                ("jump_user", &self.jump_user),
                ("target_user", &self.target_user),
            ] {
                if value.trim().is_empty() {
                    return Err(ConfigError::EmptyField(field));
                }
            }
        }

        if self.local_host != "127.0.0.1" && self.local_host != "localhost" {
            return Err(ConfigError::InvalidLocalHost(self.local_host.clone()));
        }

        if self.proxy == ProxyKind::JumpServer {
            // KoKo's `#` format splits the SSH username into
            // `jump_user#target_user#target_host`; '@' is allowed in jump_user
            // (email-style accounts), because OpenSSH splits at the last '@'.
            for (field, value) in [
                ("jump_user", &self.jump_user),
                ("target_user", &self.target_user),
                ("target_host", &self.target_host),
            ] {
                if value
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '#')
                {
                    return Err(ConfigError::InvalidField(field));
                }
            }
            if self
                .jump_host
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(ConfigError::InvalidField("jump_host"));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigError, ConfigFile, ProxyKind, TunnelConfig, TunnelMode};
    use serde::{Deserialize, Serialize};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "jump-tunnel-test-{}-{}-{}",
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

    fn valid_config() -> TunnelConfig {
        TunnelConfig {
            id: "prod-mysql".into(),
            name: "生产 MySQL".into(),
            mode: TunnelMode::Background,
            proxy: super::ProxyKind::Ssh,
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
    fn valid_config_passes() {
        assert_eq!(valid_config().validate(), Ok(()));
        let mut localhost = valid_config();
        localhost.local_host = "localhost".into();
        assert_eq!(localhost.validate(), Ok(()));
    }

    #[test]
    fn rejects_zero_port() {
        let mut cfg = valid_config();
        cfg.local_port = 0;
        assert!(matches!(cfg.validate(), Err(ConfigError::InvalidPort(_))));

        let mut cfg = valid_config();
        cfg.jump_port = 0;
        assert!(matches!(cfg.validate(), Err(ConfigError::InvalidPort(_))));

        let mut cfg = valid_config();
        cfg.target_port = 0;
        assert!(matches!(cfg.validate(), Err(ConfigError::InvalidPort(_))));

        let mut cfg = valid_config();
        cfg.remote_port = 0;
        assert!(matches!(cfg.validate(), Err(ConfigError::InvalidPort(_))));
    }

    #[test]
    fn rejects_empty_host() {
        for field in [
            "name",
            "jump_host",
            "target_host",
            "jump_user",
            "target_user",
        ] {
            let mut cfg = valid_config();
            match field {
                "name" => cfg.name = String::new(),
                "jump_host" => cfg.jump_host = "   ".into(),
                "target_host" => cfg.target_host = String::new(),
                "jump_user" => cfg.jump_user = String::new(),
                "target_user" => cfg.target_user = String::new(),
                _ => unreachable!(),
            }
            assert!(
                matches!(cfg.validate(), Err(ConfigError::EmptyField(_))),
                "expected EmptyField for {field}"
            );
        }
    }

    #[test]
    fn rejects_non_loopback_local_host() {
        let mut cfg = valid_config();
        cfg.local_host = "0.0.0.0".into();
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidLocalHost(_))
        ));

        let mut cfg = valid_config();
        cfg.local_host = "192.168.1.10".into();
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidLocalHost(_))
        ));
    }

    #[test]
    fn mode_serde_lowercase() {
        #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
        struct Wrapper {
            mode: TunnelMode,
        }

        assert_eq!(
            toml::to_string(&Wrapper {
                mode: TunnelMode::Background
            })
            .unwrap(),
            "mode = \"background\"\n"
        );
        assert_eq!(
            toml::to_string(&Wrapper {
                mode: TunnelMode::Terminal
            })
            .unwrap(),
            "mode = \"terminal\"\n"
        );
        assert_eq!(
            toml::from_str::<Wrapper>("mode = \"background\"\n")
                .unwrap()
                .mode,
            TunnelMode::Background
        );
        assert_eq!(
            toml::from_str::<Wrapper>("mode = \"terminal\"\n")
                .unwrap()
                .mode,
            TunnelMode::Terminal
        );
    }

    #[test]
    fn round_trip() {
        let tmp = TempDir::new("round_trip");
        let path = tmp.path().join("config.toml");
        let file = ConfigFile {
            version: 1,
            jumpserver_api: crate::jumpserver::JumpServerApiConfig::default(),
            autostart: false,
            tunnels: vec![valid_config()],
        };

        file.save(&path).unwrap();
        let loaded = ConfigFile::load(&path).unwrap();
        assert_eq!(loaded, file);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("id = \"prod-mysql\"")
        );
    }

    #[test]
    fn autostart_round_trip_and_legacy_default() {
        let tmp = TempDir::new("autostart");
        let path = tmp.path().join("config.toml");

        let file = ConfigFile {
            version: 1,
            jumpserver_api: crate::jumpserver::JumpServerApiConfig::default(),
            autostart: true,
            tunnels: vec![valid_config()],
        };
        file.save(&path).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("autostart = true")
        );
        assert_eq!(ConfigFile::load(&path).unwrap(), file);

        let legacy = r#"version = 1
[[tunnels]]
id = "prod-mysql"
name = "生产 MySQL"
mode = "background"
local_host = "127.0.0.1"
local_port = 13306
jump_host = "jump.example.com"
jump_port = 22
jump_user = "ops"
target_host = "10.0.0.5"
target_port = 6622
target_user = "deploy"
remote_host = "127.0.0.1"
remote_port = 3306
extra_args = []
"#;
        fs::write(&path, legacy).unwrap();
        let loaded = ConfigFile::load(&path).unwrap();
        assert!(!loaded.autostart, "旧配置缺省 autostart 应为 false");
        assert_eq!(loaded.tunnels, vec![valid_config()]);
    }

    #[test]
    fn missing_file_is_empty() {
        let tmp = TempDir::new("missing_file");
        let loaded = ConfigFile::load(&tmp.path().join("nonexistent.toml")).unwrap();
        assert_eq!(
            loaded,
            ConfigFile {
                version: 1,
                jumpserver_api: crate::jumpserver::JumpServerApiConfig::default(),
                autostart: false,
                tunnels: vec![],
            }
        );
    }

    #[test]
    fn load_rejects_invalid_local_host() {
        let tmp = TempDir::new("load_invalid_host");
        let path = tmp.path().join("config.toml");
        let mut cfg = valid_config();
        cfg.local_host = "0.0.0.0".into();
        let toml = toml::to_string_pretty(&ConfigFile {
            version: 1,
            jumpserver_api: crate::jumpserver::JumpServerApiConfig::default(),
            autostart: false,
            tunnels: vec![cfg],
        })
        .unwrap();
        fs::write(&path, toml).unwrap();
        assert!(matches!(
            ConfigFile::load(&path),
            Err(ConfigError::InvalidLocalHost(ref host)) if host == "0.0.0.0"
        ));
    }

    #[test]
    fn load_rejects_zero_port() {
        let tmp = TempDir::new("load_invalid_port");
        let path = tmp.path().join("config.toml");
        let mut cfg = valid_config();
        cfg.local_port = 0;
        let toml = toml::to_string_pretty(&ConfigFile {
            version: 1,
            jumpserver_api: crate::jumpserver::JumpServerApiConfig::default(),
            autostart: false,
            tunnels: vec![cfg],
        })
        .unwrap();
        fs::write(&path, toml).unwrap();
        assert!(matches!(
            ConfigFile::load(&path),
            Err(ConfigError::InvalidPort(0))
        ));
    }

    #[test]
    fn corrupt_toml_returns_parse_error() {
        let tmp = TempDir::new("corrupt_toml");
        let path = tmp.path().join("bad.toml");
        fs::write(&path, "version = = = broken [[[").unwrap();
        assert!(matches!(
            ConfigFile::load(&path),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn save_creates_parent_dir() {
        let tmp = TempDir::new("parent_dir");
        let path = tmp.path().join("nested").join("deep").join("config.toml");
        let file = ConfigFile {
            version: 1,
            jumpserver_api: crate::jumpserver::JumpServerApiConfig::default(),
            autostart: false,
            tunnels: vec![valid_config()],
        };

        file.save(&path).unwrap();
        assert!(path.is_file());
        assert_eq!(ConfigFile::load(&path).unwrap(), file);
    }

    #[cfg(windows)]
    fn path_exists(path: &Path) -> bool {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        unsafe extern "system" {
            fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
        }
        let wide: Vec<u16> = OsStr::new(path).encode_wide().chain(Some(0)).collect();
        unsafe { GetFileAttributesW(wide.as_ptr()) != u32::MAX }
    }

    #[cfg(not(windows))]
    fn path_exists(path: &Path) -> bool {
        path.exists()
    }

    #[test]
    fn save_overwrites_existing_file_atomically_without_tmp_leftover() {
        use std::sync::atomic::AtomicBool;
        use std::thread;
        use std::time::{Duration, Instant};

        let tmp = TempDir::new("atomic_save");
        let path = tmp.path().join("config.toml");
        let first = ConfigFile {
            version: 1,
            jumpserver_api: crate::jumpserver::JumpServerApiConfig::default(),
            autostart: false,
            tunnels: vec![valid_config()],
        };
        first.save(&path).unwrap();
        let initial = fs::read(&path).unwrap();

        let removed_flag = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let watcher = {
            let path = path.clone();
            let removed = Arc::clone(&removed_flag);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if !path_exists(&path) {
                        removed.store(true, Ordering::Relaxed);
                    }
                }
            })
        };

        let big = ConfigFile {
            version: 1,
            jumpserver_api: crate::jumpserver::JumpServerApiConfig::default(),
            autostart: false,
            tunnels: (0..200)
                .map(|i| {
                    let mut cfg = valid_config();
                    cfg.id = format!("tunnel-{i}");
                    cfg.name = format!("隧道 {i}");
                    cfg
                })
                .collect(),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut count = 0;
        while Instant::now() < deadline {
            big.save(&path).unwrap();
            count += 1;
            if removed_flag.load(Ordering::Relaxed) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
        stop.store(true, Ordering::Relaxed);
        watcher.join().unwrap();

        assert!(
            !removed_flag.load(Ordering::Relaxed),
            "target file disappeared during save (non-atomic remove+rename)"
        );
        assert_ne!(
            fs::read(&path).unwrap(),
            initial,
            "content was not overwritten"
        );
        assert_eq!(ConfigFile::load(&path).unwrap(), big);
        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "config.toml")
            .collect();
        assert!(leftovers.is_empty(), "tmp files left behind: {leftovers:?}");
        assert!(count >= 1);
    }

    #[test]
    fn jumpserver_ignores_target_port_and_rejects_delimiters() {
        let mut cfg = valid_config();
        cfg.proxy = super::ProxyKind::JumpServer;
        cfg.jump_port = 2222;
        cfg.target_port = 0;
        assert_eq!(cfg.validate(), Ok(()));

        for bad in ["a#b", "a b", "a\tb", "a\nb"] {
            let mut cfg = cfg.clone();
            cfg.target_user = bad.into();
            assert!(
                matches!(cfg.validate(), Err(ConfigError::InvalidField(_))),
                "expected InvalidField for target_user={bad:?}"
            );
            let mut cfg = cfg.clone();
            cfg.jump_user = bad.into();
            assert!(
                matches!(cfg.validate(), Err(ConfigError::InvalidField(_))),
                "expected InvalidField for jump_user={bad:?}"
            );
            let mut cfg = cfg.clone();
            cfg.target_host = bad.into();
            assert!(
                matches!(cfg.validate(), Err(ConfigError::InvalidField(_))),
                "expected InvalidField for target_host={bad:?}"
            );
        }

        // Email-style JumpServer usernames contain '@' and must be accepted.
        cfg.jump_user = "zhangsan@company.com".into();
        assert_eq!(cfg.validate(), Ok(()));
    }

    #[test]
    fn legacy_config_defaults_to_ssh_proxy() {
        let tmp = TempDir::new("legacy-proxy");
        let path = tmp.path().join("config.toml");
        let legacy = r#"version = 1
autostart = false

[[tunnels]]
id = "legacy"
name = "旧配置"
mode = "background"
local_host = "127.0.0.1"
local_port = 13306
jump_host = "jump.example.com"
jump_port = 22
jump_user = "ops"
target_host = "10.0.0.5"
target_port = 6622
target_user = "deploy"
remote_host = "127.0.0.1"
remote_port = 3306
extra_args = []
"#;
        fs::write(&path, legacy).unwrap();
        let file = ConfigFile::load(&path).unwrap();
        assert_eq!(file.tunnels.len(), 1);
        assert_eq!(file.tunnels[0].proxy, super::ProxyKind::Ssh);
    }

    #[test]
    fn jumpserver_token_mode_allows_blank_users() {
        let mut cfg = valid_config();
        cfg.proxy = ProxyKind::JumpServer;
        cfg.jump_user.clear();
        cfg.target_user.clear();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn default_path_uses_app_data() {
        let expected = if cfg!(windows) {
            dirs::data_dir().map(|d| d.join("jump-tunnel").join("config.toml"))
        } else if cfg!(target_os = "macos") {
            dirs::home_dir().map(|h| h.join("Library/Application Support/jump-tunnel/config.toml"))
        } else {
            dirs::home_dir().map(|h| h.join(".config/jump-tunnel/config.toml"))
        };
        assert_eq!(ConfigFile::default_path(), expected);
    }
}

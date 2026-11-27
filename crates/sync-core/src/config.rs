use crate::error::{Result, SyncError};
use serde::Deserialize;
use std::path::{Path, PathBuf};

fn default_trash_retention_days() -> u64 {
    30
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub remote: RemoteConfig,
    pub local: LocalConfig,
    pub sync: SyncConfig,
    pub ipc: IpcConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    pub host: String,
    pub port: u16,
    pub share: String,
    pub username: String,
    /// パスワードを読み込む環境変数名 (例: "SHAM_SMB_PASSWORD")。空ならパスワードなし/Guest
    pub password_env: Option<String>,
    pub sentinel_file: String,
    pub probe_timeout_ms: u64,
    /// ローカル検証用: 指定時は SMB の代わりにこのディレクトリを擬似ZFS正本として使う
    pub mock_root: Option<PathBuf>,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 445,
            share: String::new(),
            username: String::new(),
            password_env: None,
            sentinel_file: ".vfs_root_marker".to_string(),
            probe_timeout_ms: 2000,
            mock_root: None,
        }
    }
}

impl RemoteConfig {
    pub fn resolve_password(&self) -> String {
        match self.password_env.as_deref() {
            Some(env_name) if !env_name.is_empty() => std::env::var(env_name).unwrap_or_default(),
            _ => String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LocalConfig {
    pub mount_point: PathBuf,
    pub cache_dir: PathBuf,
    pub db_path: PathBuf,
    pub min_free_gb: u64,
    /// ローカル専用の削除退避ディレクトリ (未指定時は <mount_point>_trash)
    pub trash_dir: Option<PathBuf>,
    /// SHAM_trash の保持日数 (デフォルト: 30日)
    pub trash_retention_days: u64,
    /// 日次ローテーションログ出力ディレクトリ (未指定時は cache_dir の親配下 logs)
    pub log_dir: Option<PathBuf>,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            mount_point: PathBuf::from("SHAM"),
            cache_dir: PathBuf::from("cache"),
            db_path: PathBuf::from("cache/state.db"),
            min_free_gb: 2,
            trash_dir: None,
            trash_retention_days: default_trash_retention_days(),
            log_dir: None,
        }
    }
}

impl LocalConfig {
    pub fn effective_trash_dir(&self) -> PathBuf {
        if let Some(ref p) = self.trash_dir {
            return p.clone();
        }
        let name = self
            .mount_point
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("SHAM");
        match self.mount_point.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(format!("{name}_trash")),
            _ => PathBuf::from(format!("{name}_trash")),
        }
    }

    pub fn effective_log_dir(&self) -> PathBuf {
        if let Some(ref p) = self.log_dir {
            return p.clone();
        }
        match self.cache_dir.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join("logs"),
            _ => PathBuf::from("logs"),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    pub reconcile_interval_sec: u64,
    pub writeback_debounce_ms: u64,
    pub quiet_period_sec: u64,
    pub delete_breaker_min_count: usize,
    pub delete_breaker_ratio: f64,
    pub orphan_tmp_gc_sec: u64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            reconcile_interval_sec: 30,
            writeback_debounce_ms: 2500,
            quiet_period_sec: 3,
            delete_breaker_min_count: 10,
            delete_breaker_ratio: 0.05,
            orphan_tmp_gc_sec: 3600,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct IpcConfig {
    pub socket_path: PathBuf,
    pub trigger_bind: String,
}

impl Default for IpcConfig {
    fn default() -> Self {
        #[cfg(windows)]
        let socket_path = PathBuf::from(r"\\.\pipe\sham");
        #[cfg(not(windows))]
        let socket_path = PathBuf::from("/tmp/sham.sock");

        Self {
            socket_path,
            trigger_bind: "127.0.0.1:19876".to_string(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        toml::from_str(&raw).map_err(|e| SyncError::Config(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_empty_config_uses_defaults() {
        let cfg: Config = toml::from_str("").expect("empty config should deserialize");
        assert_eq!(cfg.remote.port, 445);
        assert_eq!(cfg.remote.sentinel_file, ".vfs_root_marker");
        assert_eq!(cfg.local.trash_retention_days, 30);
        assert_eq!(cfg.sync.reconcile_interval_sec, 30);
        assert_eq!(cfg.sync.delete_breaker_min_count, 10);
        assert_eq!(cfg.ipc.trigger_bind, "127.0.0.1:19876");
    }

    #[test]
    fn parse_partial_legacy_config_succeeds() {
        let legacy = r#"
[remote]
host = "100.73.125.89"
share = "shamtest"
username = "admin"

[local]
mount_point = "C:\\Users\\test\\SHAM"
cache_dir = "C:\\dev\\sham\\cache"
db_path = "C:\\dev\\sham\\cache\\state.db"
"#;
        let cfg: Config = toml::from_str(legacy).expect("partial legacy config should deserialize");
        assert_eq!(cfg.remote.host, "100.73.125.89");
        assert_eq!(cfg.remote.port, 445);
        assert_eq!(cfg.remote.probe_timeout_ms, 2000);
        assert_eq!(cfg.local.min_free_gb, 2);
        assert_eq!(cfg.local.trash_retention_days, 30);
        assert_eq!(cfg.sync.orphan_tmp_gc_sec, 3600);
        assert!(!cfg.ipc.trigger_bind.is_empty());
    }
}

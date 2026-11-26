use crate::error::{Result, SyncError};
use serde::Deserialize;
use std::path::{Path, PathBuf};

fn default_trash_retention_days() -> u64 {
    30
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub remote: RemoteConfig,
    pub local: LocalConfig,
    pub sync: SyncConfig,
    pub ipc: IpcConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RemoteConfig {
    pub host: String,
    pub port: u16,
    pub share: String,
    #[serde(default)]
    pub username: String,
    /// パスワードを読み込む環境変数名 (例: "SHAM_SMB_PASSWORD")。空ならパスワードなし/Guest
    #[serde(default)]
    pub password_env: Option<String>,
    pub sentinel_file: String,
    pub probe_timeout_ms: u64,
    /// ローカル検証用: 指定時は SMB の代わりにこのディレクトリを擬似ZFS正本として使う
    #[serde(default)]
    pub mock_root: Option<PathBuf>,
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
pub struct LocalConfig {
    pub mount_point: PathBuf,
    pub cache_dir: PathBuf,
    pub db_path: PathBuf,
    pub min_free_gb: u64,
    /// ローカル専用の削除退避ディレクトリ (未指定時は <mount_point>_trash)
    #[serde(default)]
    pub trash_dir: Option<PathBuf>,
    /// SHAM_trash の保持日数 (デフォルト: 30日)
    #[serde(default = "default_trash_retention_days")]
    pub trash_retention_days: u64,
    /// 日次ローテーションログ出力ディレクトリ (未指定時は cache_dir の親配下 logs)
    #[serde(default)]
    pub log_dir: Option<PathBuf>,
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
pub struct SyncConfig {
    pub reconcile_interval_sec: u64,
    pub writeback_debounce_ms: u64,
    pub quiet_period_sec: u64,
    pub delete_breaker_min_count: usize,
    pub delete_breaker_ratio: f64,
    pub orphan_tmp_gc_sec: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IpcConfig {
    pub socket_path: PathBuf,
    pub trigger_bind: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        toml::from_str(&raw).map_err(|e| SyncError::Config(e.to_string()))
    }
}

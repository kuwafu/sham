use crate::error::{Result, SyncError};
use serde::Deserialize;
use std::path::{Path, PathBuf};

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

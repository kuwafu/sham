use thiserror::Error;

pub type Result<T> = std::result::Result<T, SyncError>;

#[derive(Debug, Error)]
pub enum SyncError {
    #[error("config error: {0}")]
    Config(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("path is busy or locked: {0}")]
    Busy(String),
    #[error("sentinel missing: share appears unhealthy")]
    SentinelMissing,
    #[error("mass-delete circuit breaker tripped: count={count}, ratio={ratio:.2}")]
    CircuitBreakerTripped { count: usize, ratio: f64 },
    #[error("insufficient local disk space")]
    DiskFull,
    #[error("remote offline: {0}")]
    Offline(String),
    #[error("conflict detected on {0}")]
    Conflict(String),
}

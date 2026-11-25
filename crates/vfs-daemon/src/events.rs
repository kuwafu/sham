use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "PascalCase")]
pub enum DaemonEvent {
    Hydrated {
        path: String,
        ts: i64,
    },
    Synced {
        path: String,
        ts: i64,
    },
    ConflictDetected {
        path: String,
        conflict_path: String,
        ts: i64,
    },
    CircuitBreakerTripped {
        count: usize,
        ratio: f64,
        ts: i64,
    },
    SentinelMissing {
        ts: i64,
    },
    Offline {
        backoff_sec: u64,
        ts: i64,
    },
    Online {
        ts: i64,
    },
    Reconciled {
        added: usize,
        deleted: usize,
        ts: i64,
    },
}

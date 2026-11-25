use std::time::{Duration, Instant};
use tokio::net::TcpStream;

/// ADD-04 ①: SMB操作前にTCP疎通を短時間タイムアウトで確認（半死にTailscale遮断用）
pub async fn probe_tcp(host: &str, port: u16, timeout_ms: u64) -> bool {
    let addr = format!("{host}:{port}");
    matches!(
        tokio::time::timeout(Duration::from_millis(timeout_ms), TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// ADD-04 ③: 1s → 2s → 4s → ... 最大60s の指数バックオフ状態管理
#[derive(Debug, Clone)]
pub struct BackoffController {
    failures: u32,
    base_sec: u64,
    max_sec: u64,
    next_allowed: Option<Instant>,
}

impl Default for BackoffController {
    fn default() -> Self {
        Self::new(1, 60)
    }
}

impl BackoffController {
    pub fn new(base_sec: u64, max_sec: u64) -> Self {
        Self {
            failures: 0,
            base_sec: base_sec.max(1),
            max_sec: max_sec.max(1),
            next_allowed: None,
        }
    }

    pub fn current_delay(&self) -> Duration {
        if self.failures == 0 {
            return Duration::ZERO;
        }
        let shift = (self.failures - 1).min(10);
        let secs = self.base_sec.saturating_mul(1u64 << shift).min(self.max_sec);
        Duration::from_secs(secs)
    }

    pub fn record_failure(&mut self, now: Instant) -> Duration {
        self.failures = self.failures.saturating_add(1);
        let delay = self.current_delay();
        self.next_allowed = Some(now + delay);
        delay
    }

    pub fn record_success(&mut self) {
        self.failures = 0;
        self.next_allowed = None;
    }

    pub fn is_ready(&self, now: Instant) -> bool {
        self.next_allowed.map_or(true, |t| now >= t)
    }

    pub fn is_offline(&self) -> bool {
        self.failures > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn backoff_doubles_and_caps_at_60s() {
        let mut b = BackoffController::default();
        let t0 = Instant::now();
        assert_eq!(b.record_failure(t0), Duration::from_secs(1));
        assert_eq!(b.record_failure(t0), Duration::from_secs(2));
        assert_eq!(b.record_failure(t0), Duration::from_secs(4));
        assert_eq!(b.record_failure(t0), Duration::from_secs(8));
        assert_eq!(b.record_failure(t0), Duration::from_secs(16));
        assert_eq!(b.record_failure(t0), Duration::from_secs(32));
        assert_eq!(b.record_failure(t0), Duration::from_secs(60));
        assert_eq!(b.record_failure(t0), Duration::from_secs(60));

        assert!(!b.is_ready(t0 + Duration::from_secs(30)));
        assert!(b.is_ready(t0 + Duration::from_secs(60)));

        b.record_success();
        assert!(!b.is_offline());
        assert!(b.is_ready(t0));
    }

    #[tokio::test]
    async fn probe_tcp_works_against_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(probe_tcp("127.0.0.1", port, 500).await);

        drop(listener);
        assert!(!probe_tcp("127.0.0.1", port, 200).await);
    }
}

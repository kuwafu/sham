use std::process::Command;
use tracing::warn;

pub fn send_alert(title: &str, body: &str) {
    warn!(title, body, "SHAM alert");
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("notify-send")
            .args(["-u", "normal", title, body])
            .spawn();
    }
}

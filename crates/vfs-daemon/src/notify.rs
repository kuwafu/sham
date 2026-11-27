use tracing::warn;

/// OS ネイティブ通知 (Linux: notify-send / Windows: Toast通知 via PowerShell)
pub fn send_alert(title: &str, body: &str) {
    warn!(title, body, "ALERT");

    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("notify-send")
            .args(["-u", "critical", title, body])
            .spawn();
    }

    #[cfg(windows)]
    {
        let safe_title = title.replace(['\r', '\n'], " ").replace('\'', "''");
        let safe_body = body.replace(['\r', '\n'], " ").replace('\'', "''");
        let script = format!(
            "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null; \
             $t = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
             $n = $t.GetElementsByTagName('text'); \
             $n.Item(0).AppendChild($t.CreateTextNode('{safe_title}')) | Out-Null; \
             $n.Item(1).AppendChild($t.CreateTextNode('{safe_body}')) | Out-Null; \
             $toast = [Windows.UI.Notifications.ToastNotification]::new($t); \
             [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('SHAM').Show($toast)"
        );
        let _ = std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
            .spawn();
    }
}

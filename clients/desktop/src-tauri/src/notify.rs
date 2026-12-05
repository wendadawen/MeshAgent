//! 桌面原生系统通知（macOS 走系统通知中心，其它平台只记日志）。通知文字由界面编写。

/// 弹出一条系统通知。
pub fn notify(title: &str, body: &str) {
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display notification \"{}\" with title \"{}\"",
            escape_applescript(body),
            escape_applescript(title),
        );
        std::thread::spawn(move || {
            let _ = std::process::Command::new("osascript")
                .arg("-e")
                .arg(script)
                .status();
        });
    }
    #[cfg(not(target_os = "macos"))]
    tracing::info!(title = %title, body = %body, "当前系统不发送原生通知，仅记录");
}

fn escape_applescript(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '"' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            '\n' | '\r' => escaped.push(' '),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::escape_applescript;

    #[test]
    fn escapes_quotes_slashes_and_newlines() {
        assert_eq!(escape_applescript("a\"\\b\nc"), "a\\\"\\\\b c");
    }
}

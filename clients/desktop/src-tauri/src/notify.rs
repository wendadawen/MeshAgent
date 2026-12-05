//! 桌面原生系统通知实现（实现 `mesh_connector::Notifier` 抽象）。

use mesh_connector::Notifier;
use mesh_protocol::NoticeLevel;

/// 桌面端系统通知发送器。
#[derive(Debug, Default)]
pub struct DesktopNotifier;

impl DesktopNotifier {
    pub fn new() -> Self {
        Self
    }
}

impl Notifier for DesktopNotifier {
    fn notify(&self, title: &str, body: &str, level: NoticeLevel, session_id: Option<&str>) {
        tracing::info!(
            title = %title,
            body = %body,
            ?level,
            session_id = ?session_id,
            "触发桌面通知"
        );
    }
}

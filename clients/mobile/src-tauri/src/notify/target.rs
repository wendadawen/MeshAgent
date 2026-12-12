//! 通知点击定位载荷与有界 ID 映射（与桌面端及前端 `NotifyTarget` 契约严格对齐）。
//!
//! 仅承载真实 ID（`hubId`/`sessionId`/`turnId` 或 `requestId`）与小写 `kind`，绝不嵌入正文、私有路径或凭据。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

const MAX_SENT_TARGETS: usize = 128;
/// 避开 `0`、`i32::MIN`（插件无通知哨兵）及 `KeepAliveService` 固定通知 ID `41001`。
const FIRST_NOTIFICATION_ID: i32 = 50_000;
const KEEP_ALIVE_NOTIFICATION_ID: i32 = 41_001;

/// 通知语义类型（与前端 `NotifyTarget.kind` 保持小写一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyKind {
    Done,
    Failed,
    Approval,
    Question,
}

impl NotifyKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Approval => "approval",
            Self::Question => "question",
        }
    }
}

/// 通知点击定位目标（与桌面端 `NotifyTarget` 及前端 `ClientBridge` 签名统一）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyTarget {
    pub hub_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub kind: NotifyKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

fn clean_id(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

impl NotifyTarget {
    /// 构造规范化后的定位目标：拒绝空白/控制字符，确保 `turnId`/`requestId` 与 `kind`、真实 `sessionId` 一致。
    pub fn new(
        hub_id: &str,
        session_id: Option<&str>,
        kind: NotifyKind,
        turn_id: Option<&str>,
        request_id: Option<&str>,
    ) -> Option<Self> {
        let hub_id = clean_id(hub_id)?;
        let session_id = session_id.and_then(clean_id);
        let turn_id = (matches!(kind, NotifyKind::Done | NotifyKind::Failed)
            && session_id.is_some())
        .then(|| turn_id.and_then(clean_id))
        .flatten();
        let request_id = (matches!(kind, NotifyKind::Approval | NotifyKind::Question)
            && session_id.is_some())
        .then(|| request_id.and_then(clean_id))
        .flatten();
        Some(Self {
            hub_id,
            session_id,
            kind,
            turn_id,
            request_id,
        })
    }

    /// 构造仅到 Hub 层的汇总定位目标（用于多条补齐汇总，不伪造会话、轮次或请求 ID）。
    pub fn hub_summary(hub_id: &str, kind: NotifyKind) -> Option<Self> {
        Self::new(hub_id, None, kind, None, None)
    }

    /// 导出写入系统通知 `extra` 的白名单键值对，绝不含标题、正文、路径或凭据。
    pub fn extra_entries(&self) -> Vec<(&'static str, &str)> {
        let mut entries = Vec::with_capacity(4);
        entries.push(("hubId", self.hub_id.as_str()));
        if let Some(session_id) = self.session_id.as_deref() {
            entries.push(("sessionId", session_id));
        }
        entries.push(("kind", self.kind.as_str()));
        if let Some(turn_id) = self.turn_id.as_deref() {
            entries.push(("turnId", turn_id));
        }
        if let Some(request_id) = self.request_id.as_deref() {
            entries.push(("requestId", request_id));
        }
        entries
    }
}

/// 单队列有界 `notification_id -> NotifyTarget` 环形表：弥补 Android `tauri-plugin-notification 2.8.1`
/// 在 `PendingIntent` 中未序列化 `extra` 的缺陷；冷杀重启后自然为空并安全退化。
#[derive(Debug)]
pub(super) struct SentTargetRing {
    next_id: i32,
    entries: VecDeque<(i32, NotifyTarget)>,
}

impl Default for SentTargetRing {
    fn default() -> Self {
        Self {
            next_id: FIRST_NOTIFICATION_ID,
            entries: VecDeque::new(),
        }
    }
}

impl SentTargetRing {
    pub(super) fn register(&mut self, target: NotifyTarget) -> i32 {
        let mut id = self.next_id;
        loop {
            let next = if id >= i32::MAX - 1 {
                FIRST_NOTIFICATION_ID
            } else {
                id + 1
            };
            self.next_id = next;
            if id != 0 && id != i32::MIN && id != KEEP_ALIVE_NOTIFICATION_ID {
                break;
            }
            id = next;
        }
        self.entries.push_back((id, target));
        while self.entries.len() > MAX_SENT_TARGETS {
            self.entries.pop_front();
        }
        id
    }

    pub(super) fn take(&mut self, id: i32) -> Option<NotifyTarget> {
        let pos = self.entries.iter().position(|(k, _)| *k == id)?;
        self.entries.remove(pos).map(|(_, target)| target)
    }

    pub(super) fn remove(&mut self, id: i32) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == id) {
            self.entries.remove(pos);
        }
    }

    pub(super) fn remove_hub(&mut self, hub_id: &str) {
        self.entries.retain(|(_, target)| target.hub_id != hub_id);
    }
}

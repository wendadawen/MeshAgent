//! 系统通知点击定位目标、严格 ID 校验与单槽点击分发器。
//!
//! 桌面端与移动端共用同一份白名单契约与校验规则，绝不嵌入正文、私有路径或凭据。

use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MAX_TITLE_CHARS: usize = 120;
pub(super) const MAX_BODY_CHARS: usize = 240;

/// 判定是否为不可见格式符、BiDi 方向覆写符、行/段分隔符或零宽字符。
pub(super) fn is_invisible_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202F}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// 剥离 ANSI 转义序列（CSI `ESC [ ... @-~`、OSC `ESC ] ... BEL/ST` 与其他双字节 ESC 序列），
/// 并过滤控制符与不可见格式符，最后折叠空白并按 Unicode 字符数截断。
pub(crate) fn sanitize_notice_text(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars.saturating_mul(4)));
    let mut chars = raw.chars().peekable();
    let mut prev_space = true;
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for next in chars.by_ref() {
                        if ('\u{0040}'..='\u{007E}').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch.is_control() || is_invisible_format_char(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
            continue;
        }
        cleaned.push(ch);
        prev_space = false;
    }
    let trimmed = cleaned.trim_end();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out = String::new();
    for ch in trimmed.chars().take(max_chars.saturating_sub(1)) {
        out.push(ch);
    }
    out.push('…');
    out
}

/// 写入通知插件 `extra` 的导航目标键名（仅含白名单定位 ID）。
pub const EXTRA_TARGET_KEY: &str = "meshTarget";
/// 系统通知主体点击动作标识。
pub const TAP_ACTION_ID: &str = "tap";

const MAX_ID_LEN: usize = 256;
/// 单个客户端在系统通知栏最多同时保留的提醒卡片数（同会话覆盖，超限先淘汰最旧的普通完成提醒）。
pub const MAX_VISIBLE_NOTIFICATIONS: usize = 5;
/// 避开 `0`、`i32::MIN`（插件无通知哨兵）及 Android `KeepAliveService` 固定通知 ID `41001`。
pub const FIRST_NOTIFICATION_ID: i32 = 50_000;

/// 通知定位类型（全小写序列化，与前后端 `NotifyTarget.kind` 契约一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyTargetKind {
    Done,
    Failed,
    Approval,
    Question,
}

/// 通知点击定位目标（camelCase，仅含真实定位 ID，不含正文/路径/凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyTarget {
    pub hub_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub kind: NotifyTargetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// 统一 ID 清洗：先拒绝任何控制字符与不可见 BiDi/零宽格式符，再裁剪首尾空格并拒绝空串、超长（>256 字节）与中间空白。
fn sanitize_id(raw: &str) -> Option<String> {
    if raw
        .chars()
        .any(|c| c.is_control() || is_invisible_format_char(c))
    {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ID_LEN || trimmed.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

impl NotifyTarget {
    /// 构造规范化后的定位目标：`hub_id` 非法返回 `None`，并保证 `turnId`/`requestId` 与 `kind`、真实 `sessionId` 一致。
    pub fn new(
        hub_id: &str,
        session_id: Option<&str>,
        kind: NotifyTargetKind,
        turn_id: Option<&str>,
        request_id: Option<&str>,
    ) -> Option<Self> {
        let hub_id = sanitize_id(hub_id)?;
        let session_id = session_id.and_then(sanitize_id);
        let turn_id = (matches!(kind, NotifyTargetKind::Done | NotifyTargetKind::Failed)
            && session_id.is_some())
        .then(|| turn_id.and_then(sanitize_id))
        .flatten();
        let request_id = (matches!(
            kind,
            NotifyTargetKind::Approval | NotifyTargetKind::Question
        ) && session_id.is_some())
        .then(|| request_id.and_then(sanitize_id))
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
    pub fn hub_summary(hub_id: &str, kind: NotifyTargetKind) -> Option<Self> {
        Self::new(hub_id, None, kind, None, None)
    }

    /// 清洗并校验已反序列化的目标，非法时返回 `None`。
    pub fn sanitize(self) -> Option<Self> {
        Self::new(
            &self.hub_id,
            self.session_id.as_deref(),
            self.kind,
            self.turn_id.as_deref(),
            self.request_id.as_deref(),
        )
    }

    /// 校验后编码为插件 `extra` JSON 载荷；非法目标返回 `None` 以退化为普通通知。
    pub fn into_extra_value(self) -> Option<Value> {
        serde_json::to_value(self.sanitize()?).ok()
    }

    /// 从插件 `extra[EXTRA_TARGET_KEY]` 白名单解析并清洗目标，忽略任意多余键。
    pub fn from_extra_value(value: &Value) -> Option<Self> {
        serde_json::from_value::<Self>(value.clone())
            .ok()
            .and_then(Self::sanitize)
    }
}

/// 线程安全的单槽通知点击转发器：维护 `ready` 就绪位与单条 `pending` 目标，保证启动/重载期与运行态互斥消费。
#[derive(Default)]
pub struct NotificationRelay {
    state: Mutex<(bool, Option<NotifyTarget>)>,
}

impl NotificationRelay {
    fn lock(&self) -> MutexGuard<'_, (bool, Option<NotifyTarget>)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 窗口销毁或 WebView 重载时复位就绪位，使重建前到达的点击进入 `pending`。
    pub fn mark_not_ready(&self) {
        self.lock().0 = false;
    }

    /// 前端显式认领并清空暂存目标，同时标记前端已就绪；二次调用返回 `None`。
    pub fn take_pending(&self) -> Option<NotifyTarget> {
        let mut guard = self.lock();
        guard.0 = true;
        guard.1.take()
    }

    /// 路由一次已校验点击：就绪且前端存活时清空残留并直接返回供实时 `emit`，否则写入单条 `pending`。
    pub fn route(&self, target: NotifyTarget, live_available: bool) -> Option<NotifyTarget> {
        let mut guard = self.lock();
        if !live_available {
            guard.0 = false;
        }
        if guard.0 {
            guard.1 = None;
            Some(target)
        } else {
            guard.1 = Some(target);
            None
        }
    }

    /// 单次实时 `emit` 失败时的回存兜底：写入单槽 `pending` 供重载认领，且不复位 `ready`，避免阻断后续实时点击。
    pub fn stash_failed_emit(&self, target: NotifyTarget) {
        self.lock().1 = Some(target);
    }

    /// 移除 Hub 时清理归属该 Hub 的待消费目标，防止跨 Hub 或重配后残留误跳转。
    pub fn clear_hub(&self, hub_id: &str) {
        let mut guard = self.lock();
        if guard.1.as_ref().is_some_and(|t| t.hub_id == hub_id) {
            guard.1 = None;
        }
    }
}

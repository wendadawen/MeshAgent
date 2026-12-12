//! 桌面端系统通知定位契约与点击转发状态机。
//!
//! 锁定插件核实结论（`tauri-plugin-notification 2.8.1` + `notify-rust 4.19.0` + `mac-notification-sys 0.6.15`）：
//! - `NotificationBuilder::extra` 会随 `NotificationData` 序列化后留在插件内存跟踪线程中；
//! - 必须先调用 `Notification::on_action` 注册回调，`desktop.rs::show` 才会走 `show_tracked` 并在用户点击通知时
//!   将 `NotificationResponse::Default` 映射为 `actionId = "tap"` 连同 `extra` 回传；
//! - `notify-rust` 默认走 `NSUserNotificationCenter` 且依赖进程内等待线程，因此进程退出后的跨重启冷启动点击、
//!   历史旧通知点击以及 `remove_active` 撤回均不受锁定插件支持；`mesh_take_pending_notification` 仅承接
//!   当前进程启动或主窗口重建期间前端尚未就绪时的待消费点击。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::Runtime;
use tauri_plugin_notification::{ActionPerformed, NotificationBuilder};

/// 写入插件 `extra` 的导航目标键名（仅含定位 ID，不含消息正文、路径或凭据）。
pub const EXTRA_TARGET_KEY: &str = "meshTarget";
/// 写入插件 `extra` 的进程内点击去重序号键名（仅用于桌面壳内部去重，不转发给前端）。
pub const EXTRA_CLICK_ID_KEY: &str = "meshClickId";
/// 锁定插件在桌面端点击通知本体时上报的动作标识。
pub const TAP_ACTION_ID: &str = "tap";

const MAX_ID_LEN: usize = 256;
const MAX_DEDUP_IDS: usize = 128;

/// 通知定位类型（与 `docs/DESIGN.md` §6.4 冻结契约一致，小写序列化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyTargetKind {
    Done,
    Failed,
    Approval,
    Question,
}

/// 通知点击定位载荷（camelCase，仅包含真实导航 ID，严禁携带消息正文、文件路径或凭据）。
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

impl NotifyTarget {
    /// 清洗并校验导航 ID：必须存在合法 `hub_id`，可选 ID 若含控制字符、空白或超长则丢弃。
    pub fn sanitize(self) -> Option<Self> {
        let hub_id = sanitize_id(&self.hub_id)?;
        Some(Self {
            hub_id,
            session_id: sanitize_opt_id(self.session_id.as_deref()),
            kind: self.kind,
            turn_id: sanitize_opt_id(self.turn_id.as_deref()),
            request_id: sanitize_opt_id(self.request_id.as_deref()),
        })
    }
}

fn sanitize_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ID_LEN
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn sanitize_opt_id(raw: Option<&str>) -> Option<String> {
    raw.and_then(sanitize_id)
}

/// 从 `ActionPerformed` 解析出的点击结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedNotificationTap {
    pub click_id: Option<u64>,
    pub target: Option<NotifyTarget>,
}

/// 解析插件回调：仅接受点击通知本体（`"tap"`），且只从 `extra` 读取白名单导航目标与去重编号，
/// 绝不读取或转发通知 `title`、`body` 或任何未声明字段。
pub fn parse_action(action: &ActionPerformed) -> Option<ParsedNotificationTap> {
    if action.action_id() != TAP_ACTION_ID {
        return None;
    }
    let Some(extra) = action.notification().map(|n| n.extra()) else {
        return Some(ParsedNotificationTap {
            click_id: None,
            target: None,
        });
    };
    let click_id = extra.get(EXTRA_CLICK_ID_KEY).and_then(Value::as_u64);
    let target = extra
        .get(EXTRA_TARGET_KEY)
        .and_then(|value| serde_json::from_value::<NotifyTarget>(value.clone()).ok())
        .and_then(NotifyTarget::sanitize);
    Some(ParsedNotificationTap { click_id, target })
}

/// 编码合法导航目标与进程内去重编号；普通无目标通知或无效目标返回 `None`，调用方照常展示普通通知。
pub fn encode_target_extra(
    relay: &NotificationClickRelay,
    target: Option<NotifyTarget>,
) -> Option<(Value, u64)> {
    let raw = target?;
    let Some(clean) = raw.sanitize() else {
        tracing::warn!("忽略无效通知定位目标，降级发送普通通知");
        return None;
    };
    match serde_json::to_value(&clean) {
        Ok(value) => Some((value, relay.allocate_click_id())),
        Err(err) => {
            tracing::warn!("序列化通知定位目标失败，降级发送普通通知: {err}");
            None
        }
    }
}

/// 将合法的导航目标与进程内去重编号写入 `NotificationBuilder::extra`；
/// 普通无目标通知或目标非法时保持原 builder 不变，绝不吞掉通知展示。
pub fn attach_target_extra<R: Runtime>(
    builder: NotificationBuilder<R>,
    relay: &NotificationClickRelay,
    target: Option<NotifyTarget>,
) -> NotificationBuilder<R> {
    let Some((value, click_id)) = encode_target_extra(relay, target) else {
        return builder;
    };
    builder
        .extra(EXTRA_TARGET_KEY, value)
        .extra(EXTRA_CLICK_ID_KEY, click_id)
}

/// 通知点击分发决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickDispatch {
    /// 前端已就绪且主窗口存活：直接通过 `mesh://bridge-event` 推送 `notification_clicked`。
    Emit(NotifyTarget),
    /// 前端尚未就绪（启动期或窗口重建期）：仅写入单条 `pending`，等待显式 take。
    StoredPending,
    /// 同一通知点击已处理过，或目标无效：忽略，防止重复导航。
    Duplicate,
}

#[derive(Default)]
struct RelayState {
    frontend_ready: bool,
    pending: Option<NotifyTarget>,
    handled_click_ids: VecDeque<u64>,
}

/// 桌面端通知点击转发与冷启动/运行态去重状态机。
///
/// 规则：
/// - 启动或主窗口销毁重建前（`frontend_ready == false`）：点击只暂存单条最新目标到 `pending`，不同时 `emit`；
/// - 前端调用 `mesh_take_pending_notification`：原子取走并清空 `pending`，同时标记 `frontend_ready = true`；
/// - 运行态（`frontend_ready == true` 且主窗口存活）：点击直接 `emit`，不写 `pending`，避免运行态与 take 重复；
/// - 相同 `click_id` 跨冷启动与运行态均只处理一次。
#[derive(Default)]
pub struct NotificationClickRelay {
    next_click_id: AtomicU64,
    inner: Mutex<RelayState>,
}

impl NotificationClickRelay {
    /// 分配进程内单调递增的通知点击去重编号（从 1 开始）。
    pub fn allocate_click_id(&self) -> u64 {
        self.next_click_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 主窗口销毁或需要重建时复位就绪态，使新窗口加载前的点击进入 `pending`。
    pub fn mark_not_ready(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.frontend_ready = false;
    }

    /// 前端显式取走待消费的冷启动/窗口重建点击目标，并切换为运行态。
    pub fn take_pending(&self) -> Option<NotifyTarget> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.frontend_ready = true;
        guard.pending.take()
    }

    /// 处理一次带导航目标的通知点击，返回应立即 `emit`、已暂存 `pending` 还是去重忽略。
    pub fn on_click(
        &self,
        click_id: Option<u64>,
        target: NotifyTarget,
        window_existed: bool,
    ) -> ClickDispatch {
        let Some(clean) = target.sanitize() else {
            return ClickDispatch::Duplicate;
        };
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(id) = click_id {
            if guard.handled_click_ids.contains(&id) {
                return ClickDispatch::Duplicate;
            }
            if guard.handled_click_ids.len() >= MAX_DEDUP_IDS {
                guard.handled_click_ids.pop_front();
            }
            guard.handled_click_ids.push_back(id);
        }
        if !window_existed {
            guard.frontend_ready = false;
        }
        if guard.frontend_ready {
            ClickDispatch::Emit(clean)
        } else {
            guard.pending = Some(clean);
            ClickDispatch::StoredPending
        }
    }

    /// 运行态 `emit` 失败时回退到 `pending` 并复位就绪态，防止窗口异常瞬间丢点击。
    pub fn restore_pending_if_emit_failed(&self, target: NotifyTarget) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.frontend_ready = false;
        guard.pending = Some(target);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sample_target(kind: NotifyTargetKind, hub: &str, session: Option<&str>) -> NotifyTarget {
        NotifyTarget {
            hub_id: hub.to_owned(),
            session_id: session.map(str::to_owned),
            kind,
            turn_id: Some("turn-1".to_owned()),
            request_id: None,
        }
    }

    #[test]
    fn target_serializes_as_camel_case_with_lowercase_kind_and_omits_empty_optionals()
    -> Result<(), Box<dyn std::error::Error>> {
        let target = NotifyTarget {
            hub_id: "hub-1".to_owned(),
            session_id: Some("sess-2".to_owned()),
            kind: NotifyTargetKind::Approval,
            turn_id: None,
            request_id: Some("req-9".to_owned()),
        };
        let value = serde_json::to_value(&target)?;
        assert_eq!(
            value,
            json!({
                "hubId": "hub-1",
                "sessionId": "sess-2",
                "kind": "approval",
                "requestId": "req-9",
            })
        );
        for (kind, expected) in [
            (NotifyTargetKind::Done, "done"),
            (NotifyTargetKind::Failed, "failed"),
            (NotifyTargetKind::Approval, "approval"),
            (NotifyTargetKind::Question, "question"),
        ] {
            assert_eq!(serde_json::to_value(kind)?, json!(expected));
        }
        Ok(())
    }

    #[test]
    fn parse_action_extracts_only_whitelisted_ids_and_preserves_plain_tap()
    -> Result<(), Box<dyn std::error::Error>> {
        let performed: ActionPerformed = serde_json::from_value(json!({
            "actionId": "tap",
            "notification": {
                "id": 7,
                "title": "敏感标题不应透传",
                "body": "secret=token-123 /etc/passwd",
                "extra": {
                    "meshClickId": 42,
                    "meshTarget": {
                        "hubId": " hub-1 ",
                        "sessionId": "sess-1",
                        "kind": "question",
                        "requestId": "req-3",
                        "turnId": "bad id with space",
                        "body": "不应被保留的正文",
                        "token": "不应被保留的凭据"
                    },
                    "secret": "drop-me"
                }
            }
        }))?;

        let parsed = parse_action(&performed);
        assert_eq!(
            parsed,
            Some(ParsedNotificationTap {
                click_id: Some(42),
                target: Some(NotifyTarget {
                    hub_id: "hub-1".to_owned(),
                    session_id: Some("sess-1".to_owned()),
                    kind: NotifyTargetKind::Question,
                    turn_id: None,
                    request_id: Some("req-3".to_owned()),
                }),
            })
        );

        // 普通无目标通知点击不能被吞掉：仍返回 tap（target = None），供上层激活窗口。
        let plain: ActionPerformed = serde_json::from_value(json!({
            "actionId": "tap",
            "notification": { "id": 8, "title": "普通提示", "body": "无目标" }
        }))?;
        assert_eq!(
            parse_action(&plain),
            Some(ParsedNotificationTap {
                click_id: None,
                target: None,
            })
        );

        // 非点击动作（如 dismiss）不触发导航或窗口激活。
        let dismissed: ActionPerformed = serde_json::from_value(json!({
            "actionId": "dismiss",
            "notification": { "id": 9 }
        }))?;
        assert_eq!(parse_action(&dismissed), None);
        Ok(())
    }

    #[test]
    fn relay_deduplicates_cold_start_and_runtime_without_double_delivery() {
        let relay = NotificationClickRelay::default();
        let t1 = sample_target(NotifyTargetKind::Done, "hub-a", Some("sess-1"));
        let t2 = sample_target(NotifyTargetKind::Failed, "hub-a", Some("sess-2"));
        let t3 = sample_target(NotifyTargetKind::Approval, "hub-b", Some("sess-3"));

        // 冷启动未就绪：暂存单条最新目标，不提前 emit；相同 click_id 重复回调去重。
        assert_eq!(
            relay.on_click(Some(1), t1.clone(), true),
            ClickDispatch::StoredPending
        );
        assert_eq!(relay.on_click(Some(1), t1, true), ClickDispatch::Duplicate);
        assert_eq!(
            relay.on_click(Some(2), t2.clone(), true),
            ClickDispatch::StoredPending
        );

        // 显式 take 只消费一次，且不会因之前的点击再次返回。
        assert_eq!(relay.take_pending(), Some(t2.clone()));
        assert_eq!(relay.take_pending(), None);

        // 已经消费过的冷启动 click_id 在运行态再次到达也会被去重拦截。
        assert_eq!(relay.on_click(Some(2), t2, true), ClickDispatch::Duplicate);

        // 运行态：直接 Emit，且不写入 pending，后续 take_pending 返回 None。
        assert_eq!(
            relay.on_click(Some(3), t3.clone(), true),
            ClickDispatch::Emit(t3.clone())
        );
        assert_eq!(relay.on_click(Some(3), t3, true), ClickDispatch::Duplicate);
        assert_eq!(relay.take_pending(), None);
    }

    #[test]
    fn relay_falls_back_to_pending_on_window_rebuild_or_emit_failure() {
        let relay = NotificationClickRelay::default();
        assert_eq!(relay.take_pending(), None);

        // 主窗口被重建（window_existed = false）时退回 pending，等新 WebView 显式 take。
        let rebuilt = sample_target(NotifyTargetKind::Done, "hub-r", Some("sess-r"));
        assert_eq!(
            relay.on_click(Some(10), rebuilt.clone(), false),
            ClickDispatch::StoredPending
        );
        assert_eq!(relay.take_pending(), Some(rebuilt));

        // emit 失败时回退到 pending，并避免丢目标。
        let failed_emit = sample_target(NotifyTargetKind::Question, "hub-q", Some("sess-q"));
        assert_eq!(
            relay.on_click(Some(11), failed_emit.clone(), true),
            ClickDispatch::Emit(failed_emit.clone())
        );
        relay.restore_pending_if_emit_failed(failed_emit.clone());
        assert_eq!(relay.take_pending(), Some(failed_emit));
        assert_eq!(relay.take_pending(), None);
    }

    #[test]
    fn encode_target_extra_drops_invalid_targets_and_roundtrips_via_action_performed()
    -> Result<(), Box<dyn std::error::Error>> {
        let relay = NotificationClickRelay::default();
        assert_eq!(encode_target_extra(&relay, None), None);
        assert_eq!(
            encode_target_extra(
                &relay,
                Some(NotifyTarget {
                    hub_id: "   ".to_owned(),
                    session_id: Some("sess-1".to_owned()),
                    kind: NotifyTargetKind::Done,
                    turn_id: None,
                    request_id: None,
                })
            ),
            None
        );

        let target = sample_target(NotifyTargetKind::Done, "hub-1", Some("sess-1"));
        let Some((value, click_id)) = encode_target_extra(&relay, Some(target.clone())) else {
            return Err("有效导航目标应编码为 extra 载荷".into());
        };
        assert_eq!(click_id, 1);
        let performed: ActionPerformed = serde_json::from_value(json!({
            "actionId": "tap",
            "notification": {
                "id": 1,
                "title": "任务完成",
                "body": "正文不应出现在导航目标里",
                "extra": {
                    EXTRA_TARGET_KEY: value,
                    EXTRA_CLICK_ID_KEY: click_id,
                }
            }
        }))?;
        assert_eq!(
            parse_action(&performed),
            Some(ParsedNotificationTap {
                click_id: Some(1),
                target: Some(target),
            })
        );
        Ok(())
    }
}

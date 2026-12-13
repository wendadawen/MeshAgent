//! 桌面端系统通知定位目标与点击转发状态。
//!
//! 锁定插件核实（`tauri-plugin-notification 2.8.1` + `notify-rust 4.19.0`）：
//! `show_tracked` 为单条通知起独立线程等待一次 `wait_for_response`，不支持退出后冷启动/重启旧通知
//! 与 `remove_active`；此处仅维护单个就绪位与单条 `pending`，实现启动/重建期与运行态互斥投递。

use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri_plugin_notification::ActionPerformed;

/// 写入插件 `extra` 的导航目标键名（仅含白名单定位 ID）。
pub const EXTRA_TARGET_KEY: &str = "meshTarget";
const TAP_ACTION_ID: &str = "tap";
const MAX_ID_LEN: usize = 256;

/// 通知定位类型（与 `docs/DESIGN.md` §6.4 一致，全小写序列化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyTargetKind {
    Done,
    Failed,
    Approval,
    Question,
}

/// 通知点击导航载荷（camelCase，仅含真实导航 ID，不含正文/路径/凭据）。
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
    /// 清洗并校验导航 ID；`hub_id` 非法时返回 `None`，并保证 `turnId`/`requestId` 与 `kind`、真实 `sessionId` 一致。
    pub fn sanitize(self) -> Option<Self> {
        let hub_id = sanitize_id(&self.hub_id)?;
        let session_id = self.session_id.as_deref().and_then(sanitize_id);
        let turn_id = (matches!(self.kind, NotifyTargetKind::Done | NotifyTargetKind::Failed)
            && session_id.is_some())
        .then(|| self.turn_id.as_deref().and_then(sanitize_id))
        .flatten();
        let request_id = (matches!(
            self.kind,
            NotifyTargetKind::Approval | NotifyTargetKind::Question
        ) && session_id.is_some())
        .then(|| self.request_id.as_deref().and_then(sanitize_id))
        .flatten();
        Some(Self {
            hub_id,
            session_id,
            kind: self.kind,
            turn_id,
            request_id,
        })
    }

    /// 校验后编码为插件 `extra` 载荷；非法目标返回 `None` 以退化为普通通知。
    pub fn into_extra_value(self) -> Option<Value> {
        let clean = self.sanitize()?;
        serde_json::to_value(&clean).ok()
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

/// 解析插件动作：仅处理 `"tap"`（返回 `Some(target)`，`target = None` 表示普通无目标通知）；
/// 只读 `extra[EXTRA_TARGET_KEY]` 白名单字段，绝不透传通知标题、正文或其他键。
pub fn parse_tap(action: &ActionPerformed) -> Option<Option<NotifyTarget>> {
    if action.action_id() != TAP_ACTION_ID {
        return None;
    }
    let target = action
        .notification()
        .and_then(|n| n.extra().get(EXTRA_TARGET_KEY))
        .and_then(|v| serde_json::from_value::<NotifyTarget>(v.clone()).ok())
        .and_then(NotifyTarget::sanitize);
    Some(target)
}

/// 通知点击分发槽：单个 `ready` 就绪位与单条 `pending` 目标，保证启动/重建期与运行态互斥。
#[derive(Default)]
pub struct NotificationRelay {
    state: Mutex<(bool, Option<NotifyTarget>)>,
}

impl NotificationRelay {
    fn lock(&self) -> MutexGuard<'_, (bool, Option<NotifyTarget>)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 主窗销毁时复位就绪位，使重建前到达的点击进入 `pending`。
    pub fn mark_not_ready(&self) {
        self.lock().0 = false;
    }

    /// 前端显式取走暂存目标并标记就绪；二次调用返回 `None`。
    pub fn take_pending(&self) -> Option<NotifyTarget> {
        let mut guard = self.lock();
        guard.0 = true;
        guard.1.take()
    }

    /// 路由一次已校验点击：就绪且主窗存活时清空残留并直接返回供 `emit`，否则暂存单条 `pending`。
    pub fn route(&self, target: NotifyTarget, window_existed: bool) -> Option<NotifyTarget> {
        let mut guard = self.lock();
        if !window_existed {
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

    /// 单次 `emit` 失败时暂存目标供重挂载取走，同时保持 `ready`，不阻断后续点击直接送达。
    pub fn stash_failed_emit(&self, target: NotifyTarget) {
        self.lock().1 = Some(target);
    }

    /// 移除 Hub 时清理归属该 Hub 的待消费通知目标，防止跨 Hub 或重配后残留误跳转。
    pub fn clear_hub(&self, hub_id: &str) {
        let mut guard = self.lock();
        if guard
            .1
            .as_ref()
            .is_some_and(|target| target.hub_id == hub_id)
        {
            guard.1 = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn target(kind: NotifyTargetKind, hub: &str, session: Option<&str>) -> NotifyTarget {
        NotifyTarget {
            hub_id: hub.into(),
            session_id: session.map(str::to_owned),
            kind,
            turn_id: Some("turn-1".into()),
            request_id: None,
        }
    }

    #[test]
    fn target_extra_and_tap_parsing_keep_only_whitelisted_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let approval = NotifyTarget {
            hub_id: "hub-1".into(),
            session_id: Some("sess-2".into()),
            kind: NotifyTargetKind::Approval,
            turn_id: None,
            request_id: Some("req-9".into()),
        };
        assert_eq!(
            approval.into_extra_value(),
            Some(
                json!({ "hubId": "hub-1", "sessionId": "sess-2", "kind": "approval", "requestId": "req-9" })
            )
        );
        for (k, s) in [
            (NotifyTargetKind::Done, "done"),
            (NotifyTargetKind::Failed, "failed"),
            (NotifyTargetKind::Approval, "approval"),
            (NotifyTargetKind::Question, "question"),
        ] {
            assert_eq!(serde_json::to_value(k)?, json!(s));
        }
        assert_eq!(
            target(NotifyTargetKind::Done, "   ", None).into_extra_value(),
            None
        );

        let tap: ActionPerformed = serde_json::from_value(json!({
            "actionId": "tap",
            "notification": {
                "id": 7, "title": "敏感标题", "body": "secret=token-123",
                "extra": {
                    EXTRA_TARGET_KEY: {
                        "hubId": " hub-1 ", "sessionId": "sess-1", "kind": "question",
                        "requestId": "req-3", "turnId": "bad id", "body": "drop", "token": "drop"
                    },
                    "secret": "drop"
                }
            }
        }))?;
        assert_eq!(
            parse_tap(&tap),
            Some(Some(NotifyTarget {
                hub_id: "hub-1".into(),
                session_id: Some("sess-1".into()),
                kind: NotifyTargetKind::Question,
                turn_id: None,
                request_id: Some("req-3".into()),
            }))
        );
        let plain: ActionPerformed = serde_json::from_value(
            json!({ "actionId": "tap", "notification": { "id": 8, "title": "普通", "body": "无目标" } }),
        )?;
        assert_eq!(parse_tap(&plain), Some(None));
        let dismiss: ActionPerformed =
            serde_json::from_value(json!({ "actionId": "dismiss", "notification": { "id": 9 } }))?;
        assert_eq!(parse_tap(&dismiss), None);
        Ok(())
    }

    #[test]
    fn relay_separates_pending_and_emit_and_recovers_after_emit_failure() {
        let relay = NotificationRelay::default();
        let (t1, t2, t3, t4) = (
            target(NotifyTargetKind::Done, "hub-a", Some("s1")),
            target(NotifyTargetKind::Failed, "hub-a", Some("s2")),
            target(NotifyTargetKind::Approval, "hub-b", Some("s3")),
            target(NotifyTargetKind::Question, "hub-c", Some("s4")),
        );

        assert_eq!(relay.route(t1, true), None);
        assert_eq!(relay.route(t2.clone(), true), None);
        assert_eq!(relay.take_pending(), Some(t2));
        assert_eq!(relay.take_pending(), None);

        assert_eq!(relay.route(t3.clone(), true), Some(t3.clone()));
        assert_eq!(relay.take_pending(), None);

        // 单次 emit 失败仅暂存，不锁死 ready；后续点击直接送达并清空旧残留。
        relay.stash_failed_emit(t3);
        assert_eq!(relay.route(t4.clone(), true), Some(t4));
        assert_eq!(relay.take_pending(), None);

        let rebuilt = target(NotifyTargetKind::Done, "hub-r", Some("sr"));
        assert_eq!(relay.route(rebuilt.clone(), false), None);
        assert_eq!(relay.take_pending(), Some(rebuilt));
        relay.mark_not_ready();
        let after = target(NotifyTargetKind::Failed, "hub-d", None);
        assert_eq!(relay.route(after.clone(), true), None);
        relay.clear_hub("hub-other");
        assert_eq!(relay.take_pending(), Some(after));

        relay.mark_not_ready();
        let removed = target(NotifyTargetKind::Done, "hub-gone", Some("sg"));
        assert_eq!(relay.route(removed, true), None);
        relay.clear_hub("hub-gone");
        assert_eq!(relay.take_pending(), None);
    }

    #[test]
    fn sanitize_enforces_kind_and_session_consistency() {
        let done_with_req = NotifyTarget {
            hub_id: "hub-1".into(),
            session_id: Some("sess-1".into()),
            kind: NotifyTargetKind::Done,
            turn_id: Some("turn-1".into()),
            request_id: Some("req-wrong".into()),
        };
        assert_eq!(
            done_with_req.sanitize(),
            Some(NotifyTarget {
                hub_id: "hub-1".into(),
                session_id: Some("sess-1".into()),
                kind: NotifyTargetKind::Done,
                turn_id: Some("turn-1".into()),
                request_id: None,
            })
        );

        let orphan_turn = NotifyTarget {
            hub_id: "hub-1".into(),
            session_id: None,
            kind: NotifyTargetKind::Done,
            turn_id: Some("turn-orphan".into()),
            request_id: None,
        };
        assert_eq!(
            orphan_turn.sanitize(),
            Some(NotifyTarget {
                hub_id: "hub-1".into(),
                session_id: None,
                kind: NotifyTargetKind::Done,
                turn_id: None,
                request_id: None,
            })
        );

        let approval_with_turn = NotifyTarget {
            hub_id: "hub-1".into(),
            session_id: Some("sess-1".into()),
            kind: NotifyTargetKind::Approval,
            turn_id: Some("turn-wrong".into()),
            request_id: Some("req-1".into()),
        };
        assert_eq!(
            approval_with_turn.sanitize(),
            Some(NotifyTarget {
                hub_id: "hub-1".into(),
                session_id: Some("sess-1".into()),
                kind: NotifyTargetKind::Approval,
                turn_id: None,
                request_id: Some("req-1".into()),
            })
        );
    }
}

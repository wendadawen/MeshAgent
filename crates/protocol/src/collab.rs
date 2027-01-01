//! 对话内协作轮次与协作子会话数据结构。

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

use crate::{ProviderKind, SessionStatus};

/// 单会话默认同时运行（含等待审批）的子代理上限。
pub const DEFAULT_MAX_RUNNING_CHILDREN: u32 = 32;
/// 单会话同时运行子代理上限允许配置的最大值。
pub const MAX_RUNNING_CHILDREN_LIMIT: u32 = 256;

/// 协作轮次执行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum CollabTurnStatus {
    Running,
    Done,
    Error,
    Interrupted,
}

/// 单次父派工协作轮次快照（以 `start_seq..=end_seq` 引用子会话事件区间，不落全量正文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct CollabTurn {
    pub turn_id: String,
    pub parent_id: String,
    pub child_id: String,
    pub round: u32,
    pub status: CollabTurnStatus,
    #[serde(
        default,
        deserialize_with = "crate::serde_util::deserialize_opt_safe_u64"
    )]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub start_seq: Option<u64>,
    #[serde(
        default,
        deserialize_with = "crate::serde_util::deserialize_opt_safe_u64"
    )]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub end_seq: Option<u64>,
    /// 有界短摘要，不落全量正文。
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub handled_at: Option<i64>,
    #[cfg_attr(test, ts(type = "number"))]
    pub created_at: i64,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number | null"))]
    pub finished_at: Option<i64>,
}

/// 主会话协作视图中的单个协作子会话快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct CollabChild {
    pub child_id: String,
    pub title: String,
    pub provider: ProviderKind,
    pub model: String,
    pub status: SessionStatus,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub archived: bool,
    /// 该子会话当前运行中的后台命令与待触发定时器数（非零时表示仍在后台值守，不得视作已结清）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub active_bg_tasks: u32,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub turns: Vec<CollabTurn>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::Command;

    #[test]
    fn collab_turn_status_serializes_as_snake_case() -> Result<(), serde_json::Error> {
        let cases = [
            (CollabTurnStatus::Running, "\"running\""),
            (CollabTurnStatus::Done, "\"done\""),
            (CollabTurnStatus::Error, "\"error\""),
            (CollabTurnStatus::Interrupted, "\"interrupted\""),
        ];
        for (status, expected) in cases {
            assert_eq!(serde_json::to_string(&status)?, expected);
            let parsed: CollabTurnStatus = serde_json::from_str(expected)?;
            assert_eq!(parsed, status);
        }
        Ok(())
    }

    #[test]
    fn collab_turn_and_child_roundtrip_and_defaults() -> Result<(), serde_json::Error> {
        let turn = CollabTurn {
            turn_id: "turn-1".into(),
            parent_id: "parent-1".into(),
            child_id: "child-1".into(),
            round: 2,
            status: CollabTurnStatus::Done,
            start_seq: Some(10),
            end_seq: Some(25),
            summary: Some("已完成检查".into()),
            error: None,
            handled_at: Some(1_700_000_200),
            created_at: 1_700_000_000,
            finished_at: Some(1_700_000_100),
        };
        let child = CollabChild {
            child_id: "child-1".into(),
            title: "子任务".into(),
            provider: ProviderKind::Claude,
            model: "sonnet".into(),
            status: SessionStatus::Idle,
            archived: false,
            active_bg_tasks: 2,
            turns: vec![turn.clone()],
        };
        let raw = serde_json::to_string(&child)?;
        let decoded: CollabChild = serde_json::from_str(&raw)?;
        assert_eq!(decoded, child);

        let minimal_child: CollabChild = serde_json::from_str(
            r#"{"child_id":"c","title":"t","provider":"claude","model":"m","status":"idle"}"#,
        )?;
        assert_eq!(minimal_child.active_bg_tasks, 0);

        let minimal_turn: CollabTurn = serde_json::from_str(
            r#"{"turn_id":"t","parent_id":"p","child_id":"c","round":1,"status":"running","created_at":123}"#,
        )?;
        assert_eq!(minimal_turn.start_seq, None);
        assert_eq!(minimal_turn.end_seq, None);
        assert_eq!(minimal_turn.summary, None);
        assert_eq!(minimal_turn.error, None);
        assert_eq!(minimal_turn.handled_at, None);
        assert_eq!(minimal_turn.finished_at, None);
        Ok(())
    }

    #[test]
    fn update_hub_settings_delegated_models_patch_semantics() -> Result<(), serde_json::Error> {
        let omitted: Command =
            serde_json::from_str(r#"{"type":"update_hub_settings","name":"A"}"#)?;
        assert!(matches!(
            omitted,
            Command::UpdateHubSettings {
                delegated_models: None,
                ..
            }
        ));

        let explicit_empty: Command =
            serde_json::from_str(r#"{"type":"update_hub_settings","delegated_models":{}}"#)?;
        assert!(matches!(
            explicit_empty,
            Command::UpdateHubSettings {
                delegated_models: Some(ref m),
                ..
            } if m.is_empty()
        ));

        let explicit_set: Command = serde_json::from_str(
            r#"{"type":"update_hub_settings","delegated_models":{"codex":["gpt-5.4"]}}"#,
        )?;
        assert!(matches!(
            explicit_set,
            Command::UpdateHubSettings {
                delegated_models: Some(ref m),
                ..
            } if m == &BTreeMap::from([(ProviderKind::Codex, vec!["gpt-5.4".to_string()])])
        ));
        Ok(())
    }

    #[test]
    fn collab_commands_and_replies_roundtrip() -> Result<(), serde_json::Error> {
        use crate::{Event, EventEnvelope, Reply};

        let stop_all: Command =
            serde_json::from_str(r#"{"type":"interrupt_session_all","session_id":"p1"}"#)?;
        assert_eq!(
            stop_all,
            Command::InterruptSessionAll {
                turn_id: None,
                session_id: "p1".into()
            }
        );

        let minimal_read: Command = serde_json::from_str(
            r#"{"type":"get_collab_turn_events","parent_id":"p1","child_id":"c1","turn_id":"t1"}"#,
        )?;
        assert_eq!(
            minimal_read,
            Command::GetCollabTurnEvents {
                parent_id: "p1".into(),
                child_id: "c1".into(),
                turn_id: "t1".into(),
                after_seq: None,
                limit: None,
            }
        );

        let paged_read: Command = serde_json::from_str(
            r#"{"type":"get_collab_turn_events","parent_id":"p1","child_id":"c1","turn_id":"t1","after_seq":12,"limit":50}"#,
        )?;
        assert_eq!(
            paged_read,
            Command::GetCollabTurnEvents {
                parent_id: "p1".into(),
                child_id: "c1".into(),
                turn_id: "t1".into(),
                after_seq: Some(12),
                limit: Some(50),
            }
        );

        let events_reply = Reply::CollabTurnEvents {
            events: vec![EventEnvelope {
                seq: 13,
                ts: 1_700_000_000,
                session_id: Some("c1".into()),
                event: Event::TextDelta {
                    text: "片段".into(),
                },
            }],
            has_more: true,
        };
        let raw_events = serde_json::to_string(&events_reply)?;
        assert_eq!(serde_json::from_str::<Reply>(&raw_events)?, events_reply);

        let minimal_events_reply: Reply =
            serde_json::from_str(r#"{"type":"collab_turn_events","events":[]}"#)?;
        assert_eq!(
            minimal_events_reply,
            Reply::CollabTurnEvents {
                events: Vec::new(),
                has_more: false,
            }
        );
        Ok(())
    }
}

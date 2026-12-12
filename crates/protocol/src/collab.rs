//! 对话内协作轮次与协作子会话数据结构（§6.1 契约）。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{ProviderKind, SessionStatus};

/// 协作轮次执行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum CollabTurnStatus {
    Running,
    Done,
    Error,
    Interrupted,
}

/// 单次父派工协作轮次快照（以 `start_seq..=end_seq` 引用子会话事件区间，不落全量正文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CollabTurn {
    pub turn_id: String,
    pub parent_id: String,
    pub child_id: String,
    pub round: u32,
    pub status: CollabTurnStatus,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub start_seq: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub end_seq: Option<u64>,
    /// 有界短摘要，不落全量正文。
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub handled_at: Option<i64>,
    #[ts(type = "number")]
    pub created_at: i64,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub finished_at: Option<i64>,
}

/// 主会话协作视图中的单个协作子会话快照（含已脱离或旧版已归档记录）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CollabChild {
    pub child_id: String,
    pub title: String,
    pub provider: ProviderKind,
    pub model: String,
    pub status: SessionStatus,
    #[serde(default)]
    pub detached: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub turns: Vec<CollabTurn>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{Command, HubSettings};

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
            detached: false,
            archived: false,
            turns: vec![turn.clone()],
        };
        let raw = serde_json::to_string(&child)?;
        let decoded: CollabChild = serde_json::from_str(&raw)?;
        assert_eq!(decoded, child);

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
    fn hub_settings_delegated_models_defaults_empty_and_isolated() -> Result<(), serde_json::Error>
    {
        let legacy_json = r#"{
            "name": "MacBook",
            "idle_minutes": 15,
            "enabled_models": {"claude": ["sonnet"]},
            "relay_url": null,
            "auto_compact": {}
        }"#;
        let settings: HubSettings = serde_json::from_str(legacy_json)?;
        assert_eq!(
            settings.enabled_models.get(&ProviderKind::Claude),
            Some(&vec!["sonnet".to_string()])
        );
        assert!(
            settings.delegated_models.is_empty(),
            "旧配置缺少 delegated_models 时必须默认为空，绝不继承 enabled_models"
        );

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
}

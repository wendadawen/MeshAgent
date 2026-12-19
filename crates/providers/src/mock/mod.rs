//! 模拟驱动：不启动外部进程，用于端到端自动化测试。

mod session;

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind};
use tokio::sync::mpsc;

use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

/// 确定性模拟驱动。
#[derive(Debug, Default, Clone)]
pub struct MockDriver;

impl MockDriver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl SessionDriver for MockDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }

    fn display_meta(&self) -> (&'static str, &'static str) {
        ("Mock (测试)", "Mock")
    }

    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: ProviderKind::Mock,
            label: "Mock (测试)".into(),
            protocol: "Mock".into(),
            available: true,
            version: Some("0.1.0".into()),
            native_steer: false,
            native_compact: true,
            auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Mock),
            stale: None,
            checked_at: None,
            models: vec![
                ModelInfo {
                    id: "mock-fast".into(),
                    label: "Mock Fast".into(),
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                    default_effort: Some("medium".into()),
                    supports_fast: true,
                    supports_thinking: false,
                    default_thinking: false,
                    supports_image: true,
                    context_tiers: Vec::new(),
                    default_context_tier: None,
                },
                ModelInfo {
                    id: "mock-pro".into(),
                    label: "Mock Pro".into(),
                    efforts: vec!["medium".into(), "high".into()],
                    default_effort: Some("high".into()),
                    supports_fast: false,
                    supports_thinking: true,
                    default_thinking: true,
                    supports_image: true,
                    context_tiers: vec!["200k".into(), "1m".into()],
                    default_context_tier: Some("200k".into()),
                },
            ],
            default_model: Some("mock-fast".into()),
        }
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let external_id = match spec.external_id.as_deref() {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => format!("mock-{}", uuid::Uuid::new_v4()),
        };
        let model = if spec.model.is_empty() {
            "mock-fast".to_string()
        } else {
            spec.model
        };
        let (events, rx) = mpsc::unbounded_channel();
        events
            .send(DriverEvent::ExternalId {
                external_id: external_id.clone(),
            })
            .map_err(|_| ProviderError::Process("事件通道已关闭".into()))?;
        let session = session::MockSession::new(
            events,
            external_id,
            model,
            spec.permission,
            spec.mcp_servers,
        );
        Ok((Box::new(session), rx))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use mesh_protocol::{ApprovalDecision, PermissionMode};
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::traits::{DriverEvent, TurnInput};

    fn spec(
        model: &str,
        external_id: Option<&str>,
        permission: PermissionMode,
    ) -> SessionLaunchSpec {
        SessionLaunchSpec {
            cwd: PathBuf::from("/tmp/work"),
            model: model.into(),
            effort: Some("medium".into()),
            fast: false,
            thinking: false,
            context_tier: None,
            permission,
            external_id: external_id.map(str::to_string),
            mcp_servers: Vec::new(),
            auto_compact: None,
            system_prompt: None,
        }
    }

    async fn must_recv(rx: &mut UnboundedReceiver<DriverEvent>) -> DriverEvent {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("等待驱动事件超时")
            .expect("驱动事件通道提前关闭")
    }

    async fn open_session(
        external_id: Option<&str>,
        permission: PermissionMode,
    ) -> (
        Box<dyn DriverSession>,
        UnboundedReceiver<DriverEvent>,
        String,
    ) {
        let (session, mut rx) = MockDriver::new()
            .open(spec("mock-fast", external_id, permission))
            .await
            .expect("打开模拟会话失败");
        let DriverEvent::ExternalId { external_id } = must_recv(&mut rx).await else {
            panic!("打开后应先收到外部会话号");
        };
        (session, rx, external_id)
    }

    fn joined_text(events: &[DriverEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                DriverEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    async fn collect_turn(rx: &mut UnboundedReceiver<DriverEvent>) -> Vec<DriverEvent> {
        let mut events = Vec::new();
        for _ in 0..16 {
            let event = must_recv(rx).await;
            let done = matches!(event, DriverEvent::TurnFinished { .. });
            events.push(event);
            if done {
                return events;
            }
        }
        panic!("收到 16 个事件后仍未收到结束事件");
    }

    fn assert_sent(result: Result<(), ProviderError>) {
        result.expect("模拟驱动操作失败");
    }

    #[tokio::test]
    async fn new_threads_are_distinct_and_resuming_preserves_identity() {
        let (_, _, first) = open_session(None, PermissionMode::Auto).await;
        let (_, _, second) = open_session(None, PermissionMode::Auto).await;
        assert!(!first.is_empty() && !second.is_empty());
        assert_ne!(first, second);

        let (session, mut rx, resumed) = open_session(Some(&first), PermissionMode::Auto).await;
        assert_eq!(resumed, first);
        assert_sent(session.send_turn(TurnInput::text("hello")).await);
        let events = collect_turn(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, DriverEvent::ThinkingDelta { .. }))
        );
        let text = joined_text(&events);
        assert!(text.contains("[model=mock-fast]"));
        assert!(text.contains(&format!("[ext={first}]")));
        assert!(text.contains("hello"));
        assert!(matches!(
            events.last(),
            Some(DriverEvent::TurnFinished {
                ok: true,
                interrupted: false,
                error: None,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn switches_model_on_next_turn() {
        let (session, mut rx, external_id) =
            open_session(Some("ext-m"), PermissionMode::Auto).await;
        assert_sent(session.send_turn(TurnInput::text("one")).await);
        let first = joined_text(&collect_turn(&mut rx).await);
        assert!(first.contains("[model=mock-fast]"));
        assert!(first.contains(&format!("[ext={external_id}]")));
        assert_sent(
            session
                .set_model("mock-pro", Some("high"), false, true, Some("1m"))
                .await,
        );
        assert_sent(session.send_turn(TurnInput::text("two")).await);
        let second = joined_text(&collect_turn(&mut rx).await);
        assert!(second.contains("[model=mock-pro]"));
        assert!(second.contains("two"));
    }

    #[tokio::test]
    async fn compact_reports_reduced_usage_before_finishing() {
        let (session, mut rx, _) = open_session(Some("ext-c"), PermissionMode::Auto).await;
        assert_sent(session.send_turn(TurnInput::text("payload")).await);
        let events = collect_turn(&mut rx).await;
        let used = events.iter().find_map(|event| match event {
            DriverEvent::ContextUpdated { used, .. } => Some(*used),
            _ => None,
        });
        let Some(used) = used else {
            panic!("普通轮次应上报上下文用量");
        };
        assert_sent(session.compact().await);
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::ContextCompacted
        ));
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::ContextUpdated { used: next, .. } if next < used
        ));
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::TurnFinished {
                ok: true,
                interrupted: false,
                error: None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn slow_turn_waits_until_interrupt() {
        let (session, mut rx, _) = open_session(Some("ext-s"), PermissionMode::Auto).await;
        assert_sent(session.send_turn(TurnInput::text("请等待 [slow]")).await);
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::ThinkingDelta { .. }
        ));
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::TextDelta { .. }
        ));
        assert_sent(session.interrupt().await);
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn approval_and_question_roundtrip() {
        let (session, mut rx, _) = open_session(Some("ext-a"), PermissionMode::Auto).await;
        assert_sent(
            session
                .send_turn(TurnInput::text("run [need_approval]"))
                .await,
        );
        let DriverEvent::ApprovalRequested { approval_id, .. } = must_recv(&mut rx).await else {
            panic!("应先请求审批");
        };
        assert_sent(
            session
                .respond_approval(&approval_id, ApprovalDecision::Allow)
                .await,
        );
        let allowed = collect_turn(&mut rx).await;
        assert!(joined_text(&allowed).contains("已允许"));

        assert_sent(
            session
                .send_turn(TurnInput::text("ask [ask_question]"))
                .await,
        );
        let DriverEvent::QuestionRequested { question_id, .. } = must_recv(&mut rx).await else {
            panic!("应发起提问");
        };
        assert_sent(session.respond_question(&question_id, "方案A").await);
        let answered = collect_turn(&mut rx).await;
        assert!(joined_text(&answered).contains("方案A"));
    }

    #[tokio::test]
    async fn ask_permission_with_tool_marker_requests_approval() {
        let (session, mut rx, _) = open_session(Some("ext-p"), PermissionMode::Ask).await;
        assert_sent(session.send_turn(TurnInput::text("please [tool]")).await);
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::ApprovalRequested { ref tool_name, .. } if tool_name == "shell"
        ));
    }

    #[tokio::test]
    async fn stop_rejects_later_turns() {
        let (session, mut rx, _) = open_session(Some("ext-stop"), PermissionMode::Auto).await;
        assert_sent(session.send_turn(TurnInput::text("hold [slow]")).await);
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::ThinkingDelta { .. }
        ));
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::TextDelta { .. }
        ));
        assert_sent(session.stop().await);
        assert!(matches!(
            must_recv(&mut rx).await,
            DriverEvent::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        ));
        assert!(session.send_turn(TurnInput::text("next")).await.is_err());
    }
}

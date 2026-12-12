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
            scope: mesh_execution::SessionScope::new(&std::env::temp_dir(), "mock")
                .expect("测试范围"),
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
        }
    }

    async fn recv(rx: &mut UnboundedReceiver<DriverEvent>) -> Option<DriverEvent> {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap_or_default()
    }

    async fn must_recv(rx: &mut UnboundedReceiver<DriverEvent>) -> Option<DriverEvent> {
        let event = recv(rx).await;
        assert!(event.is_some(), "等待驱动事件超时或通道已关闭");
        event
    }

    async fn open_session(
        external_id: Option<&str>,
        model: &str,
        permission: PermissionMode,
    ) -> Option<(
        Box<dyn DriverSession>,
        UnboundedReceiver<DriverEvent>,
        String,
    )> {
        let opened = MockDriver::new()
            .open(spec(model, external_id, permission))
            .await;
        assert!(opened.is_ok(), "打开模拟会话失败");
        let Ok((session, mut rx)) = opened else {
            return None;
        };
        let event = must_recv(&mut rx).await?;
        let DriverEvent::ExternalId { external_id } = event else {
            assert!(
                matches!(event, DriverEvent::ExternalId { .. }),
                "打开后应先收到外部会话号"
            );
            return None;
        };
        Some((session, rx, external_id))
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
            let Some(event) = must_recv(rx).await else {
                break;
            };
            let done = matches!(event, DriverEvent::TurnFinished { .. });
            events.push(event);
            if done {
                break;
            }
        }
        events
    }

    fn assert_sent(result: Result<(), ProviderError>) {
        assert!(result.is_ok(), "发送轮次失败");
    }

    #[tokio::test]
    async fn probe_lists_mock_models() {
        let info = MockDriver::new().probe().await;
        assert!(info.available);
        assert_eq!(info.default_model.as_deref(), Some("mock-fast"));
        assert_eq!(info.models.len(), 2);
        assert_eq!(info.models[0].id, "mock-fast");
        assert_eq!(info.models[1].id, "mock-pro");
    }

    #[tokio::test]
    async fn reuses_external_id_and_streams_model_marker() {
        let Some((session, mut rx, external_id)) =
            open_session(Some("ext-keep"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
        assert_eq!(external_id, "ext-keep");
        assert_sent(session.send_turn(TurnInput::text("hello")).await);
        let events = collect_turn(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, DriverEvent::ThinkingDelta { .. }))
        );
        let text = joined_text(&events);
        assert!(text.contains("[model=mock-fast]"));
        assert!(text.contains("[ext=ext-keep]"));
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
    async fn generates_mock_external_id() {
        let Some((_, _, external_id)) = open_session(None, "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
        assert!(external_id.starts_with("mock-"));
    }

    #[tokio::test]
    async fn switches_model_on_next_turn() {
        let Some((session, mut rx, external_id)) =
            open_session(Some("ext-m"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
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
    async fn compact_halves_context_usage() {
        let Some((session, mut rx, _)) =
            open_session(Some("ext-c"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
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
            Some(DriverEvent::ContextCompacted)
        ));
        let Some(event) = must_recv(&mut rx).await else {
            return;
        };
        assert!(matches!(
            event,
            DriverEvent::ContextUpdated { used: next, .. } if next == used / 2
        ));
        let Some(done) = must_recv(&mut rx).await else {
            return;
        };
        assert!(matches!(
            done,
            DriverEvent::TurnFinished {
                ok: true,
                error: None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn slow_turn_waits_until_interrupt() {
        let Some((session, mut rx, _)) =
            open_session(Some("ext-s"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
        assert_sent(session.send_turn(TurnInput::text("请等待 [slow]")).await);
        assert!(matches!(
            must_recv(&mut rx).await,
            Some(DriverEvent::ThinkingDelta { .. })
        ));
        assert!(matches!(
            must_recv(&mut rx).await,
            Some(DriverEvent::TextDelta { .. })
        ));
        assert_sent(session.interrupt().await);
        assert!(matches!(
            must_recv(&mut rx).await,
            Some(DriverEvent::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn approval_and_question_roundtrip() {
        let Some((session, mut rx, _)) =
            open_session(Some("ext-a"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
        assert_sent(
            session
                .send_turn(TurnInput::text("run [need_approval]"))
                .await,
        );
        let Some(DriverEvent::ApprovalRequested { approval_id, .. }) = must_recv(&mut rx).await
        else {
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
        let Some(DriverEvent::QuestionRequested { question_id, .. }) = must_recv(&mut rx).await
        else {
            panic!("应发起提问");
        };
        assert_sent(session.respond_question(&question_id, "方案A").await);
        let answered = collect_turn(&mut rx).await;
        assert!(joined_text(&answered).contains("方案A"));
    }

    #[tokio::test]
    async fn ask_permission_with_tool_marker_requests_approval() {
        let Some((session, mut rx, _)) =
            open_session(Some("ext-p"), "mock-fast", PermissionMode::Ask).await
        else {
            return;
        };
        assert_sent(session.send_turn(TurnInput::text("please [tool]")).await);
        assert!(matches!(
            must_recv(&mut rx).await,
            Some(DriverEvent::ApprovalRequested { ref tool_name, .. }) if tool_name == "shell"
        ));
    }

    #[tokio::test]
    async fn stop_rejects_later_turns() {
        let Some((session, mut rx, _)) =
            open_session(Some("ext-stop"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
        assert_sent(session.send_turn(TurnInput::text("hold [slow]")).await);
        assert!(must_recv(&mut rx).await.is_some());
        assert!(must_recv(&mut rx).await.is_some());
        assert_sent(session.stop().await);
        assert!(matches!(
            must_recv(&mut rx).await,
            Some(DriverEvent::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            })
        ));
        assert!(session.send_turn(TurnInput::text("next")).await.is_err());
    }
}

//! 确定性模拟驱动：不启动外部进程，供真实服务进程的 E2E 闭环使用。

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
            available: true,
            version: Some("0.1.0".into()),
            models: vec![
                ModelInfo {
                    id: "mock-fast".into(),
                    label: "Mock Fast".into(),
                },
                ModelInfo {
                    id: "mock-pro".into(),
                    label: "Mock Pro".into(),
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
        let session = session::MockSession::new(events, external_id, model, spec.permission);
        Ok((Box::new(session), rx))
    }

    fn resume_command(&self, external_id: &str, cwd: &str) -> Option<String> {
        Some(format!("cd {cwd} && mock --resume {external_id}"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use mesh_protocol::{ApprovalDecision, PermissionMode};
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::traits::DriverEvent;

    fn spec(
        model: &str,
        external_id: Option<&str>,
        permission: PermissionMode,
    ) -> SessionLaunchSpec {
        SessionLaunchSpec {
            session_id: "sess-1".into(),
            cwd: PathBuf::from("/tmp/work"),
            model: model.into(),
            permission,
            external_id: external_id.map(str::to_string),
            env: Vec::new(),
            mcp_servers: Vec::new(),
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

    #[test]
    fn resume_command_uses_external_id() {
        let command = MockDriver::new().resume_command("ext-1", "/tmp/work");
        assert_eq!(
            command.as_deref(),
            Some("cd /tmp/work && mock --resume ext-1")
        );
    }

    #[tokio::test]
    async fn reuses_external_id_and_streams_model_marker() {
        let Some((session, mut rx, external_id)) =
            open_session(Some("ext-keep"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
        assert_eq!(external_id, "ext-keep");
        assert_sent(session.send_turn("hello").await);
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
        assert!(events.iter().any(|event| matches!(
            event,
            DriverEvent::ToolStarted { name, .. } if name == "echo"
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, DriverEvent::ToolFinished { ok: true, .. }))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            DriverEvent::ContextUpdated {
                limit: Some(128_000),
                ..
            }
        )));
        assert!(matches!(
            events.last(),
            Some(DriverEvent::TurnFinished {
                ok: true,
                error: None
            })
        ));
        let deltas = events
            .iter()
            .filter(|event| matches!(event, DriverEvent::TextDelta { .. }))
            .count();
        assert!(deltas >= 2, "普通轮次应分段输出正文");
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
        assert_sent(session.send_turn("one").await);
        let first = joined_text(&collect_turn(&mut rx).await);
        assert!(first.contains("[model=mock-fast]"));
        assert!(first.contains(&format!("[ext={external_id}]")));
        assert_sent(session.set_model("mock-pro").await);
        assert_sent(session.send_turn("two").await);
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
        assert_sent(session.send_turn("payload").await);
        let events = collect_turn(&mut rx).await;
        let used = events.iter().find_map(|event| match event {
            DriverEvent::ContextUpdated {
                used,
                limit: Some(128_000),
            } => Some(*used),
            _ => None,
        });
        assert!(used.is_some(), "普通轮次应上报上下文用量");
        let Some(used) = used else { return };
        assert_sent(session.compact().await);
        let Some(event) = must_recv(&mut rx).await else {
            return;
        };
        match event {
            DriverEvent::ContextUpdated {
                used: next,
                limit: Some(128_000),
            } => assert_eq!(next, used / 2),
            other => assert!(
                matches!(other, DriverEvent::ContextUpdated { .. }),
                "压缩应上报用量"
            ),
        }
        let Some(done) = must_recv(&mut rx).await else {
            return;
        };
        assert!(matches!(
            done,
            DriverEvent::TurnFinished {
                ok: true,
                error: None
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
        assert_sent(session.send_turn("请等待 [slow]").await);
        let Some(thinking) = must_recv(&mut rx).await else {
            return;
        };
        assert!(matches!(thinking, DriverEvent::ThinkingDelta { .. }));
        let Some(text) = must_recv(&mut rx).await else {
            return;
        };
        assert!(matches!(text, DriverEvent::TextDelta { .. }));
        let pending = tokio::time::timeout(Duration::from_millis(80), rx.recv()).await;
        assert!(pending.is_err(), "慢速轮次在打断前应保持运行");
        assert_sent(session.interrupt().await);
        match must_recv(&mut rx).await {
            Some(DriverEvent::TurnFinished {
                ok: false,
                error: Some(message),
            }) => assert_eq!(message, "已打断"),
            other => assert!(
                matches!(other, Some(DriverEvent::TurnFinished { ok: false, .. })),
                "打断后应失败结束"
            ),
        }
    }

    #[tokio::test]
    async fn approval_allow_and_deny() {
        let Some((session, mut rx, _)) =
            open_session(Some("ext-a"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
        assert_sent(session.send_turn("run [need_approval]").await);
        let Some(event) = must_recv(&mut rx).await else {
            return;
        };
        let DriverEvent::ApprovalRequested {
            approval_id,
            tool_name,
            ..
        } = event
        else {
            assert!(
                matches!(event, DriverEvent::ApprovalRequested { .. }),
                "应先请求审批"
            );
            return;
        };
        assert_eq!(tool_name, "shell");
        let wrong = session
            .respond_approval("missing", ApprovalDecision::Allow)
            .await;
        assert!(wrong.is_err(), "错误的审批编号应拒绝");
        assert_sent(
            session
                .respond_approval(&approval_id, ApprovalDecision::Allow)
                .await,
        );
        let allowed = collect_turn(&mut rx).await;
        assert!(joined_text(&allowed).contains("已允许"));
        assert!(
            allowed
                .iter()
                .any(|event| matches!(event, DriverEvent::ToolStarted { .. }))
        );
        assert!(
            allowed
                .iter()
                .any(|event| matches!(event, DriverEvent::ToolFinished { ok: true, .. }))
        );
        assert!(matches!(
            allowed.last(),
            Some(DriverEvent::TurnFinished {
                ok: true,
                error: None
            })
        ));

        assert_sent(session.send_turn("again [need_approval]").await);
        let Some(event) = must_recv(&mut rx).await else {
            return;
        };
        let DriverEvent::ApprovalRequested { approval_id, .. } = event else {
            assert!(
                matches!(event, DriverEvent::ApprovalRequested { .. }),
                "第二次应请求审批"
            );
            return;
        };
        assert_sent(
            session
                .respond_approval(&approval_id, ApprovalDecision::Deny)
                .await,
        );
        let denied = collect_turn(&mut rx).await;
        assert!(joined_text(&denied).contains("已拒绝"));
        assert!(
            !denied
                .iter()
                .any(|event| matches!(event, DriverEvent::ToolStarted { .. }))
        );
        assert!(matches!(
            denied.last(),
            Some(DriverEvent::TurnFinished {
                ok: true,
                error: None
            })
        ));
    }

    #[tokio::test]
    async fn ask_permission_with_tool_marker_requests_approval() {
        let Some((session, mut rx, _)) =
            open_session(Some("ext-p"), "mock-fast", PermissionMode::Ask).await
        else {
            return;
        };
        assert_sent(session.send_turn("please [tool]").await);
        let Some(event) = must_recv(&mut rx).await else {
            return;
        };
        assert!(
            matches!(event, DriverEvent::ApprovalRequested { ref tool_name, .. } if tool_name == "shell")
        );
    }

    #[tokio::test]
    async fn interrupt_during_approval() {
        let Some((session, mut rx, _)) =
            open_session(Some("ext-i"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
        assert_sent(session.send_turn("wait [need_approval]").await);
        let Some(event) = must_recv(&mut rx).await else {
            return;
        };
        assert!(matches!(event, DriverEvent::ApprovalRequested { .. }));
        assert_sent(session.interrupt().await);
        match must_recv(&mut rx).await {
            Some(DriverEvent::TurnFinished {
                ok: false,
                error: Some(message),
            }) => assert_eq!(message, "已打断"),
            other => assert!(matches!(
                other,
                Some(DriverEvent::TurnFinished { ok: false, .. })
            )),
        }
    }

    #[tokio::test]
    async fn stop_rejects_later_turns() {
        let Some((session, mut rx, _)) =
            open_session(Some("ext-stop"), "mock-fast", PermissionMode::Auto).await
        else {
            return;
        };
        assert_sent(session.send_turn("hold [slow]").await);
        assert!(must_recv(&mut rx).await.is_some());
        assert!(must_recv(&mut rx).await.is_some());
        assert_sent(session.stop().await);
        match must_recv(&mut rx).await {
            Some(DriverEvent::TurnFinished {
                ok: false,
                error: Some(message),
            }) => assert_eq!(message, "已打断"),
            other => assert!(matches!(
                other,
                Some(DriverEvent::TurnFinished { ok: false, .. })
            )),
        }
        let rejected = session.send_turn("next").await;
        assert!(rejected.is_err(), "停止后不应再接受新轮次");
    }
}

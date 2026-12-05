//! Cursor CLI 驱动：真实 `agent` / `cursor-agent` 进程，适配 Grok 4.7 流式输出与重启续聊。

mod chats;
mod cli;
mod parse;
mod turn;
mod wire;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, PermissionMode, ProviderInfo, ProviderKind, SlashCommand,
    TerminalSessionCandidate,
};
use tokio::sync::{RwLock, mpsc};

use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

/// 上下文压缩时发给当前会话的简短指令。
const COMPACT_PROMPT: &str = "请压缩当前会话上下文，仅保留目标、关键决策、约束与未完成事项。";
/// 厂商探测缓存有效期，避免频繁拉起 CLI 子进程拖慢界面。
const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);

/// Cursor CLI 驱动。
#[derive(Debug, Default, Clone)]
pub struct CursorDriver {
    probe_cache: Arc<RwLock<Option<(Instant, ProviderInfo)>>>,
}

impl CursorDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

struct CursorSession {
    state: Arc<turn::CursorState>,
}

#[async_trait]
impl SessionDriver for CursorDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Cursor
    }

    async fn probe(&self) -> ProviderInfo {
        {
            let guard = self.probe_cache.read().await;
            if let Some((cached_at, info)) = guard.as_ref()
                && cached_at.elapsed() < PROBE_CACHE_TTL
            {
                return info.clone();
            }
        }
        let fresh = cli::probe_cursor().await;
        if fresh.available {
            *self.probe_cache.write().await = Some((Instant::now(), fresh.clone()));
        }
        fresh
    }

    async fn list_terminal_sessions(&self) -> Result<Vec<TerminalSessionCandidate>, ProviderError> {
        Ok(chats::list_cursor_chats().await)
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let bin = cli::resolve_cursor_bin().ok_or_else(|| {
            ProviderError::Unavailable(
                "未找到 Cursor CLI（agent 或 cursor-agent），可设置 MESH_CURSOR_BIN".into(),
            )
        })?;
        let external_id = match spec.external_id.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => id.to_string(),
            None => cli::create_chat(&bin, &spec.cwd, &spec.env).await?,
        };
        let model = if spec.model.is_empty() {
            "grok-4.7-medium".to_string()
        } else {
            spec.model
        };
        let (events, rx) = mpsc::unbounded_channel();
        events
            .send(DriverEvent::ExternalId {
                external_id: external_id.clone(),
            })
            .map_err(|_| ProviderError::Process("事件通道已关闭".into()))?;
        let state = turn::CursorState::new(
            bin,
            spec.cwd,
            external_id,
            model,
            spec.permission,
            spec.env,
            events,
        );
        Ok((Box::new(CursorSession { state }), rx))
    }

    fn slash_commands(&self) -> Vec<SlashCommand> {
        vec![
            SlashCommand {
                name: "/compact".into(),
                description: "压缩当前会话上下文".into(),
            },
            SlashCommand {
                name: "/clear".into(),
                description: "清空当前对话上下文".into(),
            },
            SlashCommand {
                name: "/model".into(),
                description: "查看或切换模型".into(),
            },
            SlashCommand {
                name: "/help".into(),
                description: "显示可用斜杠命令".into(),
            },
        ]
    }

    fn resume_command(&self, external_id: &str, cwd: &str) -> Option<String> {
        Some(format!(
            "cd {} && agent --resume {}",
            cli::shell_quote(cwd),
            cli::shell_quote(external_id)
        ))
    }
}

#[async_trait]
impl DriverSession for CursorSession {
    async fn send_turn(&self, text: &str) -> Result<(), ProviderError> {
        self.state.send_turn(text).await
    }

    async fn respond_approval(
        &self,
        _approval_id: &str,
        _decision: ApprovalDecision,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported(
            "当前 Cursor headless 模式不支持交互式审批回调，请改用自动权限或在终端中确认".into(),
        ))
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        self.state.interrupt().await
    }

    async fn set_model(&self, model: &str) -> Result<(), ProviderError> {
        self.state.set_model(model).await
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        self.state.set_permission(permission).await
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        self.send_turn(COMPACT_PROMPT).await
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.mark_stopped();
        self.interrupt().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_command_quotes_shell_args() {
        let command = CursorDriver::new().resume_command("sess", "/tmp/my dir");
        assert_eq!(
            command.as_deref(),
            Some("cd '/tmp/my dir' && agent --resume 'sess'")
        );
    }

    #[test]
    fn slash_commands_include_compact() {
        let names: Vec<String> = CursorDriver::new()
            .slash_commands()
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert!(names.iter().any(|name| name == "/compact"));
        assert!(names.iter().any(|name| name == "/model"));
    }
}

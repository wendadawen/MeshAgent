//! 服务端推送的带单调递增序号实时事件。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::collab::CollabTurn;
use crate::error::ErrorPayload;
use crate::model::{
    ApprovalDecision, ApprovalRequest, DecisionActor, ImageAttachment, ProviderKind,
    QuestionRequest, QueuedMessage, Session, TurnUsage,
};

/// 带全局单调递增序号的事件信封（客户端断线重连后凭 `seq` 精确补齐不漏消息）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct EventEnvelope {
    /// 服务端全局严格递增序号（从 1 开始）。
    #[ts(type = "number")]
    pub seq: u64,
    /// 事件产生的 Unix 毫秒时间戳。
    #[ts(type = "number")]
    pub ts: i64,
    /// 关联的会话 ID；全局事件为空。
    pub session_id: Option<String>,
    pub event: Event,
}

/// Hub 级控制面变更域：用于多端实时同步共享配置，避免客户端必须退出重进页面才看到变动。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum HubScope {
    /// 已配对 Link 列表、名称、权限或在线时间发生变化。
    Links,
    /// Hub 名称、空闲休眠、启用模型、自动压缩或中继配置发生变化。
    Settings,
    /// 厂商 CLI 可用状态或模型清单发生变化。
    Providers,
    /// Hub 通用外部 MCP 清单发生变化。
    Mcps,
}

/// 回合类型：明确区分普通对话、手动上下文压缩与系统唤醒回合，前端不再用启发式猜测。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum TurnKind {
    /// 普通用户对话回合。
    #[default]
    Chat,
    /// 上下文压缩回合（`/compact`）。
    Compact,
    /// Hub 自动唤醒父会话（子会话完成、失败、需审批或无输出超时）。
    System,
}

/// 标准化实时事件（屏蔽底层各厂商 CLI 输出差异）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Hub 级控制面状态已更新，在线客户端按自身权限拉取最新快照。
    HubInvalidated { scope: HubScope },
    /// 会话元数据或状态发生变化。
    SessionUpdated { session: Box<Session> },
    /// 协作轮次状态增量通知（归属父会话落盘以支持断线补齐，不含正文、工具或敏感信息，不进入聊天、交接或历史查阅）。
    CollabTurnUpdated { turn: CollabTurn },
    /// 用户消息正式进入当前轮次开始执行（含可选图片附件）。
    UserMessage {
        text: String,
        #[serde(default)]
        images: Vec<ImageAttachment>,
    },
    /// 排队等待发送的消息队列发生变化。
    QueueUpdated { queue: Vec<QueuedMessage> },
    /// 新一轮模型执行开始。
    TurnStarted {
        turn_id: String,
        #[serde(default)]
        kind: TurnKind,
    },
    /// 主轮次内的原生子代理进度快照。不能结束主轮次，也不进入历史查阅或交接正文。
    NativeAgentsUpdated {
        agents: Vec<crate::NativeAgentProgress>,
    },
    /// 助手正文流式增量。
    TextDelta { text: String },
    /// 模型思考过程流式增量。
    ThinkingDelta { text: String },
    /// Agent 发起工具调用（参数原文落盘）。
    ToolStarted {
        call_id: String,
        name: String,
        input_summary: String,
    },
    /// 工具调用完成（输出原文落盘；若启动时缺少真实入参摘要，可在完成态回填）。
    ToolFinished {
        call_id: String,
        ok: bool,
        output_summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        input_summary: Option<String>,
    },
    /// 请求确认工具执行。
    ApprovalRequested { request: ApprovalRequest },
    /// 工具审批已处理。
    ApprovalResolved {
        approval_id: String,
        decision: ApprovalDecision,
        #[serde(default)]
        resolved_by: DecisionActor,
    },
    /// Agent 发起提问请求。
    QuestionRequested { request: QuestionRequest },
    /// Agent 提问已回答。
    QuestionResolved {
        question_id: String,
        answer: String,
        #[serde(default)]
        resolved_by: DecisionActor,
    },
    /// 子会话审批或提问由父会话上报给人（或超时自动升级），立即进入全局「待处理」。
    RequestEscalated {
        request_id: String,
        #[serde(default)]
        is_question: bool,
    },
    /// 历史清空边界：只用于回放旧记录，仍以此作为视图和交接起点，不能生成新的清空事件。
    SessionCleared,
    /// 会话中途切换了执行 Agent（在时间线留下清晰切换注记，同时记录交接文件路径）。
    AgentSwitched {
        from_provider: ProviderKind,
        to_provider: ProviderKind,
        to_model: String,
        #[serde(default)]
        handoff_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        resumed: Option<bool>,
    },
    /// 上下文窗口占用更新。
    ContextUpdated {
        #[ts(type = "number")]
        used: u64,
        // 上下文上限 token 数；0 表示尚未接入。
        #[ts(type = "number")]
        limit: u64,
        // 未测量时只记录边界或说明该历史水位不可验证。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        measured: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        reset: Option<crate::ContextResetKind>,
    },
    /// 当前轮次结束（含执行耗时、单独计量的等待人处理耗时、实际模型与 token 用量）。
    TurnFinished {
        turn_id: String,
        ok: bool,
        #[serde(default)]
        interrupted: bool,
        // 失败原因；成功或被打断时为空。
        error: Option<ErrorPayload>,
        #[serde(default)]
        #[ts(type = "number")]
        duration_ms: u64,
        #[serde(default)]
        #[ts(type = "number")]
        wait_ms: u64,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        provider: Option<ProviderKind>,
        #[serde(default)]
        usage: Option<TurnUsage>,
        // 费用累计量所属的原生线程。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        external_id: Option<String>,
    },
    /// 网页标签 CDP 实时画面帧（JPEG/PNG Base64，`seq = 0` 瞬态帧）。
    WebScreencastFrame {
        tab_id: String,
        target_url: String,
        title: String,
        image_base64: String,
        width: u32,
        height: u32,
    },
    /// 网页实况流异常退出，客户端应提供明确的连接恢复入口。
    WebPreviewFailed { tab_id: String, detail: String },
    /// 指定根会话（父会话及子会话共用）的浏览器标签页列表发生变化（`seq = 0` 瞬态帧，驱动前端自动同步并跟随 Agent 操作页）。
    WebTargetsChanged {
        owner_id: String,
        #[serde(default)]
        active_target_id: Option<String>,
    },
    /// 当前会话的 Hub 托管后台任务 / 定时器状态发生变化（`seq = 0` 瞬态帧，驱动「进程」页即时刷新）。
    BgTasksChanged,
    /// 驱动已确认接收的轮内插话。它不是下一轮的 UserMessage，不能重置当前计时与工具状态。
    UserSteered {
        turn_id: String,
        text: String,
        #[serde(default)]
        images: Vec<ImageAttachment>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CollabTurnStatus;

    #[test]
    fn collab_turn_updated_roundtrips_with_snake_case_tag() -> Result<(), serde_json::Error> {
        let turn = CollabTurn {
            turn_id: "turn-42".into(),
            parent_id: "parent-1".into(),
            child_id: "child-1".into(),
            round: 3,
            status: CollabTurnStatus::Done,
            start_seq: Some(11),
            end_seq: Some(29),
            summary: None,
            error: None,
            handled_at: Some(1_700_000_500),
            created_at: 1_700_000_100,
            finished_at: Some(1_700_000_200),
        };
        let event = Event::CollabTurnUpdated { turn: turn.clone() };
        let value = serde_json::to_value(&event)?;
        assert_eq!(value["type"], "collab_turn_updated");
        assert_eq!(value["turn"]["turn_id"], "turn-42");
        assert_eq!(value["turn"]["parent_id"], "parent-1");
        assert!(value["turn"]["summary"].is_null());

        let decoded: Event = serde_json::from_value(value)?;
        assert_eq!(decoded, Event::CollabTurnUpdated { turn });
        Ok(())
    }

    #[test]
    fn retired_approval_field_and_archive_event_follow_contract() -> Result<(), serde_json::Error> {
        // 旧 JSON 多余的 awaiting_parent / history 字段被忽略，不再重新输出。
        let legacy_ap: Event = serde_json::from_value(serde_json::json!({
            "type": "approval_requested",
            "request": {
                "id": "ap-1",
                "session_id": "s1",
                "tool_name": "shell",
                "summary": "ls",
                "detail": null,
                "awaiting_parent": true,
                "history": true,
                "created_at": 100
            }
        }))?;
        let reencoded = serde_json::to_value(&legacy_ap)?;
        assert!(reencoded["request"].get("awaiting_parent").is_none());
        assert!(reencoded["request"].get("history").is_none());

        // 历史 ParentSession 与旧 history_source_id 审批回执仍可读，重编码不再输出已退役字段。
        let legacy_res: Event = serde_json::from_value(serde_json::json!({
            "type": "approval_resolved",
            "approval_id": "ap-1",
            "decision": "allow",
            "history_source_id": "s-src",
            "resolved_by": "parent_session"
        }))?;
        assert!(matches!(
            legacy_res,
            Event::ApprovalResolved {
                resolved_by: DecisionActor::ParentSession,
                ..
            }
        ));
        assert!(
            serde_json::to_value(&legacy_res)?
                .get("history_source_id")
                .is_none()
        );

        // 已退役的 child_archive_failed 与 web_download_requested 不能反序列化成其他事件。
        for retired_json in [
            serde_json::json!({
                "type": "child_archive_failed",
                "child_id": "c1",
                "title": "旧子会话",
                "detail": "err"
            }),
            serde_json::json!({
                "type": "web_download_requested",
                "tab_id": "t1",
                "url": "https://example.com/a.zip",
                "file_name": "a.zip"
            }),
        ] {
            assert!(serde_json::from_value::<Event>(retired_json).is_err());
        }
        Ok(())
    }
}

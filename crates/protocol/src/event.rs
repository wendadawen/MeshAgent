//! 服务端推送的带单调递增序号实时事件。

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

use crate::collab::CollabTurn;
use crate::error::ErrorPayload;
use crate::model::{
    ApprovalDecision, ApprovalRequest, DecisionActor, ImageAttachment, ProviderKind,
    QuestionRequest, QueuedMessage, Session, TurnUsage,
};

/// 带全局单调递增序号的事件信封（客户端断线重连后凭 `seq` 精确补齐不漏消息）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct EventEnvelope {
    /// 服务端全局严格递增序号（从 1 开始）。
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub seq: u64,
    /// 事件产生的 Unix 毫秒时间戳。
    #[cfg_attr(test, ts(type = "number"))]
    pub ts: i64,
    /// 关联的会话 ID；全局事件为空。
    pub session_id: Option<String>,
    pub event: Event,
}

/// Hub 级控制面变更域：用于多端实时同步共享配置，避免客户端必须退出重进页面才看到变动。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum HubScope {
    /// 已配对 Link 列表、名称或在线时间发生变化。
    Links,
    /// Hub 名称、空闲休眠、启用模型、自动压缩或中继配置发生变化。
    Settings,
    /// 厂商 CLI 可用状态或模型清单发生变化。
    Providers,
    /// Hub 通用外部 MCP 清单发生变化。
    Mcps,
}

/// 回合类型：明确区分普通对话、手动上下文压缩与系统唤醒回合，前端不再用启发式猜测。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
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

/// 流式增量所属通道（区分助手正文与思考过程）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum StreamChannel {
    /// 助手正文流（`TextDelta`）。
    Text,
    /// 思考过程流（`ThinkingDelta`）。
    Thinking,
}

/// 标准化实时事件（屏蔽底层各厂商 CLI 输出差异）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Hub 级控制面状态已更新，在线客户端按域拉取最新快照。
    HubInvalidated { scope: HubScope },
    /// 会话元数据或状态发生变化。
    SessionUpdated { session: Box<Session> },
    /// 协作轮次状态增量通知（归属父会话落盘以支持断线补齐，不含正文、工具或敏感信息，不进入聊天、交接或历史查阅）。
    CollabTurnUpdated { turn: CollabTurn },
    /// 用户消息正式进入当前轮次开始执行（含可选图片附件）。
    UserMessage {
        text: String,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        images: Vec<ImageAttachment>,
        /// 发出这条消息的 `SendMessage.idempotency_key`，界面据此核销本地待发消息与回填草稿。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        send_key: Option<String>,
    },
    /// 排队等待发送的消息队列发生变化。
    QueueUpdated {
        queue: Vec<QueuedMessage>,
        /// 队列当前是否处于搁置态（如打断或续跑失败后暂停自动出队）。
        #[serde(
            default,
            skip_serializing_if = "std::ops::Not::not",
            deserialize_with = "crate::serde_util::null_as_default"
        )]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        held: bool,
    },
    /// 新一轮模型执行开始。
    TurnStarted {
        turn_id: String,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        kind: TurnKind,
    },
    /// 上游临时故障：本轮不结束，Hub 在 `resume_at`（Unix 毫秒）自动继续；为空表示已开始继续。
    AutoContinue {
        turn_id: String,
        #[serde(default)]
        #[cfg_attr(test, ts(type = "number | null"))]
        resume_at: Option<i64>,
    },
    /// 助手正文流式增量。
    TextDelta { text: String },
    /// 模型思考过程流式增量。
    ThinkingDelta { text: String },
    /// 底层流式断流重试，撤回对应通道末尾尚未落定的指定字符数草稿（按 Unicode 标量值计数）。
    StreamRollback {
        channel: StreamChannel,
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        #[cfg_attr(test, ts(type = "number"))]
        chars: u64,
    },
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
        #[cfg_attr(test, ts(optional))]
        input_summary: Option<String>,
    },
    /// 请求确认工具执行。
    ApprovalRequested { request: ApprovalRequest },
    /// 工具审批已处理。
    ApprovalResolved {
        approval_id: String,
        decision: ApprovalDecision,
    },
    /// Agent 发起提问请求。
    QuestionRequested { request: QuestionRequest },
    /// 异步回答已占位或已释放，等待原生投递确认期间不重复提问。
    AnswerPending { question_id: String, pending: bool },
    /// 本次用户消息重试指定轮次，续聊摘要仅保留最新一次请求。
    TurnRetried { turn_id: String },
    /// Agent 提问已回答。
    QuestionResolved {
        question_id: String,
        answer: String,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        resolved_by: DecisionActor,
    },
    /// 会话中途切换了执行 Agent（在时间线留下清晰切换注记）。
    AgentSwitched {
        to_provider: ProviderKind,
        to_model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        resumed: Option<bool>,
    },
    /// 上下文窗口占用更新。
    ContextUpdated {
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        #[cfg_attr(test, ts(type = "number"))]
        used: u64,
        // 上下文上限 token 数；0 表示尚未接入。
        #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
        #[cfg_attr(test, ts(type = "number"))]
        limit: u64,
        // 未测量时只记录边界或说明该历史水位不可验证。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        measured: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        reset: Option<crate::ContextResetKind>,
    },
    /// 当前轮次结束（含执行耗时、单独计量的等待人处理耗时、实际模型与 token 用量）。
    TurnFinished {
        turn_id: String,
        ok: bool,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        interrupted: bool,
        // 失败原因；成功或被打断时为空。
        error: Option<ErrorPayload>,
        #[serde(
            default,
            deserialize_with = "crate::model::deserialize_safe_u64_or_null"
        )]
        #[cfg_attr(test, ts(type = "number"))]
        duration_ms: u64,
        #[serde(
            default,
            deserialize_with = "crate::model::deserialize_safe_u64_or_null"
        )]
        #[cfg_attr(test, ts(type = "number"))]
        wait_ms: u64,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        provider: Option<ProviderKind>,
        #[serde(default)]
        usage: Option<TurnUsage>,
        /// 仅推送链路态使用：已有另一台桌面端正在直视该会话时置 `true`，抑制移动端重复完成通知。
        #[serde(
            default,
            skip_serializing_if = "std::ops::Not::not",
            deserialize_with = "crate::serde_util::null_as_default"
        )]
        #[cfg_attr(test, ts(as = "Option<bool>", optional))]
        suppress_notify: bool,
        /// 本轮产生新提交时的起始 `HEAD` 哈希（仅本轮有提交且非首提交时下发）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        git_base_sha: Option<String>,
        /// 本轮产生新提交时的结束 `HEAD` 哈希（仅本轮有提交时下发，供变更卡精准回看提交 Diff）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        git_head_sha: Option<String>,
        /// 本轮结束时模型还没看到的插话（发送键），由发出它的一端退回输入框。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(test, ts(as = "Option<Vec<String>>", optional))]
        unseen_steers: Vec<String>,
    },
    /// 当前会话的 Hub 托管后台任务 / 定时器状态发生变化（`seq = 0` 瞬态帧，驱动「进程」页即时刷新）。
    BgTasksChanged,
    /// 驱动已确认接收的轮内插话。它不是下一轮的 UserMessage，不能重置当前计时与工具状态。
    UserSteered {
        turn_id: String,
        text: String,
        #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
        images: Vec<ImageAttachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        send_key: Option<String>,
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
        assert!(value["turn"].get("summary").is_none());

        let decoded: Event = serde_json::from_value(value)?;
        assert_eq!(decoded, Event::CollabTurnUpdated { turn });
        Ok(())
    }
}

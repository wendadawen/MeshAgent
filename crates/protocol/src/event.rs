//! 服务端推送的带单调递增序号实时事件。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::model::{ApprovalDecision, ApprovalRequest, QueuedMessage, Session};

/// 通知提醒级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum NoticeLevel {
    Info,
    ActionRequired,
    Error,
}

/// 带全局单调递增序号的事件信封（客户端断线重连后凭 `seq` 精确补齐不漏消息）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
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

/// 标准化实时事件（屏蔽底层各厂商 CLI 输出差异）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum Event {
    /// 会话元数据或状态发生变化。
    SessionUpdated { session: Box<Session> },
    /// 用户消息正式进入当前轮次开始执行。
    UserMessage { text: String },
    /// 排队等待发送的消息队列发生变化。
    QueueUpdated { queue: Vec<QueuedMessage> },
    /// 新一轮模型执行开始。
    TurnStarted { turn_id: String },
    /// 助手正文流式增量。
    TextDelta { text: String },
    /// 模型思考过程流式增量。
    ThinkingDelta { text: String },
    /// Agent 发起工具调用。
    ToolStarted {
        call_id: String,
        name: String,
        input_summary: String,
    },
    /// 工具调用完成。
    ToolFinished {
        call_id: String,
        ok: bool,
        output_summary: String,
    },
    /// 请求人工审批工具执行。
    ApprovalRequested { request: ApprovalRequest },
    /// 工具审批已处理。
    ApprovalResolved {
        approval_id: String,
        decision: ApprovalDecision,
    },
    /// 上下文窗口占用更新。
    ContextUpdated {
        #[ts(type = "number")]
        used: u64,
        #[ts(type = "number | null")]
        limit: Option<u64>,
    },
    /// 当前轮次结束（成功、被打断或报错）。
    TurnFinished {
        turn_id: String,
        ok: bool,
        error: Option<String>,
    },
    /// 面向电脑/手机端的统一系统通知事件。
    Notice {
        title: String,
        body: String,
        level: NoticeLevel,
    },
}

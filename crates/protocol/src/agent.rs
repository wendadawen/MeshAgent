//! 同一 MeshAgent 会话内，单个 Agent 的模型配置与原生线程检查点。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::ProviderKind;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AgentProfile {
    pub provider: ProviderKind,
    pub model: String,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
    pub external_id: Option<String>,
    // 原生线程已接收历史的 Hub 事件序号。
    #[ts(type = "number")]
    pub through_seq: u64,
}

/// 原生子代理最近一次由厂商确认的状态，与 Hub 的会话生命周期相互独立。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum NativeAgentStatus {
    Starting,
    Running,
    Completed,
    Interrupted,
    Failed,
    Closed,
    Unknown,
}

/// 仅用于展示。标识不能用作 Hub 会话编号，任务短标题不包含子代理回复。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct NativeAgentProgress {
    pub id: String,
    pub status: NativeAgentStatus,
    pub model: Option<String>,
    pub task: Option<String>,
}

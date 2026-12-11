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

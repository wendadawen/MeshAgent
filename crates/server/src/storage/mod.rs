//! 数据持久化层：对外暴露 `SqliteStore`、存储错误与核心领域记录类型。

pub mod sqlite;

pub use sqlite::SqliteStore;
pub(crate) use sqlite::read_active_session_ids_readonly;
#[cfg(test)]
pub(crate) use sqlite::stats::MAX_CONTEXT_SAMPLES;
pub(crate) use sqlite::stats::extend_session_stats;

use mesh_protocol::{LinkInfo, ModelPref, ProviderKind};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 存储层统一错误。
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("数据库打开或初始化失败: {0}")]
    Init(String),
    #[error("数据读写失败: {0}")]
    Query(String),
    #[error("数据编解码失败: {0}")]
    Codec(String),
    #[error("数据状态或归属冲突: {0}")]
    Conflict(String),
}

/// 持久化的已配对 Link 记录（含凭证哈希与建联时间戳，不存明文）。
#[derive(Debug, Clone)]
pub struct StoredLink {
    pub info: LinkInfo,
    pub token_hash: String,
    pub paired_at: i64,
}

/// 同会话内单个 Agent 最近一次使用的模型参数与原生线程标识（持久化于 `sessions.agent_profiles_json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub provider: ProviderKind,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub thinking: bool,
    #[serde(default)]
    pub context_tier: Option<String>,
    #[serde(default)]
    pub external_id: Option<String>,
    /// 该 Agent 最近一次离开或已注入交接摘要时看到的全局事件序号（老库缺省为 0）。
    #[serde(default)]
    pub last_seq: u64,
}

impl AgentProfile {
    pub fn to_model_pref(&self) -> ModelPref {
        ModelPref {
            model: self.model.clone(),
            effort: self.effort.clone(),
            fast: self.fast,
            thinking: self.thinking,
            context_tier: self.context_tier.clone(),
        }
    }
}

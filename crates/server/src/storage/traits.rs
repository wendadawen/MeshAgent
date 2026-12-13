//! 存储层核心抽象接口（7 大交接点之一）。
//!
//! 上层会话与网关模块只依赖本接口读写状态，绝不直接编写 SQL 或触碰数据库文件细节。

use async_trait::async_trait;
use mesh_protocol::{
    CollabTurn, Event, EventEnvelope, ExternalMcpServer, LinkInfo, ModelPref, ProviderKind, Session,
};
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
    #[error("目标记录不存在: {0}")]
    NotFound(String),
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

/// Hub 内部保存的跨 Agent 交接检查点（持久化于 `sessions.agent_profiles_json`，不下发客户端）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCheckpoint {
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
    #[serde(default)]
    pub through_seq: u64,
}

impl AgentCheckpoint {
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

/// Hub 内部维护的会话交接检查点状态（不下发客户端）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionHandoff {
    pub profiles: Vec<AgentCheckpoint>,
    pub handoff_after_seq: Option<u64>,
}

/// 核心持久化存储接口。
#[async_trait]
pub trait Store: Send + Sync {
    /// 读取或写入节点级键值元数据（如 `node_id`）。
    async fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError>;
    async fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError>;
    /// 在单个事务内原子写入多组节点级键值元数据，避免半更新状态。
    async fn set_meta_batch(&self, pairs: &[(&str, &str)]) -> Result<(), StoreError> {
        for (key, value) in pairs {
            self.set_meta(key, value).await?;
        }
        Ok(())
    }

    /// 会话增删改查（支持按关键词搜索与归档筛选）。
    async fn save_session(&self, session: &Session) -> Result<(), StoreError>;
    /// 读取会话内部的跨 Agent 交接检查点与待交接起始序号。
    async fn get_session_handoff(&self, session_id: &str) -> Result<SessionHandoff, StoreError>;
    /// 单独更新会话待交接起始序号（不影响已保存的各 Agent 检查点）。
    async fn set_handoff_after_seq(
        &self,
        session_id: &str,
        after_seq: Option<u64>,
    ) -> Result<(), StoreError>;
    /// 原子写入会话快照、交接检查点状态与切换事件，避免重启看到缺半的切换状态。
    async fn save_session_handoff_events(
        &self,
        session: &Session,
        handoff: &SessionHandoff,
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 原子写入会话快照和对应事件。
    async fn save_session_events(
        &self,
        session: &Session,
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 原子写入会话快照与一组会话事件；当 `clear_auto_continue_paused` 为真时，在同一事务内解除协作自动继续暂停标记。
    async fn save_session_events_and_resume(
        &self,
        session: &Session,
        events: Vec<Event>,
        clear_auto_continue_paused: bool,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let envelopes = self.save_session_events(session, events).await?;
        if clear_auto_continue_paused {
            let _ = self.set_auto_continue_paused(&session.id, false).await?;
        }
        Ok(envelopes)
    }
    async fn get_session(&self, session_id: &str) -> Result<Option<Session>, StoreError>;
    async fn list_sessions(
        &self,
        include_archived: bool,
        query: Option<&str>,
    ) -> Result<Vec<Session>, StoreError>;
    /// 启动时一次性重置上次异常退出遗留的忙碌状态会话与运行中协作轮次（保留未处理终态与暂停标记），并返回被重置的会话 ID 列表以便闭合未结回合。
    async fn reset_busy_sessions(&self, now: i64) -> Result<Vec<String>, StoreError>;
    /// 按父会话查询直属子会话（复用 `idx_sessions_parent_id`，不扫描全库；`include_archived = true` 含已归档记录）。
    async fn list_child_sessions(
        &self,
        parent_id: &str,
        include_archived: bool,
    ) -> Result<Vec<Session>, StoreError>;
    /// 查询会话是否已因停止而暂停协作自动继续（会话不存在时返回 `false`）。
    async fn is_auto_continue_paused(&self, session_id: &str) -> Result<bool, StoreError>;
    /// 持久化会话的协作自动继续暂停标记（不扩展 `Session` 结构）；返回目标会话是否存在。
    async fn set_auto_continue_paused(
        &self,
        session_id: &str,
        paused: bool,
    ) -> Result<bool, StoreError>;

    /// 写入或推进单轮协作记录；防父/子/轮号篡改、防终态回退与覆盖处理时间，重复写入幂等。
    /// 不落盘 `summary` 原文/摘要（返回值的 `summary` 恒为 `None`，由上层按事件区间按需提取）。
    async fn upsert_collab_turn(&self, turn: &CollabTurn) -> Result<CollabTurn, StoreError>;
    /// 按父会话查询协作轮次（严格按 `parent_id` 隔离，可选按 `child_id` 与未处理过滤，按创建时间与轮号升序）。
    async fn list_collab_turns(
        &self,
        parent_id: &str,
        child_id: Option<&str>,
        unhandled_only: bool,
    ) -> Result<Vec<CollabTurn>, StoreError>;
    /// 仅对属于 `parent_id` 且在 `turn_ids` 中的未处理轮次幂等写入 `handled_at = now`（不覆盖既有处理时间），返回本次新确认条数。
    async fn mark_collab_turns_handled(
        &self,
        parent_id: &str,
        turn_ids: &[String],
        now: i64,
    ) -> Result<u64, StoreError>;

    /// 追加一条带严格自增序号 `seq` 的事件并落盘返回完整信封。
    async fn append_event(
        &self,
        session_id: Option<&str>,
        event: Event,
    ) -> Result<EventEnvelope, StoreError>;
    /// 按全局序号增量拉取 `(since_seq, ...]` 事件（断线续传核心查询）。
    async fn list_events_since(
        &self,
        since_seq: u64,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 按游标向前分页查询单个会话的历史事件流（`before_seq = None` 取最新，返回升序结果）。
    async fn list_session_events_before(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 按闭区间 `[start_seq, end_seq]` 升序分页查询单个会话的事件流（复用 `idx_events_session_seq`）。
    async fn list_session_events_range(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 精确取接收会话的审批回执。接收方后续清屏时旧回执失效，不能复用原先授权。
    async fn history_receipt(
        &self,
        recipient: &str,
        seq: u64,
    ) -> Result<Option<EventEnvelope>, StoreError>;
    /// 仅读取授权时点之前、当时最后一次清屏之后的对话正文。倒序翻页，不加载原始附件和工具数据。
    async fn snapshot_dialogue(
        &self,
        session_id: &str,
        cutoff: u64,
        before: u64,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 获取当前最新事件序号（空库返回 0）。
    async fn latest_seq(&self) -> Result<u64, StoreError>;
    /// 查询单个会话用于全局统计与上下文曲线聚合的轻量事件（仅回合结束、上下文更新、清屏与切换事件）。
    async fn list_session_telemetry_events(
        &self,
        session_id: &str,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 通过索引查询会话在最近一次切换边界之后的最新成功回合结束序号（用于切换 Agent 保存原线程断点）。
    async fn latest_checkpoint_seq(&self, session_id: &str) -> Result<Option<u64>, StoreError>;
    /// 通过覆盖索引判断会话在 `max(after_seq, 最近清屏序号)` 之后是否存在可交接事件（避免切换时全表扫描）。
    async fn has_handoff_events_after(
        &self,
        session_id: &str,
        after_seq: u64,
    ) -> Result<bool, StoreError>;
    /// 已配对 Link 与凭证管理。
    async fn save_link(&self, link: &StoredLink) -> Result<(), StoreError>;
    async fn get_link(&self, link_id: &str) -> Result<Option<LinkInfo>, StoreError>;
    async fn find_link_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<StoredLink>, StoreError>;
    async fn list_links(&self) -> Result<Vec<LinkInfo>, StoreError>;
    async fn touch_link(&self, link_id: &str, seen_at: i64) -> Result<(), StoreError>;
    async fn rename_link(&self, link_id: &str, name: &str) -> Result<bool, StoreError>;
    async fn delete_link(&self, link_id: &str) -> Result<bool, StoreError>;

    /// 外部 MCP 配置。
    async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError>;
    async fn save_external_mcp(&self, mcp: &ExternalMcpServer) -> Result<(), StoreError>;
    async fn delete_external_mcp(&self, name: &str) -> Result<bool, StoreError>;
}

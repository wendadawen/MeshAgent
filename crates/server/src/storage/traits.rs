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

/// 核心持久化存储接口。
#[async_trait]
pub trait Store: Send + Sync {
    /// 读取或写入节点级键值元数据（如 `node_id`）。
    async fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError>;
    async fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError>;
    /// 在单个事务内原子写入多组节点级键值元数据，避免半更新状态。
    async fn set_meta_batch(&self, pairs: &[(&str, &str)]) -> Result<(), StoreError>;

    /// 会话增删改查（支持按关键词搜索与归档筛选）。
    async fn save_session(&self, session: &Session) -> Result<(), StoreError>;
    /// 读取会话内保存的各 Agent 模型参数与原生线程标识。
    async fn get_agent_profiles(&self, session_id: &str) -> Result<Vec<AgentProfile>, StoreError>;
    /// 仅更新会话内保存的各 Agent 线程档案（供交接摘要注入后幂等推进 `last_seq`，不覆盖并发更新的会话快照）。
    async fn save_agent_profiles(
        &self,
        session_id: &str,
        profiles: &[AgentProfile],
    ) -> Result<(), StoreError> {
        let _ = (session_id, profiles);
        Ok(())
    }
    /// 原子写入会话快照、各 Agent 线程档案与切换事件，避免重启看到缺半的切换状态。
    async fn save_session_switch_events(
        &self,
        session: &Session,
        profiles: &[AgentProfile],
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 原子写入会话快照与一组会话事件；当 `clear_auto_continue_paused` 为真时，在同一事务内解除协作自动继续暂停标记。
    async fn save_session_events_and_resume(
        &self,
        session: &Session,
        events: Vec<Event>,
        clear_auto_continue_paused: bool,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 原子写入会话快照和对应事件（不触碰协作自动继续暂停标记）。
    async fn save_session_events(
        &self,
        session: &Session,
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.save_session_events_and_resume(session, events, false)
            .await
    }
    async fn get_session(&self, session_id: &str) -> Result<Option<Session>, StoreError>;
    /// 翻页仅校验会话是否存在，无需构造完整会话快照。
    async fn session_exists(&self, session_id: &str) -> Result<bool, StoreError> {
        Ok(self.get_session(session_id).await?.is_some())
    }
    async fn list_sessions(
        &self,
        include_archived: bool,
        query: Option<&str>,
    ) -> Result<Vec<Session>, StoreError>;
    /// 启动时在单事务内重置上次异常退出遗留的忙碌会话，为每个被重置会话写入 `recovered-{now}` 中断收尾事件并闭合运行中协作轮次（保留未处理终态与暂停标记），返回被重置的会话 ID 列表；任一步失败整体回滚。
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
    /// 单语句原子将未暂停会话置为暂停；仅当本次确实由未暂停翻转为暂停时返回 `true`。
    async fn try_pause_auto_continue(&self, session_id: &str) -> Result<bool, StoreError>;

    /// 写入或推进单轮协作记录；防父/子/轮号篡改、防终态回退与覆盖处理时间，重复写入幂等。
    /// 不落盘 `summary` 原文/摘要（返回值的 `summary` 恒为 `None`，由上层按事件区间按需提取）。
    async fn upsert_collab_turn(&self, turn: &CollabTurn) -> Result<CollabTurn, StoreError>;
    /// 按 `(parent_id, child_id)` 精确查询单轮协作记录（`turn_id = None` 时取最新一轮）。
    async fn get_collab_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Option<&str>,
    ) -> Result<Option<CollabTurn>, StoreError>;
    /// 计算该子会话的下一协作轮号；若 `turn_id` 已存在则返回 `Ok(None)`。
    async fn next_collab_round(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: &str,
    ) -> Result<Option<u32>, StoreError>;
    /// 按父会话查询协作轮次（严格按 `parent_id` 隔离，可选按 `child_id` 与未处理过滤，按创建时间与轮号升序）。
    async fn list_collab_turns(
        &self,
        parent_id: &str,
        child_id: Option<&str>,
        unhandled_only: bool,
    ) -> Result<Vec<CollabTurn>, StoreError>;
    /// 仅对属于 `parent_id` 且在 `turn_ids` 中的未处理终态轮次幂等写入 `handled_at = now`（不覆盖既有处理时间），
    /// 返回本次真实更新的协作轮次列表。
    async fn mark_collab_turns_handled(
        &self,
        parent_id: &str,
        turn_ids: &[String],
        now: i64,
    ) -> Result<Vec<CollabTurn>, StoreError>;
    /// 归档父会话时单事务闭合其全部遗留 `Running` 协作轮次并标记该父会话全部未处理轮次为已处理。
    async fn close_and_handle_parent_collab_turns(
        &self,
        parent_id: &str,
        now: i64,
    ) -> Result<(), StoreError>;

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
    /// 按全局序号倒序分页拉取最近事件（`before_seq = None` 从最新序号开始，返回 `seq DESC`）。
    async fn list_recent_events(
        &self,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 倒序查询事件头（不读正文或附件），仅用于握手筛选候选水位。
    async fn recent_event_headers(
        &self,
        through: u64,
        limit: u32,
    ) -> Result<Vec<(u64, Option<String>, String)>, StoreError>;
    /// 历史候选页；内部可能仍含外置附件引用，必须经 finish_history_page 后才能下发。
    async fn history_candidates(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 按恢复后的大小裁掉过旧事件，再装载剩余附件。布尔值表示页首被裁掉。
    async fn finish_history_page(
        &self,
        events: Vec<EventEnvelope>,
        budget: usize,
    ) -> Result<(Vec<EventEnvelope>, bool), StoreError>;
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
    /// 按闭区间 `[start_seq, end_seq]` 及事件类型白名单升序分页查询单个会话的事件流（避免无关高频事件挤占页长上限）。
    async fn list_session_events_range_by_types(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        event_types: &[&str],
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    /// 按闭区间 `[start_seq, end_seq]` 及事件类型白名单倒序查询单会话最新事件（返回 `seq DESC`，不水合外置大附件）。
    async fn list_session_events_range_by_types_desc(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        event_types: &[&str],
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let mut events = self
            .list_session_events_range_by_types(session_id, start_seq, end_seq, event_types, limit)
            .await?;
        events.reverse();
        Ok(events)
    }
    /// 获取当前最新事件序号（空库返回 0）。
    async fn latest_seq(&self) -> Result<u64, StoreError>;
    /// 按序逐条读取 `(after_seq, through_seq]` 内遥测事件。读取可能中断，调用方只在成功后提交草稿。
    async fn scan_session_telemetry_events(
        &self,
        session_id: &str,
        after_seq: u64,
        through_seq: u64,
        visit: &mut (dyn FnMut(EventEnvelope) + Send),
    ) -> Result<(), StoreError>;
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

//! 存储层核心抽象接口（7 大交接点之一）。
//!
//! 上层会话与网关模块只依赖本接口读写状态，绝不直接编写 SQL 或触碰数据库文件细节。

use async_trait::async_trait;
use mesh_protocol::{Event, EventEnvelope, ExternalMcpServer, LinkInfo, LinkLevel, Session};
use thiserror::Error;

/// 存储层统一错误。
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("数据库连接或迁移失败: {0}")]
    Init(String),
    #[error("数据读写失败: {0}")]
    Query(String),
    #[error("数据编解码失败: {0}")]
    Codec(String),
    #[error("目标记录不存在: {0}")]
    NotFound(String),
}

/// 持久化的已配对 Link 记录（含凭证哈希，不存明文）。
#[derive(Debug, Clone)]
pub struct StoredLink {
    pub info: LinkInfo,
    pub token_hash: String,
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
    /// 原子写入会话快照和对应事件，避免重启时看到缺半的切换状态。
    async fn save_session_events(
        &self,
        session: &Session,
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError>;
    async fn get_session(&self, session_id: &str) -> Result<Option<Session>, StoreError>;
    async fn list_sessions(
        &self,
        include_archived: bool,
        query: Option<&str>,
    ) -> Result<Vec<Session>, StoreError>;
    /// 启动时一次性重置上次异常退出遗留的忙碌状态会话，并返回被重置的会话 ID 列表以便闭合未结回合。
    async fn reset_busy_sessions(&self, now: i64) -> Result<Vec<String>, StoreError>;

    /// 读取或设置管理员对指定会话、规范化路径的单文件只读授权。
    async fn is_workspace_file_shared(
        &self,
        session_id: &str,
        path: &str,
    ) -> Result<bool, StoreError>;
    async fn set_workspace_file_shared(
        &self,
        session_id: &str,
        path: &str,
        shared: bool,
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
    /// 按游标向前分页查询单个会话的历史事件流（`before_seq = None` 取最新，返回升序结果）。
    async fn list_session_events_before(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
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
    /// 查询一条原生线程上最近落盘的费用计数器。
    async fn last_cost_counter(
        &self,
        session_id: &str,
        external_id: &str,
    ) -> Result<Option<u64>, StoreError>;
    /// 按时间窗口查询回合完成事件（用于多桶额度本地真实统计）。
    async fn list_turn_events_since(&self, since_ts: i64)
    -> Result<Vec<EventEnvelope>, StoreError>;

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
    async fn update_link_level(&self, link_id: &str, level: LinkLevel) -> Result<bool, StoreError>;
    async fn delete_link(&self, link_id: &str) -> Result<bool, StoreError>;

    /// 外部 MCP 配置。
    async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError>;
    async fn save_external_mcp(&self, mcp: &ExternalMcpServer) -> Result<(), StoreError>;
    async fn delete_external_mcp(&self, name: &str) -> Result<bool, StoreError>;
}

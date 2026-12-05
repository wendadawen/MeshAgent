//! SQLite 持久化实现（占位骨架，由服务端核心子代理完整落地）。

use std::path::Path;

use async_trait::async_trait;
use mesh_protocol::{
    AccountProfile, DeviceInfo, Event, EventEnvelope, ExternalMcpServer, Session,
};

use crate::storage::traits::{Store, StoreError, StoredDevice};

/// 基于 SQLite 的存储实现。
pub struct SqliteStore;

impl SqliteStore {
    /// 打开指定数据目录下的 SQLite 数据库并执行迁移。
    pub async fn open(_data_dir: &Path) -> Result<Self, StoreError> {
        Err(StoreError::Init("SQLite 存储尚未实现".into()))
    }

    /// 创建纯内存 SQLite 数据库（供单元测试使用）。
    pub async fn open_in_memory() -> Result<Self, StoreError> {
        Err(StoreError::Init("SQLite 内存库尚未实现".into()))
    }
}

#[async_trait]
impl Store for SqliteStore {
    async fn get_meta(&self, _key: &str) -> Result<Option<String>, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn set_meta(&self, _key: &str, _value: &str) -> Result<(), StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn save_session(&self, _session: &Session) -> Result<(), StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn get_session(&self, _session_id: &str) -> Result<Option<Session>, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn list_sessions(
        &self,
        _include_archived: bool,
        _query: Option<&str>,
    ) -> Result<Vec<Session>, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn append_event(
        &self,
        _session_id: Option<&str>,
        _event: Event,
    ) -> Result<EventEnvelope, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn list_events_since(
        &self,
        _since_seq: u64,
        _limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn list_session_events(
        &self,
        _session_id: &str,
        _limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn latest_seq(&self) -> Result<u64, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn save_device(&self, _device: &StoredDevice) -> Result<(), StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn find_device_by_token_hash(
        &self,
        _token_hash: &str,
    ) -> Result<Option<StoredDevice>, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn list_devices(&self) -> Result<Vec<DeviceInfo>, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn touch_device(&self, _device_id: &str, _seen_at: i64) -> Result<(), StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn delete_device(&self, _device_id: &str) -> Result<bool, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn list_accounts(&self) -> Result<Vec<AccountProfile>, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn save_account(&self, _account: &AccountProfile) -> Result<(), StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }

    async fn save_external_mcp(&self, _mcp: &ExternalMcpServer) -> Result<(), StoreError> {
        Err(StoreError::Query("尚未实现".into()))
    }
}

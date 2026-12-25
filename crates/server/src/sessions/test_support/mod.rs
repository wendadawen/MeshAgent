//! `sessions/` 与 `team/` 共享测试基座：统一临时目录自动回收、`TestHub`、假驱动与事件等待。

pub(crate) mod events;
mod fake_config;
pub(crate) mod fake_driver;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use mesh_protocol::{PermissionMode, ProviderKind, Session};
use mesh_providers::{MockDriver, ProviderRegistry, SessionDriver};
use uuid::Uuid;

use crate::sessions::{CreateChildParams, CreateSessionParams, SessionManager};
use crate::storage::SqliteStore;

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// 统一测试 Hub 夹具：封装内存 SQLite、临时目录（`Drop` 自动清理）与 `SessionManager`。
pub(crate) struct TestHub {
    pub root: PathBuf,
    pub data_dir: PathBuf,
    pub work_dir: PathBuf,
    pub store: Arc<SqliteStore>,
    pub providers: Arc<ProviderRegistry>,
    pub manager: Arc<SessionManager>,
}

impl Drop for TestHub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl TestHub {
    pub(crate) async fn with_drivers(
        tag: &str,
        drivers: Vec<Arc<dyn SessionDriver>>,
    ) -> Result<Self, String> {
        let root = std::env::temp_dir().join(format!("mesh-{tag}-{}", Uuid::new_v4()));
        let data_dir = root.join("data");
        let work_dir = root.join("work");
        tokio::fs::create_dir_all(&data_dir)
            .await
            .map_err(|e| e.to_string())?;
        tokio::fs::create_dir_all(&work_dir)
            .await
            .map_err(|e| e.to_string())?;
        let store = Arc::new(
            SqliteStore::open_in_memory()
                .await
                .map_err(|e| e.to_string())?,
        );
        let mut reg = ProviderRegistry::new();
        for driver in drivers {
            reg.register(driver);
        }
        let providers = Arc::new(reg);
        let manager = Arc::new(SessionManager::new(
            Arc::clone(&store),
            Arc::clone(&providers),
            data_dir.clone(),
        ));
        Ok(Self {
            root,
            data_dir,
            work_dir,
            store,
            providers,
            manager,
        })
    }

    pub(crate) async fn with_mock(tag: &str) -> Result<Self, String> {
        Self::with_drivers(tag, vec![Arc::new(MockDriver::new())]).await
    }

    pub(crate) fn cwd(&self) -> Option<String> {
        Some(self.work_dir.to_string_lossy().into_owned())
    }

    pub(crate) async fn create_session(
        &self,
        provider: ProviderKind,
        model: Option<&str>,
        title: Option<&str>,
        permission: Option<PermissionMode>,
    ) -> Result<Session, String> {
        self.manager
            .create_session(CreateSessionParams {
                provider,
                model: model.map(str::to_owned),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: self.cwd(),
                title: title.map(str::to_owned),
                permission,
            })
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) async fn create_child(
        &self,
        parent_id: &str,
        title: &str,
        model: &str,
        permission: PermissionMode,
    ) -> Result<Session, String> {
        self.manager
            .create_child_session(CreateChildParams {
                id: Uuid::new_v4().to_string(),
                parent_id: parent_id.to_owned(),
                title: title.to_owned(),
                provider: ProviderKind::Mock,
                model: model.to_owned(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: self.cwd(),
                permission,
            })
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) async fn set_delegated(
        &self,
        map: BTreeMap<ProviderKind, Vec<String>>,
    ) -> Result<(), String> {
        let encoded = serde_json::to_string(&map).map_err(|e| e.to_string())?;
        self.store
            .set_meta("delegated_models", &encoded)
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) async fn restart_manager(&mut self) -> Arc<SessionManager> {
        self.manager.shutdown_all().await;
        let next = Arc::new(SessionManager::new(
            Arc::clone(&self.store),
            Arc::clone(&self.providers),
            self.data_dir.clone(),
        ));
        self.manager = Arc::clone(&next);
        next
    }
}

/// 构造 `Mock` 厂商授权模型映射。
pub(crate) fn mock_delegation_map(models: &[&str]) -> BTreeMap<ProviderKind, Vec<String>> {
    if models.is_empty() {
        BTreeMap::new()
    } else {
        BTreeMap::from([(
            ProviderKind::Mock,
            models.iter().map(|s| (*s).into()).collect(),
        )])
    }
}

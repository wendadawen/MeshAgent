//! 桌面端与移动端共享的更新状态容器、操作互斥锁、桥接事件载荷与配置读写校验。

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::Serialize;

use crate::mirror::{
    MirrorMode, UpdaterConfig, UpdaterConfigDto, load_config, normalize_mirror_prefix, save_config,
};
use crate::{SetUpdateConfigInput, UpdateStateDto};

const CONFIG_FILE_NAME: &str = "updater.json";

/// 推给前端的统一更新状态桥接事件（桌面端与移动端共享）。
#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateBridgeEvent<'a> {
    UpdateChanged { update: &'a UpdateStateDto },
}

/// 更新配置写入时的分类错误（供原生壳映射为协议错误码）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    InvalidMirror(&'static str),
    Storage(String),
}

impl ConfigError {
    /// 将配置错误映射为宿主协议错误载荷（保持 `mesh-updater` 零内部依赖）。
    pub fn into_coded<C, E>(self, invalid: C, storage: C, build: impl FnOnce(C, String) -> E) -> E {
        match self {
            Self::InvalidMirror(msg) => build(invalid, msg.to_owned()),
            Self::Storage(msg) => build(storage, msg),
        }
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 跨平台更新状态机核心：封装当前状态快照、待安装句柄与防重入异步操作锁。
pub struct UpdaterCore<P> {
    current: Mutex<Option<UpdateStateDto>>,
    pending: Mutex<Option<P>>,
    operation: tokio::sync::Mutex<()>,
}

impl<P> Default for UpdaterCore<P> {
    fn default() -> Self {
        Self {
            current: Mutex::new(None),
            pending: Mutex::new(None),
            operation: tokio::sync::Mutex::new(()),
        }
    }
}

impl<P> UpdaterCore<P> {
    pub fn snapshot(&self, current_version: &str) -> UpdateStateDto {
        lock_unpoisoned(&self.current)
            .clone()
            .unwrap_or_else(|| UpdateStateDto::Idle {
                current: current_version.to_owned(),
            })
    }

    pub fn publish<F>(&self, next: UpdateStateDto, emit: F) -> UpdateStateDto
    where
        F: FnOnce(UpdateBridgeEvent<'_>),
    {
        *lock_unpoisoned(&self.current) = Some(next.clone());
        emit(UpdateBridgeEvent::UpdateChanged { update: &next });
        next
    }

    /// 统一发布错误状态并原样返回错误消息，供桌面端与移动端构造协议错误载荷。
    pub fn publish_error<F>(&self, current: String, message: String, emit: F) -> String
    where
        F: FnOnce(UpdateBridgeEvent<'_>),
    {
        self.publish(
            UpdateStateDto::Error {
                current,
                message: message.clone(),
            },
            emit,
        );
        message
    }

    pub fn try_lock_operation(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.operation.try_lock().ok()
    }

    pub fn set_pending(&self, pending: Option<P>) {
        *lock_unpoisoned(&self.pending) = pending;
    }

    pub fn take_pending(&self) -> Option<P> {
        lock_unpoisoned(&self.pending).take()
    }

    pub fn with_pending<R>(&self, f: impl FnOnce(Option<&P>) -> R) -> R {
        f(lock_unpoisoned(&self.pending).as_ref())
    }
}

/// 读取应用数据目录中的更新配置，目录或文件缺失时回落默认值。
pub async fn load_config_in_dir(app_data_dir: Option<&Path>) -> UpdaterConfig {
    match app_data_dir {
        Some(dir) => load_config(&dir.join(CONFIG_FILE_NAME)).await,
        None => UpdaterConfig::default(),
    }
}

/// 读取应用数据目录中的更新配置快照 DTO（供桌面端与移动端命令直接返回）。
pub async fn read_config_dto(app_data_dir: Option<&Path>) -> UpdaterConfigDto {
    UpdaterConfigDto::from_config(&load_config_in_dir(app_data_dir).await)
}

/// 校验自定义镜像前缀并将更新配置原子落盘。
pub async fn apply_config_in_dir(
    app_data_dir: Option<&Path>,
    input: SetUpdateConfigInput,
) -> Result<UpdaterConfigDto, ConfigError> {
    let custom_url = if input.custom_url.trim().is_empty() {
        if input.mode == MirrorMode::Custom {
            return Err(ConfigError::InvalidMirror(
                "自定义镜像模式必须填写以 https:// 开头的有效网址",
            ));
        }
        String::new()
    } else {
        normalize_mirror_prefix(&input.custom_url).ok_or(ConfigError::InvalidMirror(
            "自定义镜像地址必须是以 https:// 开头的有效网址",
        ))?
    };
    let cfg = UpdaterConfig {
        mode: input.mode,
        custom_url,
        auto_check: input.auto_check,
    };
    let path = app_data_dir
        .map(|dir| dir.join(CONFIG_FILE_NAME))
        .ok_or_else(|| ConfigError::Storage("无法定位应用配置目录".into()))?;
    save_config(&path, &cfg)
        .await
        .map_err(ConfigError::Storage)?;
    Ok(UpdaterConfigDto::from_config(&cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MirrorMode;

    #[test]
    fn operation_lock_rejects_reentrant_calls() {
        let core: UpdaterCore<String> = UpdaterCore::default();
        let guard = core.try_lock_operation();
        assert!(guard.is_some());
        assert!(core.try_lock_operation().is_none());
        drop(guard);
        assert!(core.try_lock_operation().is_some());
    }

    #[test]
    fn snapshot_publish_and_pending_slots_keep_contract() {
        let core: UpdaterCore<&'static str> = UpdaterCore::default();
        assert_eq!(
            serde_json::to_value(core.snapshot("0.6.5")).unwrap(),
            serde_json::json!({ "status": "idle", "current": "0.6.5" })
        );
        let mut emitted = None;
        core.publish(
            UpdateStateDto::Checking {
                current: "0.6.5".into(),
            },
            |ev| emitted = serde_json::to_value(ev).ok(),
        );
        assert_eq!(
            emitted,
            Some(serde_json::json!({
                "kind": "update_changed",
                "update": { "status": "checking", "current": "0.6.5" }
            }))
        );
        core.set_pending(Some("v0.7.0"));
        assert_eq!(core.take_pending(), Some("v0.7.0"));
        assert_eq!(core.take_pending(), None);
    }

    #[tokio::test]
    async fn apply_config_validates_mirror_and_persists() {
        let dir = std::env::temp_dir().join(format!(
            "mesh-updater-state-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let bad = apply_config_in_dir(
            Some(&dir),
            SetUpdateConfigInput {
                mode: MirrorMode::Custom,
                custom_url: "http://insecure.example.com".into(),
                auto_check: true,
            },
        )
        .await;
        assert!(matches!(bad, Err(ConfigError::InvalidMirror(_))));
        let empty_custom = apply_config_in_dir(
            Some(&dir),
            SetUpdateConfigInput {
                mode: MirrorMode::Custom,
                custom_url: "   ".into(),
                auto_check: true,
            },
        )
        .await;
        assert!(matches!(empty_custom, Err(ConfigError::InvalidMirror(_))));
        assert!(matches!(
            apply_config_in_dir(
                None,
                SetUpdateConfigInput {
                    mode: MirrorMode::Direct,
                    custom_url: String::new(),
                    auto_check: false,
                },
            )
            .await,
            Err(ConfigError::Storage(_))
        ));
        let saved = apply_config_in_dir(
            Some(&dir),
            SetUpdateConfigInput {
                mode: MirrorMode::Custom,
                custom_url: "https://mirror.example.com".into(),
                auto_check: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(saved.custom_url, "https://mirror.example.com/");
        assert!(!saved.auto_check);
        assert_eq!(read_config_dto(Some(&dir)).await, saved);
        assert_eq!(
            ConfigError::InvalidMirror("bad").into_coded("invalid", "storage", |c, m| (c, m)),
            ("invalid", "bad".to_owned())
        );
        assert_eq!(
            ConfigError::Storage("io".into()).into_coded("invalid", "storage", |c, m| (c, m)),
            ("storage", "io".to_owned())
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}

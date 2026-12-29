//! 父子权限天花板与级联降级：通过 `archive_locks[root_id]` 串行化父子权限变更，
//! 消除子提权 TOCTOU，并在父降级为 `Ask` 时级联降级/收回全部未归档 `Auto` 子会话。

use std::sync::Arc;

use mesh_protocol::{PermissionMode, Session};

use crate::sessions::SessionError;
use crate::sessions::live::LiveSession;
use crate::sessions::manager::SessionManager;
use crate::util::now_ms;

const MAX_SYNC_RETRIES: usize = 4;

impl SessionManager {
    /// 修改会话权限；子会话提权为 `Auto` 与父会话降级为 `Ask` 统一持 `archive_locks[root_id]` 串行化，
    /// 锁序恒为 `archive_locks[root_id] -> session.action`，绝不持双 `action` 锁。
    pub async fn set_permission(
        &self,
        session_id: &str,
        permission: PermissionMode,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let root_id = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            state
                .session
                .parent_id
                .clone()
                .unwrap_or_else(|| session_id.to_owned())
        };
        let archive_lock = self.archive_locks.get_or_create(&root_id);
        let result = {
            let _archive_guard = archive_lock.lock().await;
            self.set_permission_serialized(&live, &root_id, permission)
                .await
        };
        drop(archive_lock);
        self.archive_locks.prune(&root_id);
        result
    }

    async fn set_permission_serialized(
        &self,
        live: &Arc<LiveSession>,
        root_id: &str,
        permission: PermissionMode,
    ) -> Result<Session, SessionError> {
        let updated = {
            let _action = live.action.lock().await;
            let parent_id = {
                let state = live.inner.lock().await;
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                state.session.parent_id.clone()
            };
            // 在 `archive_locks[root_id] -> child.action` 内复核父权限天花板，彻底消除提权/降级竞态。
            if permission == PermissionMode::Auto
                && let Some(pid) = parent_id.as_deref()
            {
                let parent = self.get_session(pid).await?;
                if parent.permission != PermissionMode::Auto {
                    return Err(SessionError::InvalidInput(
                        "Ask 模式父会话的子会话不允许提权为 Auto".into(),
                    ));
                }
            }
            self.apply_permission_locked(live, permission, parent_id.as_deref())
                .await?
        };
        // 父会话落盘为 `Ask` 后立即级联降级所有仍为 `Auto` 的直属未归档子会话（已释放父 `action`）。
        if updated.parent_id.is_none() && permission == PermissionMode::Ask {
            self.cascade_downgrade_children_to_ask(root_id).await?;
        }
        Ok(self.engine.enrich(updated).await)
    }

    async fn cascade_downgrade_children_to_ask(&self, parent_id: &str) -> Result<(), SessionError> {
        let children = self.list_child_sessions(parent_id, false).await?;
        let mut first_err = None;
        for child in children
            .into_iter()
            .filter(|c| c.permission == PermissionMode::Auto)
        {
            let child_live = match self.live_for(&child.id).await {
                Ok(live) => live,
                Err(err) => {
                    tracing::warn!(child_id = %child.id, "级联降级获取子会话失败: {err}");
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            };
            let _child_action = child_live.action.lock().await;
            let skip = {
                let state = child_live.inner.lock().await;
                state.session.archived || state.session.permission != PermissionMode::Auto
            };
            if skip {
                continue;
            }
            if let Err(err) = self
                .apply_permission_locked(&child_live, PermissionMode::Ask, Some(parent_id))
                .await
            {
                // 驱动拒收降级时立即摘除旧驱动并强制落库 Ask，确保无运行中 Auto 子会话残留。
                tracing::warn!(
                    parent_id,
                    child_id = %child.id,
                    "子会话热同步降级 Ask 失败，收回驱动并强制落盘: {err}"
                );
                let (taken, expected_gen) = {
                    let mut state = child_live.inner.lock().await;
                    (state.take_driver(), state.driver_gen)
                };
                child_live
                    .retire_driver_and_settle_turn(
                        &self.engine,
                        taken,
                        true,
                        format!("子会话权限降级 Ask 失败，已收回驱动: {err}"),
                    )
                    .await;
                let mut installed_during_commit = false;
                match child_live
                    .commit_session_update(
                        &self.engine,
                        |state| {
                            if state.session.archived {
                                return Err(SessionError::Archived);
                            }
                            let mut next = state.session.clone();
                            next.permission = PermissionMode::Ask;
                            next.updated_at = now_ms();
                            Ok(next)
                        },
                        |state, saved| {
                            installed_during_commit =
                                state.driver.is_some() || state.driver_gen != expected_gen;
                            state.session.permission = saved.permission;
                            state.session.updated_at = saved.updated_at;
                        },
                    )
                    .await
                {
                    Ok(_) => {
                        if installed_during_commit {
                            self.resync_driver_permission_or_retire(
                                &child_live,
                                PermissionMode::Ask,
                            )
                            .await;
                        }
                    }
                    Err(save_err) if !matches!(save_err, SessionError::Archived) => {
                        // 安全降级：无论落盘是否成功，立即将内存权限收口为 Ask；
                        // 仅在无活跃驱动时递增 driver_gen 废止在途 Auto 冷启，有驱动时保持事件泵代际绑定，
                        // 再交由下方热同步降级或按需摘驱退役。
                        let has_driver = {
                            let mut state = child_live.inner.lock().await;
                            state.session.permission = PermissionMode::Ask;
                            if state.driver.is_none() {
                                state.driver_gen = state.driver_gen.saturating_add(1);
                            }
                            state.driver.is_some()
                        };
                        if has_driver {
                            self.resync_driver_permission_or_retire(
                                &child_live,
                                PermissionMode::Ask,
                            )
                            .await;
                        }
                        if first_err.is_none() {
                            first_err = Some(save_err);
                        }
                    }
                    Err(_) => {}
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    async fn apply_permission_locked(
        &self,
        live: &Arc<LiveSession>,
        permission: PermissionMode,
        expected_parent: Option<&str>,
    ) -> Result<Session, SessionError> {
        let mut synced_driver: Option<(
            Arc<dyn mesh_providers::DriverSession>,
            u64,
            PermissionMode,
        )> = None;
        let mut committed: Option<(Session, u64)> = None;
        for _ in 0..=MAX_SYNC_RETRIES {
            let (sync_target, expected_gen) = {
                let state = live.inner.lock().await;
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                let target = match state.driver.clone() {
                    None => None,
                    Some(_)
                        if synced_driver
                            .as_ref()
                            .is_some_and(|(_, g, _)| *g == state.driver_gen) =>
                    {
                        None
                    }
                    Some(driver) => Some((driver, state.driver_gen, state.session.permission)),
                };
                (target, state.driver_gen)
            };
            if let Some((driver, driver_gen, prev_perm)) = sync_target {
                if let Err(err) = driver.set_permission(permission).await {
                    if live.inner.lock().await.driver_gen != driver_gen {
                        continue;
                    }
                    return Err(SessionError::Provider(err.to_string()));
                }
                synced_driver = Some((driver, driver_gen, prev_perm));
                continue;
            }
            let mut gen_mismatch = false;
            let mut installed_during_commit = false;
            let res = live
                .commit_session_update(
                    &self.engine,
                    |state| {
                        if state.session.archived {
                            return Err(SessionError::Archived);
                        }
                        if state.session.parent_id.as_deref() != expected_parent {
                            return Err(SessionError::Busy);
                        }
                        if state.driver_gen != expected_gen {
                            gen_mismatch = true;
                            return Err(SessionError::Busy);
                        }
                        let mut updated = state.session.clone();
                        updated.permission = permission;
                        updated.updated_at = now_ms();
                        Ok(updated)
                    },
                    |state, saved| {
                        installed_during_commit = state.driver_gen != expected_gen;
                        state.session.permission = saved.permission;
                        state.session.updated_at = saved.updated_at;
                    },
                )
                .await;
            match res {
                Ok(updated) => {
                    if installed_during_commit {
                        self.resync_driver_permission_or_retire(live, permission)
                            .await;
                    }
                    committed = Some((updated, expected_gen));
                    break;
                }
                Err(_) if gen_mismatch => continue,
                Err(err) => {
                    self.rollback_synced_driver_permission(
                        live,
                        synced_driver,
                        "权限落盘失败且回滚驱动失败，已收回驱动",
                    )
                    .await;
                    return Err(err);
                }
            }
        }
        let Some((updated, _)) = committed else {
            self.rollback_synced_driver_permission(
                live,
                synced_driver,
                "权限同步重试耗尽且回滚驱动失败，已收回驱动",
            )
            .await;
            return Err(SessionError::Provider("驱动持续重建，未能同步权限".into()));
        };
        Ok(updated)
    }

    /// 回滚已热同步但未成功落盘的驱动权限；回滚失败则摘除对应代际驱动并收尾活跃回合。
    async fn rollback_synced_driver_permission(
        &self,
        live: &Arc<LiveSession>,
        synced_driver: Option<(Arc<dyn mesh_providers::DriverSession>, u64, PermissionMode)>,
        reason: &'static str,
    ) {
        let Some((driver, driver_gen, prev_perm)) = synced_driver else {
            return;
        };
        if live.inner.lock().await.driver_gen != driver_gen {
            return;
        }
        if driver.set_permission(prev_perm).await.is_ok() {
            return;
        }
        let taken = {
            let mut state = live.inner.lock().await;
            if state.driver_gen == driver_gen {
                state.take_driver()
            } else {
                (None, None)
            }
        };
        if taken.0.is_some() {
            live.retire_driver_and_settle_turn(&self.engine, taken, true, reason.into())
                .await;
        }
    }

    async fn resync_driver_permission_or_retire(
        &self,
        live: &Arc<LiveSession>,
        permission: PermissionMode,
    ) {
        let mut synced_gen = None;
        for _ in 0..=MAX_SYNC_RETRIES {
            let target = {
                let state = live.inner.lock().await;
                if state.session.archived {
                    return;
                }
                state
                    .driver
                    .clone()
                    .filter(|_| synced_gen != Some(state.driver_gen))
                    .map(|d| (d, state.driver_gen))
            };
            let Some((driver, driver_gen)) = target else {
                return;
            };
            if let Err(err) = driver.set_permission(permission).await {
                if live.inner.lock().await.driver_gen != driver_gen {
                    continue;
                }
                let taken = {
                    let mut state = live.inner.lock().await;
                    if state.driver_gen == driver_gen {
                        state.take_driver()
                    } else {
                        (None, None)
                    }
                };
                if taken.0.is_some() {
                    live.retire_driver_and_settle_turn(
                        &self.engine,
                        taken,
                        true,
                        format!("权限落盘期间新装入驱动同步失败，已收回驱动: {err}"),
                    )
                    .await;
                }
                return;
            }
            synced_gen = Some(driver_gen);
        }
        // 重试耗尽仍未同步到最新活驱动时主动收回，绝不静默留下权限不一致的活跃驱动。
        let taken = {
            let mut state = live.inner.lock().await;
            if state.session.archived
                || state.driver.is_none()
                || synced_gen == Some(state.driver_gen)
            {
                (None, None)
            } else {
                state.take_driver()
            }
        };
        if taken.0.is_some() {
            live.retire_driver_and_settle_turn(
                &self.engine,
                taken,
                true,
                "权限落盘期间驱动持续重建，未能同步新权限，已收回驱动".into(),
            )
            .await;
        }
    }
}

#[cfg(test)]
#[path = "permission_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "permission_drift_tests.rs"]
mod drift_tests;

#[cfg(test)]
#[path = "permission_failclosed_tests.rs"]
mod failclosed_tests;

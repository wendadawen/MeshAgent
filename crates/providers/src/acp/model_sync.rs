//! ACP 模型目录解析、回退缓存与远端模型切换同步（含 `"DEFAULT"` 大小写兼容与参数化重连恢复）。

use std::sync::atomic::Ordering;

use serde_json::json;

use super::conn::{AcpState, AppliedModel, CONTROL_TIMEOUT, DesiredModel, LiveConn, SyncOutcome};
use super::models::{AcpModel, resolve_model};
use super::open_session::legacy_fallback_model;
use crate::redact::redact_mcp_secrets;
use crate::traits::ProviderError;

impl AcpState {
    pub(super) async fn resolve_legacy_catalog(&self) -> Vec<AcpModel> {
        let known = self.known_models.lock().await.clone();
        if !known.is_empty() {
            return known;
        }
        let cached = self.cached_models.lock().await.clone();
        if !cached.is_empty() {
            return cached;
        }
        if self.probed_legacy_catalog.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let (_, probed) = self.adapter.probe().await;
        if !probed.is_empty() {
            // 仅在真正拿到非空目录后置位，避免单次瞬态空探测永久毒化会话回退目录。
            self.probed_legacy_catalog.store(true, Ordering::SeqCst);
            *self.known_models.lock().await = probed.clone();
            let mut cache = self.cached_models.lock().await;
            if cache.is_empty() {
                *cache = probed.clone();
            }
        }
        probed
    }

    async fn apply_remote_model(
        &self,
        live: &LiveConn,
        resolved: &str,
        effort: Option<&str>,
    ) -> Result<(), ProviderError> {
        if let Some(config_id) = live.model_config_id.as_deref() {
            super::parameters::apply(live, config_id, resolved, effort).await
        } else {
            live.rpc
                .call(
                    "session/set_model",
                    json!({ "sessionId": live.session_id, "modelId": resolved }),
                    Some(CONTROL_TIMEOUT),
                )
                .await
                .map(|_| ())
                .map_err(|err| {
                    ProviderError::Process(redact_mcp_secrets(
                        &format!("ACP 切换模型 `{resolved}` 失败: {err}"),
                        &self.mcp_servers,
                    ))
                })
        }
    }

    pub(super) async fn sync_model_to(
        &self,
        live: &LiveConn,
        desired: &DesiredModel,
    ) -> Result<SyncOutcome, ProviderError> {
        let mut applied = live.applied_model.lock().await;
        let req_trimmed = desired.model.trim();
        let is_default_req = req_trimmed.is_empty() || req_trimmed.eq_ignore_ascii_case("default");
        if is_default_req && desired.effort.is_none() {
            if matches!(*applied, AppliedModel::ServerDefault) {
                return Ok(SyncOutcome::Applied);
            }
        } else if matches!(&*applied, AppliedModel::Explicit(cur) if cur == desired) {
            return Ok(SyncOutcome::Applied);
        }
        let parameterized = live.model_config_id.is_some();
        let probed_catalog = if !parameterized && live.available_models.is_empty() {
            self.resolve_legacy_catalog().await
        } else {
            Vec::new()
        };
        let catalog = if !live.available_models.is_empty() {
            live.available_models.as_slice()
        } else {
            probed_catalog.as_slice()
        };
        if is_default_req {
            if let Some(default_model) = live.default_model.as_ref() {
                // 参数化模式下未显式传 effort 时传 None，由 `parameters::apply` 以非显式 fallback 语义处理默认档位。
                let effort = if parameterized {
                    desired.effort.as_deref()
                } else {
                    desired
                        .effort
                        .as_deref()
                        .or(default_model.effort.as_deref())
                };
                let (resolved_def, eff_def) = if parameterized {
                    (default_model.model.clone(), effort.map(str::to_owned))
                } else {
                    resolve_model(&default_model.model, effort, catalog, false)
                        .or_else(|| {
                            (effort.is_none() || catalog.is_empty())
                                .then(|| legacy_fallback_model(&default_model.model, effort, false))
                        })
                        .ok_or_else(|| {
                            ProviderError::InvalidInput("默认模型不支持所选推理强度".into())
                        })?
                };
                *applied = AppliedModel::Unknown;
                self.apply_remote_model(live, &resolved_def, eff_def.as_deref())
                    .await?;
                *applied = if desired.effort.is_some() {
                    AppliedModel::Explicit(desired.clone())
                } else {
                    AppliedModel::ServerDefault
                };
                return Ok(SyncOutcome::Applied);
            }
            // 默认模型未知但显式指定了 effort 时不可静默忽略，需报错或重连。
            if desired.effort.is_some() {
                return Err(ProviderError::InvalidInput(
                    "ACP 服务端未上报默认模型，无法为默认模型单独应用推理强度".into(),
                ));
            }
            return if matches!(*applied, AppliedModel::ServerDefault) {
                Ok(SyncOutcome::Applied)
            } else {
                Ok(SyncOutcome::NeedsReconnect)
            };
        }
        let resolved = resolve_model(
            req_trimmed,
            desired.effort.as_deref(),
            catalog,
            parameterized,
        )
        .or_else(|| {
            catalog.is_empty().then(|| {
                legacy_fallback_model(req_trimmed, desired.effort.as_deref(), parameterized)
            })
        });
        let Some((resolved, effective_effort)) = resolved else {
            return Err(ProviderError::InvalidInput(format!(
                "ACP 服务端未提供匹配的模型变体: {req_trimmed}"
            )));
        };
        // 切换可能只完成部分选项，发起远端同步前统一先标脏，失败时绝不继续信任旧缓存。
        *applied = AppliedModel::Unknown;
        self.apply_remote_model(live, &resolved, effective_effort.as_deref())
            .await?;
        *applied = AppliedModel::Explicit(desired.clone());
        Ok(SyncOutcome::Applied)
    }
}

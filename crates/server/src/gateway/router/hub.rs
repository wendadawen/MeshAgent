//! Hub 控制面 RPC 路由：设置、配对码、Link 凭证、厂商探测、外部 MCP 与服务日志。

use std::path::PathBuf;
use std::sync::Arc;

use mesh_protocol::{
    ErrorCode, ErrorPayload, ExternalMcpServer, HubScope, HubSettings, ProviderKind, ProviderQuota,
    Reply,
};
use mesh_transport::sanitize_relay_url_for_pairing;

use super::{notify_hub, validate_id};
use crate::gateway::AppState;
use crate::gateway::idempotency::run_detached;
use crate::gateway::mcp::{check_mcp_store_constraints, validate_and_normalize_mcp};
use crate::gateway::settings::{self, SettingsPatch};

/// 串行化外部 MCP 校验与写入，防止并发提交大小写冲突名（如 `MyMcp` 与 `mymcp`）双双落盘。
static MCP_SAVE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// 所有 Link 读取设置时均剥离中继查询口令。
fn public_settings(mut settings: HubSettings) -> HubSettings {
    settings.relay_url = settings
        .relay_url
        .as_deref()
        .map(sanitize_relay_url_for_pairing)
        .filter(|u| !u.is_empty());
    settings
}

async fn after_mcp_change(state: &AppState) -> Result<Reply, ErrorPayload> {
    state.sessions.mark_all_mcp_dirty().await;
    notify_hub(state, HubScope::Mcps).await;
    Ok(Reply::ExternalMcps {
        servers: state.store.list_external_mcps().await?,
    })
}

pub(super) async fn get_hub_settings(state: &AppState) -> Result<Reply, ErrorPayload> {
    // 中继注册口令（?token=...）严格只写不回显，防止设备失窃或被撤销后仍持有私有中继口令。
    Ok(Reply::HubSettings(public_settings(
        state.settings.get().await,
    )))
}

pub(super) async fn update_hub_settings(
    state: &Arc<AppState>,
    link_id: &str,
    patch: SettingsPatch,
) -> Result<Reply, ErrorPayload> {
    // 一旦开始落盘，断连也不能中断后续发布或提前释放更新锁；锁内复核调用方 Link 仍有效防撤销后落盘。
    let link_id = link_id.to_owned();
    run_detached(state, |s| async move {
        if let Err(err) = s.auth.link(&link_id).await {
            return Err(err.into());
        }
        let updated = settings::apply_as(&s, Some(&link_id), patch).await?;
        notify_hub(&s, HubScope::Settings).await;
        Ok(Reply::HubSettings(public_settings(updated)))
    })
    .await
}

pub(super) async fn create_pairing_code(
    state: &AppState,
    link_id: &str,
) -> Result<Reply, ErrorPayload> {
    let current = state.settings.get().await;
    let mut lan_addrs = state.lan_addrs();
    let remote = mesh_transport::filter_remote_lan_addrs(lan_addrs.clone());
    // 没有局域网地址时保留同机入口，中继不通也能在本机配对。异机仍可按节点发现或走中继。
    if !remote.is_empty() {
        lan_addrs = remote;
    }
    let (code, expires_at) = state
        .auth
        .create_pairing_code_as(
            Some(link_id),
            &current.name,
            &lan_addrs,
            current.relay_url.as_deref(),
        )
        .await?;
    Ok(Reply::PairingCode { code, expires_at })
}

pub(super) async fn redeem_pairing_code(
    state: &Arc<AppState>,
    peer: &str,
    code: String,
    link_name: String,
) -> Result<Reply, ErrorPayload> {
    let peer = peer.to_owned();
    run_detached(state, |s| async move {
        let (_link, token) = s.auth.redeem_pairing_code(&peer, &code, &link_name).await?;
        Ok(Reply::Paired { token })
    })
    .await
}

pub(super) async fn list_links(state: &AppState) -> Result<Reply, ErrorPayload> {
    Ok(Reply::Links {
        links: state
            .auth
            .list_links()
            .await?
            .into_iter()
            .filter(|link| link.last_seen_at > 0)
            .collect(),
    })
}

pub(super) async fn rename_current_link(
    state: &Arc<AppState>,
    link_id: &str,
    name: String,
) -> Result<Reply, ErrorPayload> {
    let link_id = link_id.to_owned();
    run_detached(state, |s| async move {
        let info = s.auth.rename_link(&link_id, &name).await?;
        notify_hub(&s, HubScope::Links).await;
        Ok(Reply::Link(info))
    })
    .await
}

pub(super) async fn revoke_link(
    state: &Arc<AppState>,
    link_id: &str,
    target: String,
) -> Result<Reply, ErrorPayload> {
    let target = validate_id(&target, "Link ID")?.to_owned();
    let link_id = link_id.to_owned();
    run_detached(state, |s| async move {
        if !s.auth.revoke_link(&link_id, &target).await? {
            return Err(ErrorPayload::new(ErrorCode::NotFound, target));
        }
        notify_hub(&s, HubScope::Links).await;
        Ok(Reply::Ok)
    })
    .await
}

pub(super) async fn list_providers(
    state: &AppState,
    force_refresh: bool,
) -> Result<Reply, ErrorPayload> {
    let providers = if force_refresh {
        let (list, changed) = state.providers.refresh_all().await;
        if changed {
            notify_hub(state, HubScope::Providers).await;
        }
        list
    } else {
        state.providers.probe_all().await
    };
    Ok(Reply::Providers { providers })
}

pub(super) async fn probe_provider_quotas(
    state: &AppState,
    provider: Option<ProviderKind>,
) -> Result<Reply, ErrorPayload> {
    let quotas = state
        .providers
        .probe_quotas(provider)
        .await
        .into_iter()
        .map(|(provider, snap)| ProviderQuota {
            provider,
            logged_in: snap.logged_in,
            plan_label: snap.plan_label,
            buckets: snap.buckets,
            checked_at: snap.checked_at,
            stale: snap.stale,
        })
        .collect();
    Ok(Reply::Quotas { quotas })
}

pub(super) async fn list_external_mcps(state: &AppState) -> Result<Reply, ErrorPayload> {
    Ok(Reply::ExternalMcps {
        servers: state.store.list_external_mcps().await?,
    })
}

pub(super) async fn save_external_mcp(
    state: &Arc<AppState>,
    link_id: &str,
    server: ExternalMcpServer,
    previous_name: Option<String>,
) -> Result<Reply, ErrorPayload> {
    let normalized = validate_and_normalize_mcp(server)?;
    let replacing = previous_name.filter(|name| *name != normalized.name);
    let link_id = link_id.to_owned();
    run_detached(state, |s| async move {
        let _guard = MCP_SAVE_LOCK.lock().await;
        // 写锁内复核调用方 Link 未被撤销，杜绝 `RevokeLink` 返回后在途写仍落盘。
        s.auth.link(&link_id).await?;
        let existing = s.store.list_external_mcps().await?;
        let replacing = replacing.as_deref();
        check_mcp_store_constraints(&existing, &normalized, replacing)?;
        s.store.save_external_mcp(&normalized, replacing).await?;
        drop(_guard);
        after_mcp_change(&s).await
    })
    .await
}

pub(super) async fn delete_external_mcp(
    state: &Arc<AppState>,
    link_id: &str,
    name: String,
) -> Result<Reply, ErrorPayload> {
    let trimmed = validate_id(&name, "外部 MCP 名称")?.to_owned();
    if trimmed.len() > 64 {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "外部 MCP 名称超过 64 字节上限",
        ));
    }
    let link_id = link_id.to_owned();
    run_detached(state, |s| async move {
        let _guard = MCP_SAVE_LOCK.lock().await;
        s.auth.link(&link_id).await?;
        if !s.store.delete_external_mcp(&trimmed).await? {
            return Err(ErrorPayload::new(
                ErrorCode::NotFound,
                format!("外部 MCP 不存在: {trimmed}"),
            ));
        }
        drop(_guard);
        after_mcp_change(&s).await
    })
    .await
}

pub(super) async fn read_server_log(
    state: &AppState,
    tail_lines: Option<u32>,
) -> Result<Reply, ErrorPayload> {
    let dir = PathBuf::from(&state.meta.data_dir);
    let lines = tail_lines.unwrap_or(400);
    let (path, content, truncated, size_bytes) =
        tokio::task::spawn_blocking(move || crate::logging::read_server_log_tail(&dir, lines))
            .await
            .map_err(|err| {
                tracing::error!("读取服务日志任务异常中断: {err}");
                ErrorPayload::new(ErrorCode::Storage, "读取服务日志失败")
            })?
            .map_err(|err| ErrorPayload::new(ErrorCode::Storage, err))?;
    Ok(Reply::ServerLog {
        path,
        content,
        truncated,
        size_bytes,
    })
}

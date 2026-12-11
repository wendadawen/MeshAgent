//! 暴露给前端的原生指令（与 `clients/ui/src/bridge/interface.ts` 字段严格对齐）。
//!
//! 所有指令失败时一律返回 `ErrorPayload`（错误码 + 原始说明），文案由前端按错误码编写。

use std::sync::Arc;

use mesh_connector::{
    ConnectionState, ConnectionVia, FileHubStore, HubConfig, HubConnector, HubEntry,
    HubNetworkPatch, HubPool, HubStore, sync_hub_name,
};
use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply, ServerInfo};
use serde::Serialize;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_notification::NotificationExt;
use url::Url;

use crate::local_hub::{LocalHub, LocalHubStatus};

pub struct DesktopState {
    pub pool: Arc<HubPool>,
    pub hubs: Arc<FileHubStore>,
    pub local_hub: LocalHub,
}

type CommandResult<T> = Result<T, ErrorPayload>;

/// 推给前端的连接状态快照。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HubConnectionStateDto {
    Disconnected {
        reason: Option<ErrorPayload>,
    },
    Connecting,
    #[serde(rename_all = "camelCase")]
    Connected {
        server: ServerInfo,
        latest_seq: u64,
        latency_ms: Option<u64>,
        via: ConnectionVia,
    },
    Reconnecting {
        attempt: u32,
    },
}

impl From<ConnectionState> for HubConnectionStateDto {
    fn from(value: ConnectionState) -> Self {
        match value {
            ConnectionState::Disconnected { reason } => Self::Disconnected { reason },
            ConnectionState::Connecting => Self::Connecting,
            ConnectionState::Connected {
                server,
                latest_seq,
                latency_ms,
                via,
            } => Self::Connected {
                server,
                latest_seq,
                latency_ms,
                via,
            },
            ConnectionState::Reconnecting { attempt } => Self::Reconnecting { attempt },
        }
    }
}

#[tauri::command]
pub async fn mesh_list_hubs(state: State<'_, DesktopState>) -> CommandResult<Vec<HubEntry>> {
    let hubs = state.hubs.list()?;
    Ok(hubs.iter().map(HubEntry::from).collect())
}

/// 用配对码添加 Hub：换取凭证后保存，Link 名称默认取本机设备名。
#[tauri::command]
pub async fn mesh_pair_hub(
    state: State<'_, DesktopState>,
    code: String,
    device_name: Option<String>,
) -> CommandResult<HubEntry> {
    let link_name = device_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(crate::device::device_name);
    let hub = state.pool.pair(&code, &link_name).await?;
    state.hubs.save(&hub)?;
    Ok(HubEntry::from(&hub))
}

#[tauri::command]
pub async fn mesh_remove_hub(state: State<'_, DesktopState>, hub_id: String) -> CommandResult<()> {
    let _ = state.pool.disconnect(&hub_id).await;
    Ok(state.hubs.remove(&hub_id)?)
}

/// 更新本机保存的单个 Hub 的局域网优先 / 中继回退与中继地址配置。
#[tauri::command]
pub async fn mesh_update_hub_network(
    state: State<'_, DesktopState>,
    hub_id: String,
    patch: HubNetworkPatch,
) -> CommandResult<HubEntry> {
    let next_relay = match patch.relay_url.as_deref() {
        Some(raw) => {
            let clean = mesh_connector::sanitize_relay_url_for_pairing(raw);
            if clean.is_empty() {
                Some(None)
            } else {
                let valid = mesh_connector::validate_relay_url(&clean)
                    .map_err(|err| ErrorPayload::new(ErrorCode::InvalidInput, err.to_string()))?;
                Some(Some(valid))
            }
        }
        None => None,
    };
    let hub = state
        .hubs
        .mutate_hub(
            &hub_id,
            Box::new(move |hub: &mut HubConfig| {
                if let Some(lan_first) = patch.lan_first {
                    hub.lan_first = lan_first;
                }
                if let Some(use_relay) = patch.use_relay {
                    hub.use_relay = use_relay;
                }
                if let Some(relay_url) = next_relay {
                    hub.relay_url = relay_url;
                }
                true
            }),
        )?
        .ok_or(ErrorCode::HubNotFound)?;
    Ok(HubEntry::from(&hub))
}

#[tauri::command]
pub async fn mesh_connect(state: State<'_, DesktopState>, hub_id: String) -> CommandResult<()> {
    let hub = state
        .hubs
        .list()?
        .into_iter()
        .find(|hub| hub.hub_id == hub_id)
        .ok_or(ErrorCode::HubNotFound)?;
    Ok(state.pool.connect(hub).await?)
}

#[tauri::command]
pub async fn mesh_disconnect(state: State<'_, DesktopState>, hub_id: String) -> CommandResult<()> {
    Ok(state.pool.disconnect(&hub_id).await?)
}

#[tauri::command]
pub async fn mesh_hub_state(
    state: State<'_, DesktopState>,
    hub_id: String,
) -> CommandResult<HubConnectionStateDto> {
    Ok(state.pool.state(&hub_id).await.map_or(
        HubConnectionStateDto::Disconnected { reason: None },
        HubConnectionStateDto::from,
    ))
}

#[tauri::command]
pub async fn mesh_send_command(
    state: State<'_, DesktopState>,
    hub_id: String,
    command: Command,
) -> CommandResult<Reply> {
    let reply = state.pool.send_command(&hub_id, command).await?;
    if let Reply::HubSettings(ref settings) = reply
        && let Err(err) = sync_hub_name(state.hubs.as_ref(), &hub_id, &settings.name)
    {
        tracing::warn!(hub = %hub_id, "同步桌面端 Hub 设置名称失败: {err}");
    }
    Ok(reply)
}

#[tauri::command]
pub async fn mesh_local_hub_status(
    state: State<'_, DesktopState>,
) -> CommandResult<LocalHubStatus> {
    Ok(state.local_hub.status().await)
}

/// 以 MeshAgent 自己的身份弹系统通知（文字由界面编写）。失败只记日志，不打扰用户。
#[tauri::command]
pub fn mesh_notify(app: AppHandle, title: String, body: String) {
    if let Err(err) = app.notification().builder().title(title).body(body).show() {
        tracing::warn!("系统通知发送失败: {err}");
    }
}

/// 桌面端 WebView 常驻不冻结，由界面层按本地偏好直接调用 `mesh_notify`，此处保持统一契约为空操作。
#[tauri::command]
pub fn mesh_sync_notify_prefs(_done: bool, _failed: bool, _approval: bool) {}

#[tauri::command]
pub async fn mesh_start_local_hub(state: State<'_, DesktopState>) -> CommandResult<()> {
    state
        .local_hub
        .start()
        .await
        .map_err(|detail| ErrorPayload::new(ErrorCode::LocalHubStartFailed, detail))
}

/// 使用系统默认浏览器打开外部链接，通过标准 URL 解析严格限定有效主机名的 `http://` 与 `https://` 链接。
#[tauri::command]
pub fn mesh_open_external(url: String) -> CommandResult<()> {
    let clean = url.trim();
    if clean.chars().any(char::is_control) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "仅允许打开 http:// 或 https:// 外部链接",
        ));
    }
    let parsed = Url::parse(clean).map_err(|_| {
        ErrorPayload::new(
            ErrorCode::InvalidInput,
            "仅允许打开 http:// 或 https:// 外部链接",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none_or(|h| h.trim().is_empty())
    {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "仅允许打开 http:// 或 https:// 外部链接",
        ));
    }
    let safe_url = parsed.as_str();
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(safe_url);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        // 使用 rundll32 直接交给系统 URL 处理器，避免经由 cmd.exe 解析 `&`/`%` 引发截断或命令注入。
        let mut c = std::process::Command::new("rundll32.exe");
        c.args(["url.dll,FileProtocolHandler", safe_url]);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(safe_url);
        c
    };
    let mut child = cmd
        .spawn()
        .map_err(|err| ErrorPayload::new(ErrorCode::Unknown, format!("打开浏览器失败: {err}")))?;
    // 在独立线程回收短命子进程，避免长时间运行桌面端后累积 <defunct> 僵尸进程。
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// 在系统文件管理器中打开本机 Hub 数据目录或选中其中的日志文件（严格限制在同机 data_dir 内部，防止远端任意路径注入）。
#[tauri::command]
pub fn mesh_open_local_path(state: State<'_, DesktopState>, path: String) -> CommandResult<()> {
    let clean = path.trim();
    if clean.is_empty() || clean.chars().any(char::is_control) {
        return Err(ErrorPayload::new(ErrorCode::InvalidInput, "路径无效"));
    }
    let root = state
        .local_hub
        .data_dir()
        .map_err(|detail| ErrorPayload::new(ErrorCode::Workspace, detail))?;
    let canon_root = std::fs::canonicalize(&root).map_err(|err| {
        ErrorPayload::new(ErrorCode::Workspace, format!("无法定位数据目录: {err}"))
    })?;
    let canon_target = std::fs::canonicalize(clean)
        .map_err(|err| ErrorPayload::new(ErrorCode::NotFound, format!("目标路径不存在: {err}")))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(ErrorPayload::new(
            ErrorCode::Forbidden,
            "仅允许打开本机 Hub 数据目录及其内部文件",
        ));
    }
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        if canon_target.is_file() {
            c.arg("-R");
        }
        c.arg(&canon_target);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer.exe");
        let raw = canon_target.to_string_lossy();
        let display_path = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        if canon_target.is_file() {
            c.arg(format!("/select,{display_path}"));
        } else {
            c.arg(display_path);
        }
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        let dir = if canon_target.is_file() {
            canon_target.parent().unwrap_or(&canon_root)
        } else {
            &canon_target
        };
        c.arg(dir);
        c
    };
    let mut child = cmd.spawn().map_err(|err| {
        ErrorPayload::new(ErrorCode::Unknown, format!("打开系统文件管理器失败: {err}"))
    })?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

const MAX_SAVE_FILE_BYTES: usize = 25 * 1024 * 1024;

fn sanitize_download_name(raw: &str) -> String {
    let base = raw
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    let cleaned: String = base
        .chars()
        .filter(|ch| {
            !ch.is_control() && !matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let trimmed = cleaned.trim_start_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        return "download".to_owned();
    }
    if trimmed.chars().count() <= 120 {
        return trimmed.to_owned();
    }
    if let Some(dot) = trimmed.rfind('.')
        && dot > 0
        && dot < trimmed.len() - 1
    {
        let ext: String = trimmed[dot..].chars().take(16).collect();
        let stem_max = 120usize.saturating_sub(ext.chars().count()).max(1);
        let stem: String = trimmed[..dot].chars().take(stem_max).collect();
        return format!("{stem}{ext}");
    }
    trimmed.chars().take(120).collect()
}

fn pick_unique_download_path(dir: &std::path::Path, file_name: &str) -> std::path::PathBuf {
    let direct = dir.join(file_name);
    if !direct.exists() {
        return direct;
    }
    let (stem, ext) = match file_name.rfind('.') {
        Some(dot) if dot > 0 => (&file_name[..dot], &file_name[dot..]),
        _ => (file_name, ""),
    };
    for idx in 1..=999 {
        let candidate = dir.join(format!("{stem} ({idx}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    dir.join(format!("{stem}_{ts}{ext}"))
}

/// 将文件直接保存到系统「下载」目录（解决 macOS WKWebView 忽略 blob `<a download>` 的问题）。
#[tauri::command]
pub async fn mesh_save_file(
    app: AppHandle,
    file_name: String,
    base64: String,
) -> CommandResult<String> {
    use base64::Engine as _;
    let clean_b64: String = base64.chars().filter(|c| !c.is_whitespace()).collect();
    if clean_b64.len() > (MAX_SAVE_FILE_BYTES / 3 + 2) * 4 {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "文件超过 25 MB 下载上限",
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(clean_b64.as_bytes())
        .map_err(|err| {
            ErrorPayload::new(ErrorCode::InvalidInput, format!("文件内容解码失败: {err}"))
        })?;
    if bytes.len() > MAX_SAVE_FILE_BYTES {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "文件超过 25 MB 下载上限",
        ));
    }
    let downloads_dir = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir().map(|h| h.join("Downloads")))
        .map_err(|err| {
            ErrorPayload::new(ErrorCode::Unknown, format!("无法定位系统下载目录: {err}"))
        })?;
    tokio::fs::create_dir_all(&downloads_dir)
        .await
        .map_err(|err| ErrorPayload::new(ErrorCode::Unknown, format!("创建下载目录失败: {err}")))?;
    let safe_name = sanitize_download_name(&file_name);
    let target = pick_unique_download_path(&downloads_dir, &safe_name);
    tokio::fs::write(&target, &bytes)
        .await
        .map_err(|err| ErrorPayload::new(ErrorCode::Unknown, format!("写入下载文件失败: {err}")))?;
    let saved_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&safe_name)
        .to_owned();
    Ok(saved_name)
}

#[cfg(test)]
mod tests {
    use super::{pick_unique_download_path, sanitize_download_name};

    #[test]
    fn sanitize_download_name_strips_traversal_and_invalid_chars() {
        assert_eq!(sanitize_download_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_download_name("..hidden.txt"), "hidden.txt");
        assert_eq!(sanitize_download_name("a:b*c?d.md"), "abcd.md");
        assert_eq!(sanitize_download_name("   "), "download");
    }

    #[test]
    fn pick_unique_download_path_avoids_overwrite() -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("mesh-dl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let first = pick_unique_download_path(&dir, "report.pdf");
        assert_eq!(first, dir.join("report.pdf"));
        std::fs::write(&first, b"1").map_err(|e| e.to_string())?;
        let second = pick_unique_download_path(&dir, "report.pdf");
        assert_eq!(second, dir.join("report (1).pdf"));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}

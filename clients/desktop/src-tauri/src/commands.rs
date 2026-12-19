//! 桌面端暴露给前端的原生指令（与 `clients/ui/src/bridge/interface.ts` 字段严格对齐）。
//!
//! 通用 Hub 操作直接委托给 `mesh_connector::HubClient`，此处仅保留桌面专属命令（本地 Hub、系统通知与外部打开）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_connector::{
    ConnectionState, HtmlPreviewHandle, HtmlPreviewStore, HubClient, HubEntry, HubNetworkPatch,
};
use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply};
use tauri::State;
use url::Url;

use crate::local_hub::{LocalHub, LocalHubStatus};
use crate::notify::{DesktopNotifier, NotificationRelay, NotifyTarget};

pub struct DesktopState {
    pub client: HubClient,
    pub local_hub: LocalHub,
    pub notify: Arc<NotificationRelay>,
    pub notifier: Arc<DesktopNotifier>,
}

type CommandResult<T> = Result<T, ErrorPayload>;

/// 规范化根目录与可选目标路径，并严格校验根目录为目录且目标位于根目录内部（防符号链接与 `..` 越界）。
pub(crate) fn canonicalize_within(
    root: &Path,
    target: Option<&Path>,
    root_err_code: ErrorCode,
    root_err_prefix: &str,
    target_err_code: ErrorCode,
    forbidden_msg: &'static str,
) -> CommandResult<(PathBuf, PathBuf)> {
    let canon_root = std::fs::canonicalize(root)
        .map_err(|err| ErrorPayload::new(root_err_code, format!("{root_err_prefix}: {err}")))?;
    if !canon_root.is_dir() {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "目标根目录不是目录",
        ));
    }
    let Some(target) = target else {
        return Ok((canon_root.clone(), canon_root));
    };
    let canon_target = std::fs::canonicalize(target)
        .map_err(|err| ErrorPayload::new(target_err_code, format!("目标路径不存在: {err}")))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(ErrorPayload::new(ErrorCode::Forbidden, forbidden_msg));
    }
    Ok((canon_root, canon_target))
}

/// 剥离 Windows `std::fs::canonicalize` 返回的 verbatim 前缀（先将 `\\?\UNC\` 还原为 `\\`，再剥离 `\\?\`）。
#[cfg(any(windows, test))]
fn strip_windows_verbatim_str(raw: &str) -> String {
    if let Some(rest) = raw
        .get(..8)
        .filter(|prefix| prefix.eq_ignore_ascii_case(r"\\?\UNC\"))
        .and_then(|_| raw.get(8..))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    }
}

#[cfg(windows)]
pub(crate) fn strip_windows_verbatim(path: &Path) -> PathBuf {
    PathBuf::from(strip_windows_verbatim_str(&path.to_string_lossy()))
}

#[cfg(any(target_os = "macos", test))]
fn should_reveal_in_finder(target: &Path, is_file: bool) -> bool {
    is_file
        || target
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
}

fn invalid_external_url() -> ErrorPayload {
    ErrorPayload::new(
        ErrorCode::InvalidInput,
        "仅允许打开 http:// 或 https:// 外部链接",
    )
}

pub(crate) fn spawn_detached(
    mut cmd: tokio::process::Command,
    err_code: ErrorCode,
    err_prefix: &str,
) -> CommandResult<()> {
    let mut child = cmd
        .spawn()
        .map_err(|err| ErrorPayload::new(err_code, format!("{err_prefix}: {err}")))?;
    // 异步回收短命系统打开器子进程，避免长时间运行累积 <defunct> 僵尸进程，也不阻塞主线程。
    tauri::async_runtime::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

#[tauri::command]
pub async fn mesh_list_hubs(state: State<'_, DesktopState>) -> CommandResult<Vec<HubEntry>> {
    state.client.list_hubs().await
}

/// 用配对码添加 Hub：换取凭证后保存，Link 名称默认取本机设备名。
#[tauri::command]
pub async fn mesh_pair_hub(
    state: State<'_, DesktopState>,
    code: String,
    device_name: Option<String>,
) -> CommandResult<HubEntry> {
    state
        .client
        .pair_hub(&code, device_name.as_deref(), crate::device::device_name)
        .await
}

#[tauri::command]
pub async fn mesh_remove_hub(state: State<'_, DesktopState>, hub_id: String) -> CommandResult<()> {
    state.notify.clear_hub(&hub_id);
    state.notifier.clear_hub(&hub_id);
    let result = state.client.remove_hub(&hub_id).await;
    // 断连与凭证删除之间仍可能收到尾事件；落盘后再清理一次。
    state.notify.clear_hub(&hub_id);
    state.notifier.clear_hub(&hub_id);
    result
}

/// 更新本机保存的单个 Hub 的连接方式与中继地址配置。
#[tauri::command]
pub async fn mesh_update_hub_network(
    state: State<'_, DesktopState>,
    hub_id: String,
    patch: HubNetworkPatch,
) -> CommandResult<HubEntry> {
    state.client.update_hub_network(&hub_id, patch).await
}

#[tauri::command]
pub async fn mesh_connect(state: State<'_, DesktopState>, hub_id: String) -> CommandResult<()> {
    state.client.connect(&hub_id).await
}

#[tauri::command]
pub async fn mesh_disconnect(state: State<'_, DesktopState>, hub_id: String) -> CommandResult<()> {
    state.client.disconnect(&hub_id).await
}

#[tauri::command]
pub async fn mesh_hub_state(
    state: State<'_, DesktopState>,
    hub_id: String,
) -> CommandResult<ConnectionState> {
    Ok(state.client.hub_state(&hub_id).await)
}

#[tauri::command]
pub async fn mesh_send_command(
    state: State<'_, DesktopState>,
    hub_id: String,
    command: Command,
) -> CommandResult<Reply> {
    state.client.send_command(&hub_id, command).await
}

#[tauri::command]
pub async fn mesh_local_hub_status(
    state: State<'_, DesktopState>,
) -> CommandResult<LocalHubStatus> {
    Ok(state.local_hub.status().await)
}

/// 以 MeshAgent 自己的身份弹系统通知（文字由界面编写；可选携带纯定位 ID 目标，无目标或非法时降级为普通通知）。
#[tauri::command]
pub fn mesh_notify(
    state: State<'_, DesktopState>,
    title: String,
    body: String,
    target: Option<NotifyTarget>,
) {
    state.notifier.show(title, body, target);
}

/// 显式取走启动或主窗口重建期间暂存的单条通知点击定位目标，并标记前端就绪。
#[tauri::command]
pub fn mesh_take_pending_notification(state: State<'_, DesktopState>) -> Option<NotifyTarget> {
    state.notify.take_pending()
}

#[tauri::command]
pub async fn mesh_start_local_hub(state: State<'_, DesktopState>) -> CommandResult<()> {
    state
        .local_hub
        .start()
        .await
        .map_err(|detail| ErrorPayload::new(ErrorCode::LocalHubStartFailed, detail))
}

/// 使用系统默认浏览器打开外部链接，通过标准 URL 解析严格限定无内嵌凭据、有效主机名的 `http://` 与 `https://` 链接。
#[tauri::command]
pub async fn mesh_open_external(url: String) -> CommandResult<()> {
    let clean = url.trim();
    if clean.chars().any(char::is_control) {
        return Err(invalid_external_url());
    }
    let parsed = Url::parse(clean).map_err(|_| invalid_external_url())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.host_str().is_none_or(|h| h.trim().is_empty())
    {
        return Err(invalid_external_url());
    }
    let safe_url = parsed.as_str();
    #[cfg(target_os = "macos")]
    let cmd = {
        let mut c = tokio::process::Command::new("open");
        c.arg(safe_url);
        c
    };
    #[cfg(target_os = "windows")]
    let cmd = {
        // 使用 rundll32 直接交给系统 URL 处理器，避免经由 cmd.exe 解析 `&`/`%` 引发截断或命令注入。
        let mut c = tokio::process::Command::new("rundll32.exe");
        c.args(["url.dll,FileProtocolHandler", safe_url]);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = {
        let mut c = tokio::process::Command::new("xdg-open");
        c.arg(safe_url);
        c
    };
    spawn_detached(cmd, ErrorCode::Unknown, "打开浏览器失败")
}

/// 在系统文件管理器中打开本机 Hub 数据目录或选中其中的日志文件（严格限制在同机 data_dir 内部，防止远端任意路径注入）。
#[tauri::command]
pub async fn mesh_open_local_path(
    state: State<'_, DesktopState>,
    path: String,
) -> CommandResult<()> {
    let clean = path.trim().to_owned();
    if clean.is_empty() || clean.chars().any(char::is_control) {
        return Err(ErrorPayload::new(ErrorCode::InvalidInput, "路径无效"));
    }
    let root = state
        .local_hub
        .data_dir()
        .map_err(|detail| ErrorPayload::new(ErrorCode::Workspace, detail))?;
    let (canon_root, canon_target, is_file) = tokio::task::spawn_blocking(move || {
        let (canon_root, canon_target) = canonicalize_within(
            &root,
            Some(Path::new(&clean)),
            ErrorCode::Workspace,
            "无法定位数据目录",
            ErrorCode::NotFound,
            "仅允许打开本机 Hub 数据目录及其内部文件",
        )?;
        let is_file = canon_target.is_file();
        CommandResult::Ok((canon_root, canon_target, is_file))
    })
    .await
    .map_err(|err| ErrorPayload::new(ErrorCode::Workspace, format!("路径校验任务异常: {err}")))??;

    #[cfg(target_os = "macos")]
    let cmd = {
        let _ = canon_root;
        let mut c = tokio::process::Command::new("open");
        if should_reveal_in_finder(&canon_target, is_file) {
            c.arg("-R");
        }
        c.arg(&canon_target);
        c
    };
    #[cfg(target_os = "windows")]
    let cmd = {
        let _ = canon_root;
        let mut c = tokio::process::Command::new("explorer.exe");
        let display_path = strip_windows_verbatim(&canon_target);
        if is_file {
            c.arg(format!("/select,{}", display_path.to_string_lossy()));
        } else {
            c.arg(display_path);
        }
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = {
        let mut c = tokio::process::Command::new("xdg-open");
        let dir = if is_file {
            canon_target.parent().unwrap_or(&canon_root)
        } else {
            &canon_target
        };
        c.arg(dir);
        c
    };
    spawn_detached(cmd, ErrorCode::Unknown, "打开系统文件管理器失败")
}

/// 登记本地 HTML 预览文档并返回隔离协议 URL（与主窗口严格 CSP 解耦，允许单文件 HTML 内联脚本）。
#[tauri::command]
pub fn mesh_register_html_preview(
    state: State<'_, Arc<HtmlPreviewStore>>,
    html: String,
) -> CommandResult<HtmlPreviewHandle> {
    state
        .register(html)
        .map_err(|detail| ErrorPayload::new(ErrorCode::InvalidInput, detail))
}

/// 注销不再使用的本地 HTML 预览文档，释放内存。
#[tauri::command]
pub fn mesh_revoke_html_preview(state: State<'_, Arc<HtmlPreviewStore>>, id: String) {
    state.revoke(&id);
}

#[cfg(test)]
mod tests {
    use super::{should_reveal_in_finder, strip_windows_verbatim_str};
    use std::path::Path;

    #[test]
    fn macos_open_reveals_files_and_app_bundles() {
        assert!(should_reveal_in_finder(Path::new("/tmp/a.log"), true));
        assert!(should_reveal_in_finder(Path::new("/tmp/Evil.app"), false));
        assert!(should_reveal_in_finder(Path::new("/tmp/Evil.APP"), false));
        assert!(!should_reveal_in_finder(Path::new("/tmp/logs"), false));
    }

    #[test]
    fn strips_windows_verbatim_and_unc_prefixes() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\server\share\dir\file.rs"),
            r"\\server\share\dir\file.rs"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\unc\server\share\dir"),
            r"\\server\share\dir"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Users\dev\project"),
            r"C:\Users\dev\project"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\server\share\dir"),
            r"\\server\share\dir"
        );
        assert_eq!(strip_windows_verbatim_str(r"C:\work\app"), r"C:\work\app");
        assert_eq!(strip_windows_verbatim_str("/tmp/a/b"), "/tmp/a/b");
        assert_eq!(strip_windows_verbatim_str("\\\\?\\\u{4e2d}"), "\u{4e2d}");
    }
}

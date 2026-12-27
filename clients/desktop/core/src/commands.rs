//! 桌面核心状态与本地系统指令：外链安全校验、本机数据目录定位、设备名解析与安全路径规范化。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_connector::{FileHubStore, HtmlPreviewStore, HubClient, build_http_preview_response};
use mesh_protocol::{ErrorCode, ErrorPayload};
use serde::Serialize;
use tokio::sync::mpsc;
use url::Url;

use crate::file_saves::FileSaves;
use crate::local_hub::{LocalHub, LocalHubStatus};
use crate::notify::{DesktopNotifier, NotificationRelay, NotifyTarget};
use crate::updater::UpdaterManager;

/// 桌面核心向 Electron 宿主推送的结构化事件（单行 NDJSON）。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HostEvent {
    Bridge {
        payload: serde_json::Value,
    },
    NotifyShow {
        id: String,
        title: String,
        body: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<NotifyTarget>,
    },
    NotifyDismiss {
        ids: Vec<String>,
    },
    AppRelaunch {
        app_path: String,
    },
}

/// 宿主事件发送器（线程安全、非阻塞投递到 stdout 写任务）。
#[derive(Clone)]
pub struct HostEventSink {
    tx: mpsc::UnboundedSender<HostEvent>,
}

impl HostEventSink {
    pub fn new(tx: mpsc::UnboundedSender<HostEvent>) -> Self {
        Self { tx }
    }

    pub fn send(&self, event: HostEvent) {
        let _ = self.tx.send(event);
    }

    pub fn emit_bridge<T: Serialize>(&self, payload: T) {
        if let Ok(value) = serde_json::to_value(payload) {
            self.send(HostEvent::Bridge { payload: value });
        }
    }
}

/// 桌面核心运行时路径与元数据配置（由 Electron 主进程通过环境变量注入）。
#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub app_version: String,
    pub app_data_dir: PathBuf,
    pub app_cache_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub app_bundle_path: Option<PathBuf>,
}

pub struct DesktopState {
    pub config: CoreConfig,
    pub client: HubClient,
    pub hubs: Arc<FileHubStore>,
    pub local_hub: Arc<LocalHub>,
    pub notify: Arc<NotificationRelay>,
    pub notifier: Arc<DesktopNotifier>,
    pub html_preview: Arc<HtmlPreviewStore>,
    pub file_saves: FileSaves,
    pub updater: Arc<UpdaterManager>,
    pub sink: HostEventSink,
}

pub type CommandResult<T> = Result<T, ErrorPayload>;

/// 本机设备名：作为 Link 配对时的默认名称（macOS 取「关于本机」里的电脑名）。
pub fn device_name() -> String {
    computer_name()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "MeshAgent Link".to_owned())
}

#[cfg(target_os = "macos")]
fn computer_name() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
fn computer_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn computer_name() -> Option<String> {
    std::fs::read_to_string("/etc/hostname").ok()
}

/// 判断是否为 Unicode BiDi 控制或不可见格式字符（防止文件名伪装与 URL 视觉欺骗）。
pub(crate) fn is_bidi_or_invisible_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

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
    let resolved_target = if target.is_relative() {
        canon_root.join(target)
    } else {
        target.to_path_buf()
    };
    let canon_target = std::fs::canonicalize(&resolved_target)
        .map_err(|err| ErrorPayload::new(target_err_code, format!("目标路径不存在: {err}")))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(ErrorPayload::new(ErrorCode::Forbidden, forbidden_msg));
    }
    Ok((canon_root, canon_target))
}

/// 剥离 Windows `std::fs::canonicalize` 或设备路径前缀。
pub(crate) fn strip_windows_verbatim_str(raw: &str) -> String {
    for prefix in [r"\\?\UNC\", "//?/UNC/"] {
        if raw
            .get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
            && let Some(rest) = raw.get(prefix.len()..)
        {
            return format!(r"\\{rest}");
        }
    }
    for prefix in [r"\\?\", "//?/", r"\\.\", "//./"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            return rest.to_owned();
        }
    }
    raw.to_owned()
}

#[cfg(windows)]
pub(crate) fn strip_windows_verbatim(path: &Path) -> PathBuf {
    PathBuf::from(strip_windows_verbatim_str(&path.to_string_lossy()))
}

#[cfg(any(target_os = "macos", test))]
const MACOS_REVEAL_BUNDLE_EXTS: &[&str] = &[
    "app",
    "pkg",
    "mpkg",
    "workflow",
    "scptd",
    "action",
    "prefpane",
    "saver",
    "appex",
    "plugin",
    "bundle",
    "xpc",
    "kext",
    "qlgenerator",
    "mdimporter",
];

#[cfg(any(target_os = "macos", test))]
fn should_reveal_in_finder(target: &Path, is_file: bool) -> bool {
    is_file
        || target
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                MACOS_REVEAL_BUNDLE_EXTS
                    .iter()
                    .any(|b| ext.eq_ignore_ascii_case(b))
            })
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
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

pub async fn mesh_local_hub_status(state: &DesktopState) -> CommandResult<LocalHubStatus> {
    Ok(state.local_hub.status().await)
}

pub async fn mesh_start_local_hub(state: &DesktopState) -> CommandResult<()> {
    state
        .local_hub
        .start()
        .await
        .map_err(|detail| ErrorPayload::new(ErrorCode::LocalHubStartFailed, detail))
}

/// 读取同机 Hub 发现文件中的 `node_id`（仅在同机 Hub 已就绪时返回），供 Electron 自动注册内置浏览器。
pub async fn mesh_local_hub_node_id(state: &DesktopState) -> CommandResult<Option<String>> {
    let status = state.local_hub.status().await;
    if !status.running {
        return Ok(None);
    }
    let Ok(dir) = state.local_hub.data_dir() else {
        return Ok(None);
    };
    #[derive(serde::Deserialize)]
    struct DiscoveryNode {
        node_id: String,
    }
    let node_id = tokio::fs::read(dir.join("server.json"))
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<DiscoveryNode>(&bytes).ok())
        .map(|d| d.node_id)
        .filter(|id| !id.trim().is_empty());
    Ok(node_id)
}

/// 校验外部链接：仅允许无内嵌凭据、无裸 `@`、无控制/BiDi 格式字符且主机名有效的 `http://`/`https://`。
pub(crate) fn validate_external_url(raw: &str) -> CommandResult<Url> {
    let clean = raw.trim();
    if clean
        .chars()
        .any(|ch| ch.is_control() || is_bidi_or_invisible_format(ch))
    {
        return Err(invalid_external_url());
    }
    if let Some((_, rest)) = clean.split_once("://") {
        let authority_end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
        if rest[..authority_end].contains('@') {
            return Err(invalid_external_url());
        }
    }
    let parsed = Url::parse(clean).map_err(|_| invalid_external_url())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.host_str().is_none_or(|h| h.trim().is_empty())
    {
        return Err(invalid_external_url());
    }
    Ok(parsed)
}

pub async fn mesh_open_external(url: String) -> CommandResult<()> {
    let parsed = validate_external_url(&url)?;
    let safe_url = parsed.as_str();
    #[cfg(target_os = "macos")]
    let cmd = {
        let mut c = tokio::process::Command::new("/usr/bin/open");
        c.arg(safe_url);
        c
    };
    #[cfg(windows)]
    let cmd = {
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

pub async fn mesh_open_local_path(state: &DesktopState, path: String) -> CommandResult<()> {
    if path.is_empty()
        || path.chars().all(char::is_whitespace)
        || path.chars().any(char::is_control)
    {
        return Err(ErrorPayload::new(ErrorCode::InvalidInput, "路径无效"));
    }
    let root = state
        .local_hub
        .data_dir()
        .map_err(|detail| ErrorPayload::new(ErrorCode::Workspace, detail))?;
    let (canon_root, canon_target, is_file) = tokio::task::spawn_blocking(move || {
        let (canon_root, canon_target) = canonicalize_within(
            &root,
            Some(Path::new(&path)),
            ErrorCode::Workspace,
            "无法定位数据目录",
            ErrorCode::PathNotFound,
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
        let mut c = tokio::process::Command::new("/usr/bin/open");
        if should_reveal_in_finder(&canon_target, is_file) {
            c.arg("-R");
        }
        c.arg(&canon_target);
        c
    };
    #[cfg(windows)]
    let cmd = {
        let _ = canon_root;
        let mut c = tokio::process::Command::new("explorer.exe");
        let display_path = strip_windows_verbatim(&canon_target);
        if is_file {
            c.arg("/select,").arg(&display_path);
        } else {
            c.arg(&display_path);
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

/// 响应 Electron `meshpreview://` 协议处理器查询，复用 `mesh-connector` 单一真源 CSP 与桥接脚本。
#[derive(Serialize)]
pub struct PreviewResponseDto {
    pub status: u16,
    pub content_type: String,
    pub csp: Option<String>,
    pub cache_control: Option<String>,
    pub x_content_type_options: Option<String>,
    pub body_base64: String,
}

pub fn mesh_fetch_html_preview(
    state: &DesktopState,
    method: &str,
    path: &str,
) -> PreviewResponseDto {
    use base64::Engine as _;
    let res = build_http_preview_response(&state.html_preview, method, path);
    PreviewResponseDto {
        status: res.status,
        content_type: res.content_type.to_owned(),
        csp: res.csp.map(str::to_owned),
        cache_control: res.cache_control.map(str::to_owned),
        x_content_type_options: res.x_content_type_options.map(str::to_owned),
        body_base64: base64::engine::general_purpose::STANDARD.encode(res.body),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        canonicalize_within, should_reveal_in_finder, strip_windows_verbatim_str,
        validate_external_url,
    };
    use mesh_protocol::ErrorCode;
    use std::path::Path;

    #[test]
    fn macos_open_reveals_files_and_executable_bundles() {
        assert!(should_reveal_in_finder(Path::new("/tmp/a.log"), true));
        for ext in [
            "app", "APP", "pkg", "mpkg", "workflow", "scptd", "action", "prefPane", "saver",
            "appex", "plugin", "bundle",
        ] {
            let p = format!("/tmp/Evil.{ext}");
            assert!(should_reveal_in_finder(Path::new(&p), false), "{p}");
        }
        assert!(!should_reveal_in_finder(Path::new("/tmp/logs"), false));
    }

    #[test]
    fn strips_windows_verbatim_and_device_prefixes() {
        for (raw, expected) in [
            (
                r"\\?\UNC\server\share\dir\file.rs",
                r"\\server\share\dir\file.rs",
            ),
            (r"\\?\C:\Users\dev\project", r"C:\Users\dev\project"),
            ("/tmp/a/b", "/tmp/a/b"),
        ] {
            assert_eq!(strip_windows_verbatim_str(raw), expected, "raw={raw}");
        }
    }

    #[test]
    fn validate_external_url_blocks_bidi_and_bare_at() {
        assert!(validate_external_url("https://example.com/docs").is_ok());
        assert!(validate_external_url("http://127.0.0.1:8080/a").is_ok());
        assert!(validate_external_url("https://example.com/\u{202e}fdp.exe").is_err());
        assert!(validate_external_url("https://@example.com/").is_err());
        assert!(validate_external_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn canonicalize_within_resolves_relative_target_against_root() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let spaced = dir.path().join("foo ");
        std::fs::write(&spaced, b"ok")?;
        let (canon_root, canon_target) = canonicalize_within(
            dir.path(),
            Some(Path::new("foo ")),
            ErrorCode::Workspace,
            "root",
            ErrorCode::PathNotFound,
            "forbidden",
        )
        .map_err(|err| std::io::Error::other(err.detail))?;
        assert_eq!(canon_target, canon_root.join("foo "));
        Ok(())
    }
}

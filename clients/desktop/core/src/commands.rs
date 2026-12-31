//! 桌面核心状态与本地系统指令：外链安全校验、本机数据目录定位、设备名解析与安全路径规范化。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_connector::{FileHubStore, HtmlPreviewStore, HubClient, build_http_preview_response};
use mesh_protocol::{ErrorCode, ErrorPayload};
use serde::Serialize;
use tokio::sync::{mpsc, watch};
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
    UiReload {
        ui_dist_dir: String,
    },
}

/// 宿主事件发送器（线程安全、非阻塞投递到 stdout 写任务，满载触发关闭自愈防控制事件静默丢失）。
#[derive(Clone)]
pub struct HostEventSink {
    tx: mpsc::Sender<HostEvent>,
    closed_tx: watch::Sender<bool>,
}

impl HostEventSink {
    pub fn bounded(tx: mpsc::Sender<HostEvent>, closed_tx: watch::Sender<bool>) -> Self {
        Self { tx, closed_tx }
    }

    pub fn send(&self, event: HostEvent) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(event)
            && !*self.closed_tx.borrow()
        {
            tracing::warn!("宿主事件有界通道已满，触发关闭自愈防控制事件静默丢失");
            let _ = self.closed_tx.send(true);
        }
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
    /// 窗口生命周期（重置 / 就绪认领 / 预览增删）同步代际锁，严禁跨 `.await` 持有。
    pub window_guard: std::sync::Mutex<u64>,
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
        .stdin(std::process::Stdio::null())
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

/// 判断是否为 Windows UNC、非磁盘设备命名空间或双斜杠网络路径（放行本机 `\\?\C:\...` 与 POSIX `///...`）。
pub(crate) fn is_windows_unc_or_device_path(raw: &str) -> bool {
    let s = raw.trim_start();
    let bytes = s.as_bytes();
    // POSIX 规范中三个及以上前导 `/` 等价于根目录 `/`。
    if bytes.starts_with(b"///") {
        return false;
    }
    if let Some(rest) = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix("//?/")) {
        return !is_windows_drive_path(rest);
    }
    matches!(
        bytes.get(..2),
        Some([b'\\', b'\\'] | [b'/', b'/'] | [b'\\', b'/'] | [b'/', b'\\'])
    )
}

fn is_windows_drive_path(raw: &str) -> bool {
    let b = raw.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

fn strip_verbatim_disk_prefix(raw: &str) -> &str {
    for prefix in [r"\\?\", "//?/"] {
        if let Some(rest) = raw.strip_prefix(prefix)
            && is_windows_drive_path(rest)
        {
            return rest;
        }
    }
    raw
}

fn normalize_lexical_segments(
    raw: &str,
    case_insensitive: bool,
) -> (Option<String>, Vec<String>, bool) {
    let stripped = strip_verbatim_disk_prefix(raw);
    let (root_prefix, rest) = if is_windows_drive_path(stripped) {
        (Some(stripped[..2].to_ascii_lowercase()), &stripped[3..])
    } else if stripped.starts_with('/') {
        (Some("/".to_owned()), stripped.trim_start_matches('/'))
    } else {
        (None, stripped)
    };
    let mut segs: Vec<String> = Vec::new();
    for part in rest.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." if segs.pop().is_none() => return (root_prefix, segs, true),
            ".." => {}
            other => segs.push(if case_insensitive {
                other.to_lowercase()
            } else {
                other.to_owned()
            }),
        }
    }
    (root_prefix, segs, false)
}

fn normalized_abs_within(root: &str, target: &str, case_insensitive: bool) -> bool {
    let (rr, rsegs, resc) = normalize_lexical_segments(root, case_insensitive);
    let (tr, tsegs, tesc) = normalize_lexical_segments(target, case_insensitive);
    if resc || tesc || rr.is_none() || rr != tr {
        return false;
    }
    tsegs.len() >= rsegs.len() && tsegs[..rsegs.len()] == rsegs[..]
}

fn is_windows_drive_relative(raw: &str) -> bool {
    let b = raw.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && !matches!(b.get(2), Some(b'\\' | b'/'))
}

pub(crate) fn escapes_root_lexically(root: &Path, canon_root: &Path, target: &Path) -> bool {
    let raw_target = target.to_string_lossy();
    let trimmed = raw_target.trim_start();
    let stripped = strip_verbatim_disk_prefix(trimmed);
    if is_windows_unc_or_device_path(trimmed)
        || is_windows_drive_relative(trimmed)
        || stripped.starts_with('\\')
    {
        return true;
    }
    let ci = cfg!(windows);
    if target.is_absolute() || is_windows_drive_path(stripped) || stripped.starts_with('/') {
        let raw_root = root.to_string_lossy();
        let raw_canon = canon_root.to_string_lossy();
        return !normalized_abs_within(raw_canon.trim_start(), stripped, ci)
            && !normalized_abs_within(raw_root.trim_start(), stripped, ci);
    }
    normalize_lexical_segments(trimmed, ci).2
}

/// 规范化根目录与可选目标路径，并严格校验根目录为目录且目标位于根目录内部（前置拦截 UNC/设备与词法越界）。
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
    if escapes_root_lexically(root, &canon_root, target) {
        return Err(ErrorPayload::new(ErrorCode::Forbidden, forbidden_msg));
    }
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

fn can_strip_verbatim_tail(tail: &str) -> bool {
    if tail.encode_utf16().count() >= 260 {
        return false;
    }
    tail.split(['\\', '/'])
        .filter(|seg| !seg.is_empty())
        .all(|seg| seg == "." || seg == ".." || (!seg.ends_with(' ') && !seg.ends_with('.')))
}

/// 剥离 Windows `std::fs::canonicalize` 或设备路径前缀；
/// 若剥离后长度达到 `MAX_PATH(260)` 或包含尾随空格/点号段，则保留 `\\?\` 语义不剥离。
pub(crate) fn strip_windows_verbatim_str(raw: &str) -> String {
    let unc = [r"\\?\UNC\", "//?/UNC/"].into_iter().find_map(|p| {
        let head = raw.get(..p.len())?;
        head.eq_ignore_ascii_case(p)
            .then(|| format!(r"\\{}", &raw[p.len()..]))
    });
    let cand = unc.or_else(|| {
        [r"\\?\", "//?/", r"\\.\", "//./"]
            .into_iter()
            .find_map(|p| raw.strip_prefix(p).map(str::to_owned))
    });
    match cand {
        Some(c) if can_strip_verbatim_tail(&c) => c,
        _ => raw.to_owned(),
    }
}

#[cfg(any(windows, test))]
fn format_windows_explorer_arg(raw_path: &str, is_file: bool) -> Option<String> {
    let display = strip_windows_verbatim_str(raw_path);
    if display.is_empty() || display.contains('"') || display.chars().any(char::is_control) {
        return None;
    }
    if is_file {
        return Some(format!("/select,\"{display}\""));
    }
    // 防止根盘符（如 C:\）尾部反斜杠转义闭合双引号。
    let trailing_bs = display.bytes().rev().take_while(|&b| b == b'\\').count();
    Some(format!("\"{display}{}\"", "\\".repeat(trailing_bs)))
}

#[cfg(any(windows, test))]
fn windows_system_binary_path(system_root: Option<&str>, relative: &str) -> String {
    let valid_root = system_root
        .map(str::trim)
        .filter(|s| is_windows_drive_path(s) && !s.chars().any(char::is_control))
        .unwrap_or(r"C:\Windows")
        .trim_end_matches(['\\', '/']);
    let rel = relative.trim_start_matches(['\\', '/']);
    format!(r"{valid_root}\{rel}")
}

#[cfg(windows)]
pub(crate) fn strip_windows_verbatim(path: &Path) -> PathBuf {
    PathBuf::from(strip_windows_verbatim_str(&path.to_string_lossy()))
}

#[cfg(any(target_os = "macos", test))]
const MACOS_REVEAL_BUNDLE_EXTS: &str = "app pkg mpkg workflow scptd action prefpane saver appex plugin bundle xpc kext qlgenerator mdimporter";

#[cfg(any(target_os = "macos", test))]
fn should_reveal_in_finder(target: &Path, is_file: bool) -> bool {
    is_file
        || target
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                MACOS_REVEAL_BUNDLE_EXTS
                    .split(' ')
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
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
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
        let exe = windows_system_binary_path(
            std::env::var("SystemRoot").ok().as_deref(),
            r"System32\rundll32.exe",
        );
        let mut c = tokio::process::Command::new(exe);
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
        use std::os::windows::process::CommandExt;
        let _ = canon_root;
        let exe =
            windows_system_binary_path(std::env::var("SystemRoot").ok().as_deref(), "explorer.exe");
        let mut c = tokio::process::Command::new(exe);
        let display_path = strip_windows_verbatim(&canon_target);
        let arg = format_windows_explorer_arg(&display_path.to_string_lossy(), is_file)
            .ok_or_else(|| ErrorPayload::new(ErrorCode::InvalidInput, "目标路径包含非法字符"))?;
        c.raw_arg(arg);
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
#[path = "commands_tests.rs"]
mod tests;

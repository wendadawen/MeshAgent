//! 同机 Hub 登录自启管理（仅支持可靠的 macOS `.app` 安装场景）。
//!
//! 仅在用户从本机界面显式开启或关闭时读写用户自己的 LaunchAgent plist：
//! - 默认关闭；构造对象、打开 Link、读取状态均不写配置、不建目录、不拉起进程；
//! - `KeepAlive = false`，不提供重启保活，经协议停止 Hub 后保持停止；
//! - 严禁覆盖或删除同名非本应用条目（含符号链接、目录与外部 plist）。

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use mesh_protocol::{ErrorCode, ErrorPayload};
use tempfile::NamedTempFile;

use super::{LocalHubOptions, proc};

/// MeshAgent 本机 Hub 的 macOS LaunchAgent 标识与文件名。
pub const LAUNCH_AGENT_LABEL: &str = "dev.meshagent.hub";
pub const LAUNCH_AGENT_FILE: &str = "dev.meshagent.hub.plist";
const APP_BUNDLE_ID: &str = "dev.meshagent.desktop";
const MANAGED_MARKER: &str = "<!-- Managed by MeshAgent (dev.meshagent.desktop) -->";

/// 本机登录自启状态快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AutoStartState {
    pub supported: bool,
    pub enabled: bool,
}

/// 本机登录自启操作错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoStartError {
    Unsupported(String),
    Conflict(String),
    Storage(String),
}

impl From<AutoStartError> for ErrorPayload {
    fn from(err: AutoStartError) -> Self {
        match err {
            AutoStartError::Unsupported(detail) => {
                ErrorPayload::new(ErrorCode::Unsupported, detail)
            }
            AutoStartError::Conflict(detail) => ErrorPayload::new(ErrorCode::Forbidden, detail),
            AutoStartError::Storage(detail) => ErrorPayload::new(ErrorCode::Storage, detail),
        }
    }
}

/// 解析出的受控配置目标（全部为已校验的本机路径）。
#[derive(Debug, Clone)]
struct AutoStartTarget {
    server_bin: PathBuf,
    data_dir: PathBuf,
    agents_dir: PathBuf,
}

impl AutoStartTarget {
    fn plist_path(&self) -> PathBuf {
        self.agents_dir.join(LAUNCH_AGENT_FILE)
    }
}

/// 现有同名条目的归属判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExistingEntry {
    Missing,
    Managed { enabled: bool, content: String },
    Foreign,
}

/// 只读探测当前登录自启支持状态与启用状态，绝不写磁盘或启动服务。
pub(super) fn probe(options: &LocalHubOptions, data_dir: &Path) -> AutoStartState {
    let Ok(target) = resolve_target(options, data_dir) else {
        return AutoStartState {
            supported: false,
            enabled: false,
        };
    };
    let enabled = matches!(
        inspect_existing(&target.plist_path()),
        Ok(ExistingEntry::Managed { enabled: true, .. })
    );
    AutoStartState {
        supported: true,
        enabled,
    }
}

/// 按用户显式操作开启或关闭登录自启，仅操作本应用的 plist 文件，绝不拉起或停止 Hub 进程。
pub(super) fn apply(
    options: &LocalHubOptions,
    data_dir: &Path,
    enabled: bool,
) -> Result<(), AutoStartError> {
    let target = resolve_target(options, data_dir)?;
    apply_target(&target, enabled)
}

fn apply_target(target: &AutoStartTarget, enabled: bool) -> Result<(), AutoStartError> {
    let plist_path = target.plist_path();
    let existing = inspect_existing(&plist_path)?;
    if !enabled {
        return match existing {
            ExistingEntry::Missing => Ok(()),
            ExistingEntry::Managed { .. } => std::fs::remove_file(&plist_path)
                .map_err(|err| AutoStartError::Storage(format!("无法移除登录自启配置: {err}"))),
            ExistingEntry::Foreign => Err(AutoStartError::Conflict(
                "已存在非 MeshAgent 管理的同名登录项，已拒绝删除".into(),
            )),
        };
    }

    let desired = render_plist(&target.server_bin, &target.data_dir)?;
    match existing {
        ExistingEntry::Foreign => Err(AutoStartError::Conflict(
            "已存在非 MeshAgent 管理的同名登录项，已拒绝覆盖".into(),
        )),
        ExistingEntry::Managed { content, .. } if content == desired => Ok(()),
        ExistingEntry::Missing => {
            write_plist_atomic(&target.agents_dir, &plist_path, &desired, true)
        }
        ExistingEntry::Managed { .. } => {
            write_plist_atomic(&target.agents_dir, &plist_path, &desired, false)
        }
    }
}

fn resolve_target(
    options: &LocalHubOptions,
    data_dir: &Path,
) -> Result<AutoStartTarget, AutoStartError> {
    if !cfg!(target_os = "macos") {
        return Err(AutoStartError::Unsupported(
            "当前平台暂不支持本机 Hub 登录自启".into(),
        ));
    }
    validate_safe_path(data_dir, "数据目录")?;

    let server_bin = match &options.server_bin {
        Some(custom) => custom.clone(),
        None => proc::beside_current_exe().ok_or_else(|| {
            AutoStartError::Unsupported("未找到与应用同包安装的 mesh-server".into())
        })?,
    };
    validate_reliable_mac_install(&server_bin)?;

    // 测试显式注入 server_bin 时必须同时注入受控 launch_agents_dir，避免误触真实用户登录项。
    let agents_dir = match (&options.launch_agents_dir, &options.server_bin) {
        (Some(custom), _) => custom.clone(),
        (None, Some(_)) => {
            return Err(AutoStartError::Unsupported(
                "未配置受控 LaunchAgents 目录，拒绝访问默认系统目录".into(),
            ));
        }
        (None, None) => default_launch_agents_dir()?,
    };
    validate_safe_path(&agents_dir, "LaunchAgents 目录")?;

    Ok(AutoStartTarget {
        server_bin,
        data_dir: data_dir.to_path_buf(),
        agents_dir,
    })
}

fn default_launch_agents_dir() -> Result<PathBuf, AutoStartError> {
    let home = std::env::var_os("HOME")
        .filter(|val| !val.is_empty())
        .ok_or_else(|| {
            AutoStartError::Unsupported("未找到 HOME，无法定位 LaunchAgents 目录".into())
        })?;
    Ok(PathBuf::from(home).join("Library").join("LaunchAgents"))
}

fn validate_safe_path(path: &Path, label: &str) -> Result<(), AutoStartError> {
    if !path.is_absolute() {
        return Err(AutoStartError::Unsupported(format!(
            "{label}必须是绝对路径"
        )));
    }
    let Some(text) = path.to_str() else {
        return Err(AutoStartError::Unsupported(format!(
            "{label}包含非 UTF-8 路径"
        )));
    };
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(AutoStartError::Unsupported(format!(
            "{label}包含非法控制字符"
        )));
    }
    Ok(())
}

/// 校验是否为可靠的 macOS `.app` 安装路径：
/// - 必须是 `*.app/Contents/MacOS/mesh-server` 且同包存在 `Contents/Info.plist`；
/// - 必须是存在且可执行的文件；
/// - 不得位于 `/Volumes`（挂载镜像）、`AppTranslocation`（临时隔离路径）或 `.Trash`（废纸篓）。
fn validate_reliable_mac_install(server_bin: &Path) -> Result<(), AutoStartError> {
    validate_safe_path(server_bin, "mesh-server 路径")?;
    if is_unreliable_install_path(server_bin) {
        return Err(AutoStartError::Unsupported(
            "应用位于临时挂载或隔离路径，请先安装到本地应用目录后再开启登录自启".into(),
        ));
    }

    let is_server_name =
        server_bin.file_name().and_then(|name| name.to_str()) == Some("mesh-server");
    let macos_dir = server_bin.parent();
    let contents_dir = macos_dir.and_then(Path::parent);
    let app_bundle = contents_dir.and_then(Path::parent);
    let in_app_bundle = is_server_name
        && macos_dir.and_then(Path::file_name).and_then(|n| n.to_str()) == Some("MacOS")
        && contents_dir
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            == Some("Contents")
        && app_bundle
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.len() > ".app".len() && name.ends_with(".app"));
    if !in_app_bundle {
        return Err(AutoStartError::Unsupported(
            "仅支持已打包的 macOS 应用（.app）配置登录自启".into(),
        ));
    }

    let Some(contents_dir) = contents_dir else {
        return Err(AutoStartError::Unsupported("无法定位应用包目录".into()));
    };
    if !contents_dir.join("Info.plist").is_file() {
        return Err(AutoStartError::Unsupported(
            "应用包缺少 Info.plist，无法确认可靠安装".into(),
        ));
    }

    let meta = std::fs::metadata(server_bin)
        .map_err(|_| AutoStartError::Unsupported("未找到内嵌 mesh-server 可执行文件".into()))?;
    if !meta.is_file() || !is_executable(&meta) {
        return Err(AutoStartError::Unsupported(
            "内嵌 mesh-server 不可执行".into(),
        ));
    }

    if let Ok(canon) = std::fs::canonicalize(server_bin)
        && is_unreliable_install_path(&canon)
    {
        return Err(AutoStartError::Unsupported(
            "应用实际指向临时挂载或隔离路径，无法开启登录自启".into(),
        ));
    }
    Ok(())
}

fn is_unreliable_install_path(path: &Path) -> bool {
    let mut comps = path.components();
    let first_normal = match comps.next() {
        Some(Component::RootDir) => comps.next(),
        other => other,
    };
    if let Some(Component::Normal(seg)) = first_normal
        && seg == "Volumes"
    {
        return true;
    }
    path.components().any(|comp| {
        matches!(
            comp,
            Component::Normal(seg) if seg == "AppTranslocation" || seg == ".Trash"
        )
    })
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    (meta.permissions().mode() & 0o111) != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    true
}

fn inspect_existing(plist_path: &Path) -> Result<ExistingEntry, AutoStartError> {
    let meta = match std::fs::symlink_metadata(plist_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExistingEntry::Missing);
        }
        Err(err) => {
            return Err(AutoStartError::Storage(format!(
                "无法读取登录自启配置状态: {err}"
            )));
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Ok(ExistingEntry::Foreign);
    }
    let Ok(content) = std::fs::read_to_string(plist_path) else {
        return Ok(ExistingEntry::Foreign);
    };
    match classify_managed_plist(&content) {
        Some(enabled) => Ok(ExistingEntry::Managed { enabled, content }),
        None => Ok(ExistingEntry::Foreign),
    }
}

fn write_plist_atomic(
    agents_dir: &Path,
    plist_path: &Path,
    content: &str,
    noclobber: bool,
) -> Result<(), AutoStartError> {
    std::fs::create_dir_all(agents_dir)
        .map_err(|err| AutoStartError::Storage(format!("无法创建 LaunchAgents 目录: {err}")))?;
    let mut temp = NamedTempFile::new_in(agents_dir)
        .map_err(|err| AutoStartError::Storage(format!("无法创建临时登录项文件: {err}")))?;
    temp.write_all(content.as_bytes())
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| AutoStartError::Storage(format!("写入登录自启配置失败: {err}")))?;
    if noclobber {
        temp.persist_noclobber(plist_path).map_err(|err| {
            if err.error.kind() == std::io::ErrorKind::AlreadyExists {
                AutoStartError::Conflict("已存在同名登录项，已拒绝覆盖".into())
            } else {
                AutoStartError::Storage(format!("保存登录自启配置失败: {}", err.error))
            }
        })?;
    } else {
        temp.persist(plist_path).map_err(|err| {
            AutoStartError::Storage(format!("更新登录自启配置失败: {}", err.error))
        })?;
    }
    Ok(())
}

fn render_plist(server_bin: &Path, data_dir: &Path) -> Result<String, AutoStartError> {
    let bin = server_bin
        .to_str()
        .ok_or_else(|| AutoStartError::Unsupported("mesh-server 路径不是有效 UTF-8".into()))?;
    let home = data_dir
        .to_str()
        .ok_or_else(|| AutoStartError::Unsupported("数据目录路径不是有效 UTF-8".into()))?;
    Ok(format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n",
            "{marker}\n",
            "<dict>\n",
            "  <key>Label</key>\n",
            "  <string>{label}</string>\n",
            "  <key>AssociatedBundleIdentifiers</key>\n",
            "  <array>\n",
            "    <string>{bundle_id}</string>\n",
            "  </array>\n",
            "  <key>ProgramArguments</key>\n",
            "  <array>\n",
            "    <string>{bin}</string>\n",
            "  </array>\n",
            "  <key>EnvironmentVariables</key>\n",
            "  <dict>\n",
            "    <key>MESHAGENT_HOME</key>\n",
            "    <string>{home}</string>\n",
            "  </dict>\n",
            "  <key>RunAtLoad</key>\n",
            "  <true/>\n",
            "  <key>KeepAlive</key>\n",
            "  <false/>\n",
            "  <key>ProcessType</key>\n",
            "  <string>Background</string>\n",
            "</dict>\n",
            "</plist>\n",
        ),
        marker = MANAGED_MARKER,
        label = LAUNCH_AGENT_LABEL,
        bundle_id = APP_BUNDLE_ID,
        bin = xml_escape(bin),
        home = xml_escape(home),
    ))
}

fn classify_managed_plist(raw: &str) -> Option<bool> {
    if !raw.contains(MANAGED_MARKER) {
        return None;
    }
    if extract_key_string(raw, "Label").as_deref() != Some(LAUNCH_AGENT_LABEL) {
        return None;
    }
    let bundles = extract_key_array_strings(raw, "AssociatedBundleIdentifiers")?;
    if bundles.len() != 1 || bundles.first().map(String::as_str) != Some(APP_BUNDLE_ID) {
        return None;
    }
    let args = extract_key_array_strings(raw, "ProgramArguments")?;
    let program = args.first()?;
    if args.len() != 1 || !program.ends_with("/mesh-server") {
        return None;
    }
    if extract_key_bool(raw, "KeepAlive") != Some(false) {
        return None;
    }
    extract_key_bool(raw, "RunAtLoad")
}

fn after_key<'a>(xml: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("<key>{key}</key>");
    let (_, rest) = xml.split_once(&needle)?;
    Some(rest.trim_start())
}

fn extract_key_string(xml: &str, key: &str) -> Option<String> {
    let rest = after_key(xml, key)?;
    let inner = rest.strip_prefix("<string>")?;
    let (value, _) = inner.split_once("</string>")?;
    xml_unescape(value)
}

fn extract_key_bool(xml: &str, key: &str) -> Option<bool> {
    let rest = after_key(xml, key)?;
    if rest.starts_with("<true/>") {
        Some(true)
    } else if rest.starts_with("<false/>") {
        Some(false)
    } else {
        None
    }
}

fn extract_key_array_strings(xml: &str, key: &str) -> Option<Vec<String>> {
    let rest = after_key(xml, key)?;
    let array_body = rest.strip_prefix("<array>")?;
    let (mut body, _) = array_body.split_once("</array>")?;
    let mut items = Vec::new();
    while let Some(trimmed) = {
        body = body.trim_start();
        (!body.is_empty()).then_some(body)
    } {
        let inner = trimmed.strip_prefix("<string>")?;
        let (value, next) = inner.split_once("</string>")?;
        items.push(xml_unescape(value)?);
        body = next;
    }
    Some(items)
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_unescape(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((before, after)) = rest.split_once('&') {
        out.push_str(before);
        let (entity, tail) = after.split_once(';')?;
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => return None,
        }
        rest = tail;
    }
    out.push_str(rest);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_escapes_spaces_and_special_chars_without_keep_alive() -> Result<(), AutoStartError> {
        let bin = Path::new("/Users/a b/My Apps/Mesh & Agent's.app/Contents/MacOS/mesh-server");
        let data = Path::new("/Users/a b/Mesh Data/<home> & \"test\"");
        let xml = render_plist(bin, data)?;
        assert!(xml.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(xml.contains("<key>KeepAlive</key>\n  <false/>"));
        assert!(xml.contains("&amp;"));
        assert!(xml.contains("&apos;"));
        assert!(xml.contains("&lt;home&gt;"));
        assert_eq!(classify_managed_plist(&xml), Some(true));
        let args = extract_key_array_strings(&xml, "ProgramArguments");
        assert_eq!(args, Some(vec![bin.to_string_lossy().to_string()]));
        assert_eq!(
            extract_key_string(&xml, "MESHAGENT_HOME").as_deref(),
            Some(data.to_string_lossy().as_ref())
        );
        Ok(())
    }

    #[test]
    fn rejects_foreign_or_keep_alive_plists() -> Result<(), AutoStartError> {
        let foreign = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>Label</key><string>dev.meshagent.hub</string>
  <key>ProgramArguments</key><array><string>/usr/local/bin/other</string></array>
  <key>RunAtLoad</key><true/>
</dict></plist>"#;
        assert_eq!(classify_managed_plist(foreign), None);

        let managed = render_plist(
            Path::new("/Applications/MeshAgent.app/Contents/MacOS/mesh-server"),
            Path::new("/Users/test/.meshagent"),
        )?;
        let with_keep_alive = managed.replace(
            "<key>KeepAlive</key>\n  <false/>",
            "<key>KeepAlive</key>\n  <true/>",
        );
        assert_eq!(classify_managed_plist(&with_keep_alive), None);
        Ok(())
    }

    #[test]
    fn flags_unreliable_mac_install_locations() {
        assert!(is_unreliable_install_path(Path::new(
            "/Volumes/MeshAgent/MeshAgent.app/Contents/MacOS/mesh-server"
        )));
        assert!(is_unreliable_install_path(Path::new(
            "/private/var/folders/aa/bb/X/AppTranslocation/1234/d/MeshAgent.app/Contents/MacOS/mesh-server"
        )));
        assert!(is_unreliable_install_path(Path::new(
            "/Users/me/.Trash/MeshAgent.app/Contents/MacOS/mesh-server"
        )));
        assert!(!is_unreliable_install_path(Path::new(
            "/Applications/MeshAgent.app/Contents/MacOS/mesh-server"
        )));
        assert!(!is_unreliable_install_path(Path::new(
            "/Users/me/My Apps/Mesh Agent.app/Contents/MacOS/mesh-server"
        )));
    }
}

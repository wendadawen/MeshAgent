//! 同机 Hub 登录自启管理（仅支持可靠的 macOS `.app` 安装场景）。
//!
//! 仅在用户显式开关时读写本应用 LaunchAgent plist；通过“与当前安装确定性生成的完整内容逐字节一致”
//! 判定所有权，不解析任意外部 plist，不覆盖或删除任何非精确匹配条目（含外部项、目录、符号链接或应用移动后的旧条目）。

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use mesh_protocol::{ErrorCode, ErrorPayload};
use tempfile::NamedTempFile;

use super::{LocalHubOptions, proc};

/// MeshAgent 本机 Hub 的 macOS LaunchAgent 标识与文件名。
pub const LAUNCH_AGENT_LABEL: &str = "dev.meshagent.hub";
pub const LAUNCH_AGENT_FILE: &str = "dev.meshagent.hub.plist";
const APP_BUNDLE_ID: &str = "dev.meshagent.desktop";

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingEntry {
    Missing,
    ExactMatch,
    Conflict,
}

/// 只读探测支持状态与启用状态，绝不写磁盘或拉起进程。
pub(super) fn probe(options: &LocalHubOptions, data_dir: &Path) -> AutoStartState {
    let Ok(target) = resolve_target(options, data_dir) else {
        return AutoStartState {
            supported: false,
            enabled: false,
        };
    };
    let Ok(expected) = render_plist(&target.server_bin, &target.data_dir) else {
        return AutoStartState {
            supported: false,
            enabled: false,
        };
    };
    let enabled = matches!(
        inspect_existing(&target.plist_path(), expected.as_bytes()),
        Ok(ExistingEntry::ExactMatch)
    );
    AutoStartState {
        supported: true,
        enabled,
    }
}

/// 按用户显式操作开启或关闭登录自启，不启动或停止 Hub 进程。
pub(super) fn apply(
    options: &LocalHubOptions,
    data_dir: &Path,
    enabled: bool,
) -> Result<(), AutoStartError> {
    let target = resolve_target(options, data_dir)?;
    let expected = render_plist(&target.server_bin, &target.data_dir)?;
    let plist_path = target.plist_path();
    match (enabled, inspect_existing(&plist_path, expected.as_bytes())?) {
        (false, ExistingEntry::Missing) | (true, ExistingEntry::ExactMatch) => Ok(()),
        (true, ExistingEntry::Missing) => {
            write_plist_noclobber(&target.agents_dir, &plist_path, expected.as_bytes())
        }
        (false, ExistingEntry::ExactMatch) => match std::fs::remove_file(&plist_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(AutoStartError::Storage(format!(
                "无法移除登录自启配置: {err}"
            ))),
        },
        (true, ExistingEntry::Conflict) => Err(AutoStartError::Conflict(
            "同名登录项已存在且与当前应用安装不一致（可能属其他程序或应用已移动），请先手动处理"
                .into(),
        )),
        (false, ExistingEntry::Conflict) => Err(AutoStartError::Conflict(
            "同名登录项与当前应用安装不一致（可能属其他程序或应用已移动），已拒绝删除，请手动处理"
                .into(),
        )),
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
    // 注入 server_bin 时必须同时注入受控目录，防止测试回落访问真实用户登录项。
    let agents_dir = match (&options.launch_agents_dir, &options.server_bin) {
        (Some(custom), _) => custom.clone(),
        (None, Some(_)) => {
            return Err(AutoStartError::Unsupported(
                "未配置受控 LaunchAgents 目录，拒绝访问默认系统目录".into(),
            ));
        }
        (None, None) => {
            let home = std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    AutoStartError::Unsupported("未找到 HOME，无法定位 LaunchAgents 目录".into())
                })?;
            PathBuf::from(home).join("Library").join("LaunchAgents")
        }
    };
    validate_safe_path(&agents_dir, "LaunchAgents 目录")?;
    Ok(AutoStartTarget {
        server_bin,
        data_dir: data_dir.to_path_buf(),
        agents_dir,
    })
}

fn validate_safe_path(path: &Path, label: &str) -> Result<(), AutoStartError> {
    let Some(text) = path.to_str() else {
        return Err(AutoStartError::Unsupported(format!(
            "{label}包含非 UTF-8 路径"
        )));
    };
    if !path.is_absolute() || text.is_empty() || text.chars().any(char::is_control) {
        return Err(AutoStartError::Unsupported(format!("{label}路径无效")));
    }
    Ok(())
}

fn validate_reliable_mac_install(server_bin: &Path) -> Result<(), AutoStartError> {
    validate_safe_path(server_bin, "mesh-server 路径")?;
    if is_unreliable_install_path(server_bin) {
        return Err(AutoStartError::Unsupported(
            "应用位于临时挂载或隔离路径，请先安装到本地应用目录".into(),
        ));
    }
    let macos = server_bin.parent();
    let contents = macos.and_then(Path::parent);
    let app = contents.and_then(Path::parent);
    let in_bundle = server_bin.file_name().and_then(|n| n.to_str()) == Some("mesh-server")
        && macos.and_then(Path::file_name).and_then(|n| n.to_str()) == Some("MacOS")
        && contents.and_then(Path::file_name).and_then(|n| n.to_str()) == Some("Contents")
        && app
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.len() > ".app".len() && n.ends_with(".app"));
    if !in_bundle || !contents.is_some_and(|dir| dir.join("Info.plist").is_file()) {
        return Err(AutoStartError::Unsupported(
            "仅支持完整的 macOS .app 安装配置登录自启".into(),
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
            "应用实际指向临时挂载或隔离路径".into(),
        ));
    }
    Ok(())
}

fn is_unreliable_install_path(path: &Path) -> bool {
    let mut comps = path.components();
    let first = match comps.next() {
        Some(Component::RootDir) => comps.next(),
        other => other,
    };
    matches!(first, Some(Component::Normal(seg)) if seg == "Volumes")
        || path.components().any(
            |c| matches!(c, Component::Normal(seg) if seg == "AppTranslocation" || seg == ".Trash"),
        )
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

fn inspect_existing(plist_path: &Path, expected: &[u8]) -> Result<ExistingEntry, AutoStartError> {
    let meta = match std::fs::symlink_metadata(plist_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExistingEntry::Missing);
        }
        Err(err) => {
            return Err(AutoStartError::Storage(format!(
                "无法读取登录自启配置: {err}"
            )));
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Ok(ExistingEntry::Conflict);
    }
    match std::fs::read(plist_path) {
        Ok(bytes) if bytes == expected => Ok(ExistingEntry::ExactMatch),
        Ok(_) => Ok(ExistingEntry::Conflict),
        Err(err) => Err(AutoStartError::Storage(format!(
            "读取登录自启配置失败: {err}"
        ))),
    }
}

fn write_plist_noclobber(
    agents_dir: &Path,
    plist_path: &Path,
    content: &[u8],
) -> Result<(), AutoStartError> {
    std::fs::create_dir_all(agents_dir)
        .map_err(|err| AutoStartError::Storage(format!("无法创建 LaunchAgents 目录: {err}")))?;
    let mut temp = NamedTempFile::new_in(agents_dir)
        .map_err(|err| AutoStartError::Storage(format!("无法创建临时登录项文件: {err}")))?;
    temp.write_all(content)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| AutoStartError::Storage(format!("写入登录自启配置失败: {err}")))?;
    temp.persist_noclobber(plist_path).map_err(|err| {
        if err.error.kind() == std::io::ErrorKind::AlreadyExists {
            AutoStartError::Conflict("并发检测到同名登录项已存在，已拒绝覆盖".into())
        } else {
            AutoStartError::Storage(format!("保存登录自启配置失败: {}", err.error))
        }
    })?;
    Ok(())
}

fn render_plist(server_bin: &Path, data_dir: &Path) -> Result<String, AutoStartError> {
    let bin = server_bin
        .to_str()
        .ok_or_else(|| AutoStartError::Unsupported("mesh-server 路径无效".into()))?;
    let home = data_dir
        .to_str()
        .ok_or_else(|| AutoStartError::Unsupported("数据目录路径无效".into()))?;
    Ok(format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n",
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
        label = LAUNCH_AGENT_LABEL,
        bundle_id = APP_BUNDLE_ID,
        bin = xml_escape(bin),
        home = xml_escape(home),
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_deterministic_escaped_plist_without_keep_alive() -> Result<(), AutoStartError> {
        let bin = Path::new("/Users/a b/My Apps/Mesh & Agent's.app/Contents/MacOS/mesh-server");
        let data = Path::new("/Users/a b/Mesh Data/<home> & \"test\"");
        let xml = render_plist(bin, data)?;
        assert_eq!(xml, render_plist(bin, data)?);
        assert!(xml.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(xml.contains("<key>KeepAlive</key>\n  <false/>"));
        assert!(xml.contains("Mesh &amp; Agent&apos;s.app/Contents/MacOS/mesh-server"));
        assert!(xml.contains("&lt;home&gt; &amp; &quot;test&quot;"));
        Ok(())
    }

    #[test]
    fn flags_unreliable_locations_and_noclobber_blocks_race() -> Result<(), String> {
        assert!(is_unreliable_install_path(Path::new(
            "/Volumes/Mesh/MeshAgent.app/Contents/MacOS/mesh-server"
        )));
        assert!(is_unreliable_install_path(Path::new(
            "/private/var/folders/a/b/AppTranslocation/id/d/MeshAgent.app/Contents/MacOS/mesh-server"
        )));
        assert!(is_unreliable_install_path(Path::new(
            "/Users/me/.Trash/MeshAgent.app/Contents/MacOS/mesh-server"
        )));
        assert!(!is_unreliable_install_path(Path::new(
            "/Applications/MeshAgent.app/Contents/MacOS/mesh-server"
        )));

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let target = dir.path().join(LAUNCH_AGENT_FILE);
        std::fs::write(&target, b"raced").map_err(|e| e.to_string())?;
        let err = write_plist_noclobber(dir.path(), &target, b"new")
            .err()
            .ok_or("并发竞争文件应拒绝覆盖")?;
        assert!(matches!(err, AutoStartError::Conflict(_)));
        assert_eq!(std::fs::read(&target).map_err(|e| e.to_string())?, b"raced");
        Ok(())
    }
}

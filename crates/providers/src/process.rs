//! OS 子进程基础设施：可执行文件探测、运行期环境整理、短命令执行与常驻子进程拉起。

use mesh_execution::{agent_search_path, find_binary_in_path};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
#[cfg(any(unix, test))]
use std::time::SystemTime;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use crate::traits::ProviderError;

const CAPTURE_LIMIT: usize = 256 * 1024;
/// 工具输入/输出原文入库护栏（64K 字符）：完整保留 CLI 原文输出，仅兜底极端异常。
pub(crate) const TOOL_PAYLOAD_GUARD_CHARS: usize = 64 * 1024;

/// 需要清理的嵌套会话标记变量（避免子进程误判已处于嵌套 CLI 内）；账号、凭据与代理配置交由宿主机 CLI 自行管理。
const STRIPPED_ENV_KEYS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
];

/// 禁止受管 CLI 子进程在后台静默自更新或发出非必要遥测流量（避免拖慢首字）。
const QUIET_CLI_ENV: &[(&str, &str)] = &[
    ("DISABLE_AUTOUPDATER", "1"),
    ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("DO_NOT_TRACK", "1"),
];

/// 短命令执行输出。
pub(crate) struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

#[cfg(any(windows, test))]
const WINDOWS_EXEC_EXTS: &[&str] = &[".exe", ".cmd", ".bat", ".com"];

#[cfg(any(windows, test))]
fn is_windows_exec_ext(ext: &str) -> bool {
    let trimmed = ext.trim().trim_start_matches('.');
    WINDOWS_EXEC_EXTS
        .iter()
        .any(|allowed| trimmed.eq_ignore_ascii_case(&allowed[1..]))
}

#[cfg(any(windows, test))]
fn has_allowed_windows_exec_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(is_windows_exec_ext)
}

#[cfg(any(windows, test))]
fn windows_exec_extensions(pathext: Option<&str>) -> Vec<String> {
    let mut exts = Vec::new();
    if let Some(raw) = pathext {
        for item in raw.split(';').map(str::trim) {
            if item.starts_with('.')
                && is_windows_exec_ext(item)
                && !exts.iter().any(|e: &String| e.eq_ignore_ascii_case(item))
            {
                exts.push(item.to_ascii_lowercase());
            }
        }
    }
    for &fallback in WINDOWS_EXEC_EXTS {
        if !exts.iter().any(|e| e.eq_ignore_ascii_case(fallback)) {
            exts.push(fallback.to_owned());
        }
    }
    exts
}

#[cfg(any(windows, test))]
fn resolve_windows_candidate(
    candidate: &Path,
    extensions: &[String],
    mut is_file: impl FnMut(&Path) -> bool,
) -> Option<PathBuf> {
    // 显式携带合法可执行后缀时不再回落循环拼接双后缀（如 claude.exe.cmd）。
    if has_allowed_windows_exec_ext(candidate) {
        return is_file(candidate).then(|| candidate.to_path_buf());
    }
    for ext in extensions {
        let mut path = candidate.as_os_str().to_os_string();
        path.push(ext);
        let path = PathBuf::from(path);
        if is_file(&path) {
            return Some(path);
        }
    }
    None
}

fn find_in_agent_path(name: &str, search_path: &OsStr) -> Option<PathBuf> {
    #[cfg(not(windows))]
    {
        find_binary_in_path(name, search_path)
    }
    #[cfg(windows)]
    {
        if let Some(hit) = find_binary_in_path(name, search_path)
            && has_allowed_windows_exec_ext(&hit)
        {
            return Some(hit);
        }
        // Windows 下严格仅认 `.com/.exe/.bat/.cmd`，防止宿主机 PATHEXT 将 `.js`/`.vbs` 排在前面导致误选。
        let extensions = windows_exec_extensions(std::env::var("PATHEXT").ok().as_deref());
        let candidate = Path::new(name);
        let mut comps = candidate.components();
        let is_bare_name = matches!(
            (comps.next(), comps.next()),
            (Some(std::path::Component::Normal(_)), None)
        );
        if !is_bare_name {
            let absolute = std::path::absolute(candidate).ok()?;
            return resolve_windows_candidate(&absolute, &extensions, is_regular_file);
        }
        std::env::split_paths(search_path)
            .filter(|dir| !dir.as_os_str().is_empty())
            .find_map(|dir| {
                resolve_windows_candidate(&dir.join(name), &extensions, is_regular_file)
            })
    }
}

/// 按“显式环境变量覆盖（设置且非空时绝不静默回退 PATH）→ 扩展后的 `PATH`（以 `~/.local/bin` 居首）”顺序定位可执行文件。
pub(crate) fn find_binary(env_override: Option<&str>, candidates: &[&str]) -> Option<PathBuf> {
    let path_var = agent_search_path().unwrap_or_default();
    if let Some(raw) = env_override.and_then(std::env::var_os)
        && !raw.is_empty()
    {
        return match raw.to_str().map(str::trim) {
            Some(name) if !name.is_empty() => find_in_agent_path(name, &path_var),
            Some(_) => None,
            None => {
                let candidate = std::path::absolute(&raw).ok()?;
                #[cfg(windows)]
                {
                    let extensions =
                        windows_exec_extensions(std::env::var("PATHEXT").ok().as_deref());
                    resolve_windows_candidate(&candidate, &extensions, is_regular_file)
                }
                #[cfg(not(windows))]
                {
                    mesh_execution::is_executable(&candidate).then_some(candidate)
                }
            }
        };
    }
    if path_var.is_empty() {
        return None;
    }
    if let [only] = candidates {
        return find_in_agent_path(only, &path_var);
    }
    std::env::split_paths(&path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| {
            let single_dir = std::env::join_paths([dir]).ok()?;
            candidates
                .iter()
                .find_map(|name| find_in_agent_path(name, &single_dir))
        })
}

/// 清理嵌套标记变量，补充 `~/.local/bin` 到 `PATH`，注入静默开关与额外环境变量。
pub(crate) fn configure_command(cmd: &mut Command, extra_env: &[(String, String)]) {
    // 先注入外部变量（拦截含 NUL 或非法键名防 spawn EINVAL），再由宿主清理嵌套标记并强制静默开关。
    for (key, value) in extra_env {
        if key.is_empty() || key.contains(['\0', '=']) || value.contains('\0') {
            continue;
        }
        cmd.env(key, value);
    }
    for key in STRIPPED_ENV_KEYS {
        cmd.env_remove(key);
    }
    if let Some(path) = agent_search_path() {
        cmd.env("PATH", path);
    }
    for (key, value) in QUIET_CLI_ENV {
        cmd.env(key, value);
    }
}

/// 探测 CLI 版本号（跳过前置 Warning/诊断行，各 CLI 驱动共用）。
pub(crate) async fn probe_cli_version(bin: &Path, time_limit: Duration) -> Option<String> {
    match run_short(bin, &["--version"], time_limit).await {
        Ok(out) if out.success => extract_version_line(&out.stdout, 120)
            .or_else(|| extract_version_line(&out.stderr, 120)),
        _ => None,
    }
}

/// 短命令子进程取消回收护栏：外层超时或 Future 被提前 `drop` 时仍回收整棵子进程树。
struct ShortChildGuard {
    child: Option<Child>,
}

impl ShortChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn disarm(&mut self) {
        self.child = None;
    }

    async fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            mesh_execution::terminate(&mut child).await;
        }
    }
}

impl Drop for ShortChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                mesh_execution::terminate(&mut child).await;
            });
        } else {
            if let Some(pid) = child.id().filter(|p| *p > 1 && *p <= i32::MAX as u32) {
                mesh_execution::kill_process_group_now(pid);
            }
            let _ = child.start_kill();
        }
    }
}

/// 执行带超时的短命令（如 `--version` / `models` / `auth status`），独立进程组隔离；
/// 先读完 stdout/stderr EOF 再 `wait()`，确保孙进程滞留管道超时时 `child.id()` 仍有效并整树回收。
pub(crate) async fn run_short(
    bin: &Path,
    args: &[&str],
    time_limit: Duration,
) -> Result<CommandOutput, ProviderError> {
    let mut cmd = mesh_execution::agent_command(bin, Path::new("."));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_command(&mut cmd, &[]);
    let mut child = cmd
        .spawn()
        .map_err(|err| ProviderError::Process(format!("启动 {} 失败: {err}", bin.display())))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let mut guard = ShortChildGuard::new(child);

    let deadline = tokio::time::Instant::now() + time_limit;
    let wait_all = async {
        let (stdout, stderr) = tokio::try_join!(
            read_optional(stdout_pipe, CAPTURE_LIMIT),
            read_optional(stderr_pipe, CAPTURE_LIMIT),
        )?;
        let Some(child_ref) = guard.child.as_mut() else {
            return Err(std::io::Error::other("短命令子进程句柄丢失"));
        };
        let status = child_ref.wait().await?;
        Ok::<_, std::io::Error>((status, stdout, stderr))
    };
    let (status, stdout, stderr) = match tokio::time::timeout_at(deadline, wait_all).await {
        Ok(Ok(triple)) => {
            guard.disarm();
            triple
        }
        failure => {
            guard.terminate().await;
            let detail = match failure {
                Ok(Err(err)) => format!("等待 {} 失败: {err}", bin.display()),
                _ => format!("执行 {} 超时", bin.display()),
            };
            return Err(ProviderError::Process(detail));
        }
    };
    Ok(CommandOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// 启动带完整标准输入/输出/错误管道的常驻子进程（Unix 独立进程组，便于回收整棵孙进程树）。
pub(crate) fn spawn_piped(
    bin: &Path,
    args: &[String],
    cwd: &Path,
    extra_env: &[(String, String)],
) -> Result<Child, ProviderError> {
    let mut cmd = mesh_execution::agent_command(bin, cwd);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_command(&mut cmd, extra_env);
    cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound && cwd.is_dir() {
            ProviderError::Unavailable(format!("未找到可执行文件 {}: {err}", bin.display()))
        } else {
            ProviderError::Process(format!("启动 {} 失败: {err}", bin.display()))
        }
    })
}

/// 有界捕获异步字节流并在超限后继续排空到 sink，防止提前关闭管道向健康 CLI 触发 SIGPIPE。
async fn read_optional<R: AsyncRead + Unpin>(
    reader: Option<R>,
    limit: usize,
) -> std::io::Result<String> {
    let Some(mut reader) = reader else {
        return Ok(String::new());
    };
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let take = n.min(limit.saturating_sub(buf.len()));
        buf.extend_from_slice(&chunk[..take]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub(crate) fn utf8_path(path: &Path) -> Result<String, ProviderError> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| ProviderError::InvalidInput("工作目录包含非法 UTF-8 字符".into()))
}

/// 去除 ANSI 转义、BOM 与零宽字符。
pub(crate) fn strip_noise(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            skip_escape(&mut chars);
            continue;
        }
        if matches!(
            ch,
            '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{2060}'
        ) {
            continue;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = text.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        let Some(ch) = chars.next() else {
            return out;
        };
        out.push(ch);
    }
    if chars.next().is_some() {
        out.pop();
        out.push('…');
    }
    out
}

fn line_looks_like_version(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    if low.starts_with("warning:")
        || low.starts_with("warn:")
        || low.starts_with("notice:")
        || low.starts_with("info:")
    {
        return false;
    }
    crate::acp::map::parse_semver(line).is_some()
}

fn extract_version_line(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned = strip_noise(raw);
    let picked = cleaned
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && line_looks_like_version(line))
        .or_else(|| cleaned.lines().map(str::trim).find(|line| !line.is_empty()))?;
    let text = truncate_chars(picked, max_chars);
    if text.is_empty() { None } else { Some(text) }
}

#[cfg(windows)]
fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => {
            while let Some(&ch) = chars.peek() {
                if matches!(ch, '\n' | '\r' | '\u{1b}') {
                    break;
                }
                chars.next();
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    break;
                }
            }
        }
        Some(']') => {
            while let Some(&ch) = chars.peek() {
                if matches!(ch, '\n' | '\r') {
                    break;
                }
                chars.next();
                if ch == '\u{7}' {
                    break;
                }
                if ch == '\u{1b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        Some(_) | None => {}
    }
}

/// 仅当前用户可读（`0o600`）的临时文件句柄，随 `Drop` 自动清理，避免密钥经命令行 `argv` 暴露。
pub(crate) struct PrivateTempFile {
    path: PathBuf,
}

fn is_safe_temp_segment(seg: &str) -> bool {
    !seg.is_empty()
        && !seg.contains(['/', '\\', '\0'])
        && !seg.contains("..")
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

const STALE_TEMP_MIN_AGE: Duration = Duration::from_secs(60);

#[cfg(any(unix, test))]
/// 解析 `{prefix}-{pid}-{uuid}.{ext}` 中的属主 PID；严格拒绝不符合格式的任意文件名。
fn parse_private_temp_owner_pid(name: &str, prefix: &str, ext: &str) -> Option<u32> {
    let rest = name
        .strip_prefix(prefix)?
        .strip_prefix('-')?
        .strip_suffix(ext)?
        .strip_suffix('.')?;
    let (pid_str, uuid_str) = rest.split_once('-')?;
    if pid_str.is_empty()
        || !pid_str.bytes().all(|b| b.is_ascii_digit())
        || uuid::Uuid::parse_str(uuid_str).is_err()
    {
        return None;
    }
    pid_str.parse::<u32>().ok().filter(|&pid| pid > 1)
}

#[cfg(any(unix, test))]
fn is_stale_age(now: SystemTime, modified: SystemTime, min_age: Duration) -> bool {
    min_age.is_zero() || matches!(now.duration_since(modified), Ok(age) if age >= min_age)
}

impl PrivateTempFile {
    pub(crate) fn create(prefix: &str, ext: &str, contents: &str) -> Result<Self, ProviderError> {
        use std::io::Write;
        if !is_safe_temp_segment(prefix) || !is_safe_temp_segment(ext) {
            return Err(ProviderError::InvalidInput(
                "私有临时文件前缀或扩展名包含非法字符".into(),
            ));
        }
        let dir = std::env::temp_dir();
        Self::cleanup_stale_once(&dir, prefix, ext);
        let pid = std::process::id();
        let path = dir.join(format!("{prefix}-{pid}-{}.{ext}", uuid::Uuid::new_v4()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|err| ProviderError::Process(format!("创建私有临时配置文件失败: {err}")))?;
        if let Err(err) = file.write_all(contents.as_bytes()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(ProviderError::Process(format!(
                "写入私有临时配置文件失败: {err}"
            )));
        }
        Ok(Self { path })
    }

    fn cleanup_stale_once(dir: &Path, prefix: &str, ext: &str) {
        use std::{collections::HashSet, sync::Mutex, sync::OnceLock};
        static CLEANED: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
        let set = CLEANED.get_or_init(|| Mutex::new(HashSet::new()));
        let key = (prefix.to_owned(), ext.to_owned());
        if set.lock().unwrap_or_else(|e| e.into_inner()).insert(key) {
            let _ = Self::cleanup_stale(dir, prefix, ext, STALE_TEMP_MIN_AGE);
        }
    }

    /// 清理残留的 `{prefix}-{pid}-{uuid}.{ext}` 私有临时文件（非 Unix 保守跳过防误删在用文件）。
    #[cfg(not(unix))]
    pub(crate) fn cleanup_stale(_: &Path, _: &str, _: &str, _: Duration) -> usize {
        0
    }

    /// 清理残留的 `{prefix}-{pid}-{uuid}.{ext}` 私有临时文件。
    #[cfg(unix)]
    pub(crate) fn cleanup_stale(dir: &Path, prefix: &str, ext: &str, min_age: Duration) -> usize {
        use std::os::unix::fs::MetadataExt;
        if !is_safe_temp_segment(prefix) || !is_safe_temp_segment(ext) {
            return 0;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        let self_pid = std::process::id();
        let self_uid = mesh_execution::current_effective_uid();
        let now = std::time::SystemTime::now();
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(owner_pid) = name
                .to_str()
                .and_then(|s| parse_private_temp_owner_pid(s, prefix, ext))
            else {
                continue;
            };
            if owner_pid == self_pid || mesh_execution::is_process_alive(owner_pid) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() || self_uid.is_some_and(|uid| meta.uid() != uid) {
                continue;
            }
            if !min_age.is_zero()
                && !meta
                    .modified()
                    .is_ok_and(|modified| is_stale_age(now, modified, min_age))
            {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;

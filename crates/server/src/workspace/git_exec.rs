//! 隔离只读 Git 子进程执行层：清理宿主机覆写环境、禁用驱动与网络懒拉取、注入子模块安全守卫。

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::workspace::traits::WorkspaceError;

pub(super) const STDOUT_LIMIT: usize = 2 * 1024 * 1024;
pub(super) const STDERR_LIMIT: usize = 64 * 1024;

/// 需要清理的 Git 仓库、配置、协议与外部命令覆写环境变量，防止宿主机环境劫持 `-C <dir>` 目标仓库或绕过 `-c` 禁用项。
pub(super) const STRIPPED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_CONFIG",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_ALLOW_PROTOCOL",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_TRACE",
    "GIT_TRACE2",
    "GIT_TRACE2_EVENT",
    "GIT_TRACE2_PERF",
    "GIT_TRACE_PACKET",
    "GIT_TRACE_PERFORMANCE",
    "GIT_TRACE_SETUP",
    "GIT_TRACE_SHALLOW",
    "GIT_TRACE_CURL",
    "GIT_TRACE_FSMONITOR",
];

pub(super) fn is_git_config_kv_env(name: &str) -> bool {
    ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"]
        .iter()
        .any(|prefix| {
            name.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
}

pub(super) fn is_git_trace_env(name: &str) -> bool {
    const PREFIX: &str = "GIT_TRACE";
    name.get(..PREFIX.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX))
}

/// 只读隔离 Git 命令固定安全前缀：全面禁用外部驱动、子模块递归与任意协议网络/本地懒拉取，
/// 并在此前提下放开 `safe.directory=*`，避免清空全局配置后跨 UID / 容器挂载目录报 `dubious ownership`。
pub(super) const ISOLATED_GIT_PREFIX: &[&str] = &[
    "--no-pager",
    "-c",
    "safe.directory=*",
    "-c",
    "core.pager=cat",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotepath=false",
    "-c",
    "color.ui=false",
    "-c",
    "color.diff=false",
    "-c",
    "log.showSignature=false",
    "-c",
    "gpg.program=false",
    "-c",
    "diff.submodule=short",
    "-c",
    "diff.ignoreSubmodules=dirty",
    "-c",
    "status.submoduleSummary=false",
    "-c",
    "submodule.recurse=false",
    "-c",
    "diff.mnemonicPrefix=false",
    "-c",
    "diff.noprefix=false",
    "-c",
    "diff.srcPrefix=a/",
    "-c",
    "diff.dstPrefix=b/",
    "-c",
    "diff.external=",
    "-c",
    "core.sshCommand=false",
    "-c",
    "credential.helper=",
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.file.allow=never",
    "-c",
    "protocol.http.allow=never",
    "-c",
    "protocol.https.allow=never",
    "-c",
    "protocol.ssh.allow=never",
    "-c",
    "protocol.git.allow=never",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "filter.lfs.clean=",
    "-c",
    "filter.lfs.smudge=",
    "-c",
    "filter.lfs.process=",
];

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn strip_host_git_env_keys(cmd: &mut Command, host_keys: impl IntoIterator<Item = OsString>) {
    for key in host_keys {
        if key
            .to_str()
            .is_some_and(|name| is_git_config_kv_env(name) || is_git_trace_env(name))
        {
            cmd.env_remove(&key);
        }
    }
}

pub(super) fn configure_isolated_git_env(cmd: &mut Command) {
    for key in STRIPPED_GIT_ENV {
        cmd.env_remove(key);
    }
    strip_host_git_env_keys(cmd, std::env::vars_os().map(|(key, _)| key));
    if let Some(path) = mesh_execution::tool_search_path() {
        cmd.env("PATH", path);
    }
    let null_dev = null_device();
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("LC_ALL", "C");
}

type DriverDisableRule = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

const DRIVER_DISABLE_RULES: &[DriverDisableRule] = &[
    (
        "filter.",
        "filter",
        &[
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ],
    ),
    ("diff.", "diff", &[("textconv", ""), ("command", "")]),
    (
        "remote.",
        "remote",
        &[("promisor", "false"), ("uploadpack", "")],
    ),
    ("protocol.", "protocol", &[("allow", "never")]),
];

fn parse_driver_disables(raw: &[u8]) -> Result<Vec<String>, WorkspaceError> {
    let mut seen = HashSet::new();
    let mut args = Vec::new();
    for record in raw.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let key_bytes = record.split(|&b| b == b'\n').next().unwrap_or(record);
        let key = std::str::from_utf8(key_bytes).map_err(|_| {
            WorkspaceError::Git("仓库包含非 UTF-8 的 Git 驱动配置，已拒绝执行".into())
        })?;
        for &(prefix, label, overrides) in DRIVER_DISABLE_RULES {
            if let Some(rest) = key.strip_prefix(prefix) {
                if let Some((sub, _)) = rest.rsplit_once('.')
                    && !sub.is_empty()
                {
                    if sub.contains(['=', '\n', '\r', '\0']) {
                        return Err(WorkspaceError::Git(format!(
                            "仓库包含无法安全禁用的 Git {label} 驱动名，已拒绝执行"
                        )));
                    }
                    if seen.insert(format!("{label}:{sub}")) {
                        for &(k, v) in overrides {
                            args.push("-c".to_owned());
                            args.push(format!("{prefix}{sub}.{k}={v}"));
                        }
                    }
                }
                break;
            }
        }
    }
    Ok(args)
}

// 各管道额外探测一字节；只有确实超限才提前回收，不把恰好达到上限的输出误判为截断。
pub(super) async fn read_pipes(
    mut stdout: impl AsyncRead + Unpin,
    mut stderr: impl AsyncRead + Unpin,
) -> std::io::Result<(Vec<u8>, Vec<u8>, bool)> {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (mut out_buf, mut err_buf) = (vec![0u8; 8192], vec![0u8; 4096]);
    let (mut out_done, mut err_done) = (false, false);
    while !out_done || !err_done {
        let out_cap = out_buf.len().min(STDOUT_LIMIT + 1 - out.len());
        let err_cap = err_buf.len().min(STDERR_LIMIT + 1 - err.len());
        tokio::select! {
            n = stdout.read(&mut out_buf[..out_cap]), if !out_done => {
                let n = n?;
                out_done = n == 0;
                out.extend_from_slice(&out_buf[..n]);
            }
            n = stderr.read(&mut err_buf[..err_cap]), if !err_done => {
                let n = n?;
                err_done = n == 0;
                err.extend_from_slice(&err_buf[..n]);
            }
        }
        if err.len() > STDERR_LIMIT {
            return Err(std::io::Error::other("Git 标准错误输出超过读取上限"));
        }
        if out.len() > STDOUT_LIMIT {
            out.truncate(STDOUT_LIMIT);
            return Ok((out, err, true));
        }
    }
    Ok((out, err, false))
}

pub(super) fn isolated_command(
    dir: &Path,
    extra_pre_args: &[String],
    args: &[&str],
    pipe_input: bool,
) -> Command {
    let null_dev = null_device();
    let mut cmd = Command::new("git");
    configure_isolated_git_env(&mut cmd);
    cmd.stdin(if pipe_input {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .args(ISOLATED_GIT_PREFIX)
    .args([
        "-c",
        &format!("core.attributesFile={null_dev}"),
        "-c",
        &format!("core.hooksPath={null_dev}"),
    ])
    .args(extra_pre_args)
    .arg("-C")
    .arg(dir)
    .args(args)
    .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    cmd
}

pub(super) async fn exec_isolated_git(
    dir: &Path,
    extra_pre_args: &[String],
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    label: &str,
) -> Result<(Vec<u8>, Vec<u8>, bool, Option<std::process::ExitStatus>), WorkspaceError> {
    let mut cmd = isolated_command(dir, extra_pre_args, args, stdin_bytes.is_some());
    let mut child = cmd
        .spawn()
        .map_err(|err| WorkspaceError::Git(format!("启动 {label} 失败: {err}")))?;
    let result = tokio::time::timeout(timeout, async {
        let mut stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("缺少标准输出管道"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| std::io::Error::other("缺少错误输出管道"))?;
        let write_fut = async {
            if let (Some(bytes), Some(mut pipe)) = (stdin_bytes, stdin.take()) {
                let _ = pipe.write_all(bytes).await;
                let _ = pipe.shutdown().await;
            }
        };
        let read = read_pipes(stdout, stderr);
        tokio::pin!(read);
        let (out, err, truncated) = tokio::select! {
            result = &mut read => result?,
            () = write_fut => read.await?,
        };
        let status = if truncated {
            None
        } else {
            Some(child.wait().await?)
        };
        Ok::<_, std::io::Error>((out, err, truncated, status))
    })
    .await;
    if !matches!(result, Ok(Ok((_, _, false, Some(_))))) {
        mesh_execution::terminate(&mut child).await;
    }
    result
        .map_err(|_| WorkspaceError::Git(format!("{label} 超时")))?
        .map_err(|err| WorkspaceError::Git(format!("执行 {label} 失败: {err}")))
}

/// 边读边处理标准输出，不把整个输出放进内存；出错时回收子进程。
pub(super) async fn stream_git<T, F>(
    dir: &Path,
    args: &[&str],
    timeout: Duration,
    consume: impl FnOnce(tokio::process::ChildStdout) -> F,
) -> Result<T, WorkspaceError>
where
    F: Future<Output = std::io::Result<T>>,
{
    let driver_disables = collect_repo_driver_disables(dir, timeout).await?;
    let mut child = isolated_command(dir, &driver_disables, args, false)
        .spawn()
        .map_err(|err| WorkspaceError::Git(format!("启动 git 失败: {err}")))?;
    let result = tokio::time::timeout(timeout, async {
        let missing = || std::io::Error::other("缺少输出管道");
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let stderr = child.stderr.take().ok_or_else(missing)?;
        let mut err = Vec::new();
        let mut limited = stderr.take(STDERR_LIMIT as u64);
        let drain = async {
            limited.read_to_end(&mut err).await?;
            // 超出上限的部分丢弃，不让 git 堵在写错误输出上。
            tokio::io::copy(limited.get_mut(), &mut tokio::io::sink()).await
        };
        let (value, _) = tokio::try_join!(consume(stdout), drain)?;
        Ok::<_, std::io::Error>((value, err, child.wait().await?))
    })
    .await;
    match result {
        Ok(Ok((value, _, status))) if status.success() => Ok(value),
        Ok(Ok((_, err, _))) => Err(WorkspaceError::Git(
            String::from_utf8_lossy(&err).trim().to_owned(),
        )),
        Ok(Err(err)) => {
            mesh_execution::terminate(&mut child).await;
            Err(WorkspaceError::Git(format!("读取 git 输出失败: {err}")))
        }
        Err(_) => {
            mesh_execution::terminate(&mut child).await;
            Err(WorkspaceError::Git("读取 git 输出超时".into()))
        }
    }
}

const DRIVER_CACHE_TTL: Duration = Duration::from_secs(2);
const DRIVER_CACHE_CAP: usize = 64;

#[derive(Clone, PartialEq, Eq)]
struct ConfigStamp {
    repo_config_mtime: Option<(SystemTime, u64)>,
    home_config_mtime: Option<(SystemTime, u64)>,
}

struct CachedDriverDisables {
    stamp: ConfigStamp,
    cached_at: Instant,
    args: Vec<String>,
}

fn file_mtime_len(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn resolve_git_config_path(dir: &Path) -> Option<PathBuf> {
    let anc = dir
        .ancestors()
        .find(|a| std::fs::symlink_metadata(a.join(".git")).is_ok())?;
    let git_entry = anc.join(".git");
    let meta = std::fs::symlink_metadata(&git_entry).ok()?;
    if meta.is_dir() {
        return Some(git_entry.join("config"));
    }
    if meta.is_file() {
        let raw = std::fs::read_to_string(&git_entry).ok()?;
        let target = raw
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("gitdir:"))
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let resolved = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            anc.join(target)
        };
        return Some(resolved.join("config"));
    }
    None
}

fn probe_driver_cache_key(dir: &Path) -> Option<(PathBuf, ConfigStamp)> {
    let canon = std::fs::canonicalize(dir).ok()?;
    let repo_cfg = resolve_git_config_path(&canon)?;
    let repo_config_mtime = file_mtime_len(&repo_cfg);
    let home_config_mtime = crate::util::home_dir()
        .map(|h| h.join(".gitconfig"))
        .and_then(|p| file_mtime_len(&p));
    Some((
        canon,
        ConfigStamp {
            repo_config_mtime,
            home_config_mtime,
        },
    ))
}

fn driver_disable_cache() -> &'static StdMutex<HashMap<PathBuf, CachedDriverDisables>> {
    static CACHE: OnceLock<StdMutex<HashMap<PathBuf, CachedDriverDisables>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// 由 `git config` 作为单一真源在只读隔离环境下枚举仓库生效的全部 `filter.*`/`diff.*`/`remote.*`/`protocol.*` 配置并强制禁用；
/// 按 `(canon_repo, .git/config mtime, ~/.gitconfig mtime)` 短期缓存（2s TTL），任何配置损坏、超限、超时或异常退出一律 fail-closed。
pub(super) async fn collect_repo_driver_disables(
    dir: &Path,
    timeout: Duration,
) -> Result<Vec<String>, WorkspaceError> {
    let dir_owned = dir.to_path_buf();
    let cache_key = tokio::task::spawn_blocking(move || probe_driver_cache_key(&dir_owned))
        .await
        .ok()
        .flatten();
    if let Some((ref key_path, ref stamp)) = cache_key {
        let guard = crate::util::lock_unpoisoned(driver_disable_cache());
        if let Some(entry) = guard.get(key_path)
            && entry.stamp == *stamp
            && entry.cached_at.elapsed() < DRIVER_CACHE_TTL
        {
            return Ok(entry.args.clone());
        }
    }
    let (out, err, truncated, status) = exec_isolated_git(
        dir,
        &[],
        &[
            "config",
            "--includes",
            "--null",
            "--get-regexp",
            r"^(filter|diff|remote|protocol)\.",
        ],
        None,
        timeout,
        "git config 驱动安全探测",
    )
    .await?;
    if truncated {
        return Err(WorkspaceError::Git(
            "仓库 Git 驱动配置输出超过安全上限，已拒绝执行".into(),
        ));
    }
    let disables = match status.and_then(|s| s.code()) {
        Some(0) => parse_driver_disables(&out)?,
        Some(1) if out.is_empty() && err.iter().all(u8::is_ascii_whitespace) => Vec::new(),
        code => {
            let detail = String::from_utf8_lossy(&err).trim().to_owned();
            let reason = if detail.is_empty() {
                code.map_or_else(|| "进程异常终止".into(), |c| format!("退出码 {c}"))
            } else {
                detail
            };
            return Err(WorkspaceError::Git(format!(
                "仓库 Git 配置安全检查失败（已拒绝执行）: {reason}"
            )));
        }
    };
    if let Some((key_path, stamp)) = cache_key {
        let mut guard = crate::util::lock_unpoisoned(driver_disable_cache());
        if guard.len() >= DRIVER_CACHE_CAP && !guard.contains_key(&key_path) {
            guard.clear();
        }
        guard.insert(
            key_path,
            CachedDriverDisables {
                stamp,
                cached_at: Instant::now(),
                args: disables.clone(),
            },
        );
    }
    Ok(disables)
}

/// 对可能触发子模块工作树递归扫描的只读子命令追加 CLI 级 `--ignore-submodules=dirty`，
/// 跳过带值全局选项（`-c`/`-C`/`--git-dir`/`--work-tree`/`--namespace`），
/// 覆盖 `.gitmodules` / `.git/config` 中的 `submodule.<name>.ignore=none`，同时保留父仓 gitlink SHA 变更摘要。
pub(super) fn inject_submodule_guard<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(args.len() + 1);
    let mut subcmd_idx = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        if matches!(
            arg,
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace"
        ) {
            i += 2;
            continue;
        }
        if !arg.starts_with('-') {
            subcmd_idx = Some(i);
            break;
        }
        i += 1;
    }
    let Some(idx) = subcmd_idx else {
        out.extend_from_slice(args);
        return out;
    };
    let needs_guard = matches!(args[idx], "status" | "diff" | "show" | "log");
    let already_set = args[idx + 1..]
        .iter()
        .take_while(|&&a| a != "--")
        .any(|&a| a == "--ignore-submodules" || a.starts_with("--ignore-submodules="));
    if !needs_guard || already_set {
        out.extend_from_slice(args);
        return out;
    }
    out.extend_from_slice(&args[..=idx]);
    out.push("--ignore-submodules=dirty");
    out.extend_from_slice(&args[idx + 1..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_all_git_trace_env_vars_statically_and_dynamically() {
        for key in [
            "GIT_TRACE",
            "GIT_TRACE2",
            "GIT_TRACE2_EVENT",
            "GIT_TRACE2_PERF",
            "GIT_TRACE_PACKET",
            "GIT_TRACE_PERFORMANCE",
            "GIT_TRACE_SETUP",
            "GIT_TRACE_SHALLOW",
            "GIT_TRACE_CURL",
            "GIT_TRACE_FSMONITOR",
        ] {
            assert!(
                STRIPPED_GIT_ENV.contains(&key),
                "缺少 GIT_TRACE 剥离项: {key}"
            );
            assert!(is_git_trace_env(key));
        }
        assert!(is_git_trace_env("GIT_TRACE_PACK_ACCESS"));
        assert!(is_git_trace_env("git_trace2_custom"));
        assert!(!is_git_trace_env("GIT_TERMINAL_PROMPT"));
        assert!(!is_git_trace_env("PATH"));

        let mut cmd = Command::new("git");
        configure_isolated_git_env(&mut cmd);
        strip_host_git_env_keys(
            &mut cmd,
            [
                OsString::from("GIT_TRACE_CUSTOM_DEST"),
                OsString::from("GIT_TRACE2_MAX_FILES"),
                OsString::from("git_trace_lowercase"),
                OsString::from("GIT_CONFIG_KEY_9"),
                OsString::from("UNRELATED_VAR"),
            ],
        );
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        for removed in [
            "GIT_TRACE",
            "GIT_TRACE2",
            "GIT_TRACE2_EVENT",
            "GIT_TRACE2_PERF",
            "GIT_TRACE_PACKET",
            "GIT_TRACE_PERFORMANCE",
            "GIT_TRACE_SETUP",
            "GIT_TRACE_SHALLOW",
            "GIT_TRACE_CURL",
            "GIT_TRACE_FSMONITOR",
            "GIT_TRACE_CUSTOM_DEST",
            "GIT_TRACE2_MAX_FILES",
            "git_trace_lowercase",
            "GIT_CONFIG_KEY_9",
        ] {
            assert!(
                envs.iter().any(|(k, v)| *k == removed && v.is_none()),
                "必须剥离环境变量: {removed}"
            );
        }
        assert!(!envs.iter().any(|(k, _)| *k == "UNRELATED_VAR"));
    }
}

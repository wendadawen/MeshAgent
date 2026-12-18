//! Antigravity (`agy`) 二进制指纹探测缓存、60 秒失败冷却与禁自动更新短命令执行器。
//!
//! `agy` 单文件运行时每次启动都会解压约 1GB；同一可执行文件未变化时复用版本与模型缓存，
//! 并在所有子进程启动处强制注入 `AGY_CLI_DISABLE_AUTO_UPDATE=true`。

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant, UNIX_EPOCH};

use mesh_execution::agent_search_path;
use mesh_protocol::ModelInfo;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::acp::AcpModel;
use crate::process::CommandOutput;
use crate::traits::ProviderError;

const CAPTURE_LIMIT: usize = 256 * 1024;
pub(super) const FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
pub(super) const AGY_DISABLE_AUTO_UPDATE_KEY: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";
pub(super) const AGY_DISABLE_AUTO_UPDATE_VAL: &str = "true";

/// 供常驻 `agy acp` 注入的环境变量列表。
pub(super) fn agy_launch_env() -> Vec<(String, String)> {
    vec![(
        AGY_DISABLE_AUTO_UPDATE_KEY.to_owned(),
        AGY_DISABLE_AUTO_UPDATE_VAL.to_owned(),
    )]
}

/// 可执行文件指纹：规范路径 + 文件大小 + 修改时间戳（纳秒）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct BinaryFingerprint {
    canonical_path: PathBuf,
    file_size: u64,
    mtime_nanos: u128,
}

impl BinaryFingerprint {
    pub(super) fn from_path(path: &Path) -> Option<Self> {
        let canonical_path = std::fs::canonicalize(path).ok()?;
        let meta = std::fs::metadata(&canonical_path).ok()?;
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Some(Self {
            canonical_path,
            file_size: meta.len(),
            mtime_nanos,
        })
    }

    #[cfg(test)]
    pub(super) fn new_for_test(canonical_path: PathBuf, file_size: u64, mtime_nanos: u128) -> Self {
        Self {
            canonical_path,
            file_size,
            mtime_nanos,
        }
    }
}

/// 探测成功后的版本与模型缓存项。
#[derive(Debug, Clone, Default)]
pub(super) struct CachedProbe {
    pub version: Option<String>,
    pub models: Vec<ModelInfo>,
    pub raw_models: Vec<AcpModel>,
}

impl CachedProbe {
    pub(super) fn is_usable(&self) -> bool {
        self.version.is_some() || !self.raw_models.is_empty()
    }
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<BinaryFingerprint, CachedProbe>,
    failures: HashMap<BinaryFingerprint, Instant>,
}

/// 并发安全的二进制指纹缓存与失败冷却管理器。
#[derive(Default)]
pub(super) struct ProbeCache {
    inner: Mutex<CacheInner>,
}

impl ProbeCache {
    pub(super) fn global() -> &'static Self {
        static INSTANCE: OnceLock<ProbeCache> = OnceLock::new();
        INSTANCE.get_or_init(ProbeCache::default)
    }

    /// 命中指纹缓存直接返回；失败处于 60 秒冷却期内直接返回空；否则单飞执行探测。
    pub(super) async fn get_or_probe_with<F, Fut>(
        &self,
        fingerprint: &BinaryFingerprint,
        now: Instant,
        probe_fn: F,
    ) -> CachedProbe
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = CachedProbe>,
    {
        // 持锁单飞，防止双端同时刷新时并发冷启多次解压 1GB。
        let mut guard = self.inner.lock().await;
        if let Some(cached) = guard.entries.get(fingerprint) {
            return cached.clone();
        }
        if let Some(&failed_at) = guard.failures.get(fingerprint)
            && now.saturating_duration_since(failed_at) < FAILURE_COOLDOWN
        {
            return CachedProbe::default();
        }
        let result = probe_fn().await;
        if result.is_usable() {
            guard.failures.remove(fingerprint);
            guard.entries.insert(fingerprint.clone(), result.clone());
        } else {
            guard.failures.insert(fingerprint.clone(), now);
        }
        result
    }
}

/// 构建注入 `AGY_CLI_DISABLE_AUTO_UPDATE=true` 与扩展 `PATH` 的 `agy` 短命令。
pub(super) fn build_agy_command(bin: &Path, args: &[&str]) -> Command {
    let mut cmd = mesh_execution::agent_command(bin, Path::new("."));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .env("DISABLE_AUTOUPDATER", "1")
        .env("DO_NOT_TRACK", "1")
        .env(AGY_DISABLE_AUTO_UPDATE_KEY, AGY_DISABLE_AUTO_UPDATE_VAL);
    if let Some(path) = agent_search_path() {
        cmd.env("PATH", path);
    }
    cmd
}

/// 执行带超时、独立进程组回收与 `AGY_CLI_DISABLE_AUTO_UPDATE=true` 的 `agy` 短命令。
pub(super) async fn run_agy_short(
    bin: &Path,
    args: &[&str],
    time_limit: Duration,
) -> Result<CommandOutput, ProviderError> {
    let mut cmd = build_agy_command(bin, args);
    let mut child = cmd
        .spawn()
        .map_err(|err| ProviderError::Process(format!("启动 {} 失败: {err}", bin.display())))?;
    let pid = child.id();
    let deadline = tokio::time::Instant::now() + time_limit;
    let children = tokio::time::timeout_at(deadline, mesh_execution::Children::capture(pid))
        .await
        .ok()
        .flatten();
    let mut out_task = tokio::spawn(read_bounded(child.stdout.take(), CAPTURE_LIMIT));
    let mut err_task = tokio::spawn(read_bounded(child.stderr.take(), CAPTURE_LIMIT));
    let wait_all = async {
        let status = child.wait().await?;
        let out = (&mut out_task).await??;
        let err = (&mut err_task).await??;
        Ok::<_, std::io::Error>((status, out, err))
    };
    let (status, stdout, stderr) = match tokio::time::timeout_at(deadline, wait_all).await {
        Ok(Ok(triple)) => triple,
        failure => {
            out_task.abort();
            err_task.abort();
            if child.id().is_some() {
                mesh_execution::terminate_with_turn(&mut child, children.as_ref()).await;
            } else if let Some(children) = children {
                children.reap().await;
            }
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

async fn read_bounded<R: AsyncRead + Unpin>(
    reader: Option<R>,
    limit: usize,
) -> std::io::Result<String> {
    let Some(mut reader) = reader else {
        return Ok(String::new());
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remain = limit.saturating_sub(buf.len());
        if remain > 0 {
            buf.extend_from_slice(&chunk[..n.min(remain)]);
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn caches_by_fingerprint_and_invalidates_on_change() {
        let cache = ProbeCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp1 = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy"), 1024, 100);
        let fp2 = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy"), 2048, 200);
        let t0 = Instant::now();

        let first = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp1, t0, || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    CachedProbe {
                        version: Some("1.5.26".into()),
                        ..Default::default()
                    }
                })
                .await
        };
        assert_eq!(first.version.as_deref(), Some("1.5.26"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 相同指纹命中缓存，不重复探测。
        let second = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp1, t0 + Duration::from_secs(3600), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    CachedProbe::default()
                })
                .await
        };
        assert_eq!(second.version.as_deref(), Some("1.5.26"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 文件大小或 mtime 变化触发重新探测。
        let upgraded = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp2, t0 + Duration::from_secs(3601), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    CachedProbe {
                        version: Some("1.5.30".into()),
                        ..Default::default()
                    }
                })
                .await
        };
        assert_eq!(upgraded.version.as_deref(), Some("1.5.30"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn enforces_sixty_second_failure_cooldown() {
        let cache = ProbeCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = BinaryFingerprint::new_for_test(PathBuf::from("/bin/agy"), 1024, 100);
        let t0 = Instant::now();

        let failed = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp, t0, || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    CachedProbe::default()
                })
                .await
        };
        assert!(!failed.is_usable());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 冷却期内直接短路，不再触发探测。
        let suppressed = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp, t0 + Duration::from_secs(59), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    CachedProbe {
                        version: Some("1.5.26".into()),
                        ..Default::default()
                    }
                })
                .await
        };
        assert!(!suppressed.is_usable());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 超过 60 秒后允许重试并成功写入缓存。
        let recovered = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_probe_with(&fp, t0 + Duration::from_secs(60), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    CachedProbe {
                        version: Some("1.5.26".into()),
                        ..Default::default()
                    }
                })
                .await
        };
        assert_eq!(recovered.version.as_deref(), Some("1.5.26"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn injects_disable_auto_update_env() {
        let cmd = build_agy_command(Path::new("/usr/local/bin/agy"), &["--version"]);
        let std_cmd = cmd.as_std();
        let envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> = std_cmd.get_envs().collect();
        assert!(envs.iter().any(|(k, v)| {
            *k == std::ffi::OsStr::new("AGY_CLI_DISABLE_AUTO_UPDATE")
                && *v == Some(std::ffi::OsStr::new("true"))
        }));
        assert_eq!(
            agy_launch_env(),
            vec![("AGY_CLI_DISABLE_AUTO_UPDATE".to_owned(), "true".to_owned())]
        );
    }
}

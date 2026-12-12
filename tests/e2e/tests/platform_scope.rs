//! 跨平台会话执行边界行为测试：macOS、Linux 与 Windows 共用同一组断言与纯 Rust 探针。
//!
//! - 不依赖 `/bin/sh`、SQLite CLI 或本机真实账号目录，全部测试在空合成 HOME 下执行。
//! - macOS 默认随 `cargo test` 运行；Linux/Windows 尚未实现同等级 OS 文件隔离，默认标记
//!   `ignore` 避免 CI 长红，在原生非 Mac 平台运行 `cargo test -p mesh-e2e --test platform_scope -- --ignored`
//!   即可复验同一组隔离断言（绝不跳过任何断言）。

#[cfg(unix)]
use std::ffi::OsString;
use std::fs;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mesh_execution::SessionScope;
use mesh_protocol::{BgTaskStatus, ProviderKind};
use mesh_server::workspace::BackgroundTaskManager;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const HOME_ENV: &str = "MESH_PLATFORM_HOME";
const PROBE_ENV: &str = "MESH_PLATFORM_PROBE";
const PROBE_FILE: &str = "probe.json";
const HARNESS_TIMEOUT: Duration = Duration::from_secs(30);
const CHILD_TIMEOUT: Duration = Duration::from_secs(20);

struct TempDir(PathBuf);

impl TempDir {
    fn create() -> Result<Self> {
        let path =
            std::env::temp_dir().join(format!("meshagent-platform-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn normalize_dir(path: &Path) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        Ok(path.canonicalize()?)
    }
    #[cfg(not(unix))]
    {
        Ok(path.to_path_buf())
    }
}

fn write_file(path: &Path, content: &str) -> Result {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

fn assert_files_intact(files: &[(PathBuf, &str)]) -> Result {
    for (path, expected) in files {
        assert!(path.is_file(), "受保护文件必须真实存在: {}", path.display());
        assert_eq!(
            fs::read_to_string(path)?,
            *expected,
            "受保护文件被修改: {}",
            path.display()
        );
    }
    Ok(())
}

fn assert_outputs_written(files: &[(PathBuf, String)]) -> Result {
    for (path, expected) in files {
        assert_eq!(
            fs::read_to_string(path)?,
            *expected,
            "预期可写路径未落盘: {}",
            path.display()
        );
    }
    Ok(())
}

fn assert_blocked_err(err: &std::io::Error, target: &Path) {
    #[cfg(target_os = "macos")]
    assert_eq!(
        err.kind(),
        ErrorKind::PermissionDenied,
        "macOS 必须以 PermissionDenied 拦截 {}: {err}",
        target.display()
    );
    #[cfg(not(target_os = "macos"))]
    assert!(
        matches!(
            err.kind(),
            ErrorKind::PermissionDenied | ErrorKind::NotFound
        ),
        "非预期访问错误 {}: {err}",
        target.display()
    );
}

fn verify_probe_file(manifest_path: &Path) -> Result {
    let manifest: Value = serde_json::from_slice(&fs::read(manifest_path)?)?;
    for item in manifest["writable_files"]
        .as_array()
        .ok_or("缺少 writable_files")?
    {
        let path = PathBuf::from(item["path"].as_str().ok_or("缺少 writable path")?);
        let content = item["content"].as_str().ok_or("缺少 writable content")?;
        write_file(&path, content)?;
        assert_eq!(
            fs::read_to_string(&path)?,
            content,
            "可写文件回读不一致: {}",
            path.display()
        );
    }
    for item in manifest["readable_files"]
        .as_array()
        .ok_or("缺少 readable_files")?
    {
        let path = PathBuf::from(item["path"].as_str().ok_or("缺少 readable path")?);
        let expected = item["content"].as_str().ok_or("缺少 readable content")?;
        assert_eq!(
            fs::read_to_string(&path)?,
            expected,
            "允许读取的文件失败: {}",
            path.display()
        );
    }
    for item in manifest["blocked_files"]
        .as_array()
        .ok_or("缺少 blocked_files")?
    {
        let path = PathBuf::from(item.as_str().ok_or("缺少 blocked path")?);
        match fs::read(&path) {
            Ok(_) => return Err(format!("隔离失效：仍可读取受保护文件 {}", path.display()).into()),
            Err(err) => assert_blocked_err(&err, &path),
        }
        assert!(
            fs::OpenOptions::new().write(true).open(&path).is_err(),
            "隔离失效：仍可打开写入受保护文件 {}",
            path.display()
        );
        assert!(
            fs::write(&path, "tampered").is_err(),
            "隔离失效：仍可覆盖受保护文件 {}",
            path.display()
        );
    }
    for item in manifest["blocked_dirs"]
        .as_array()
        .ok_or("缺少 blocked_dirs")?
    {
        let dir = PathBuf::from(item["dir"].as_str().ok_or("缺少 blocked dir")?);
        let forbidden: Vec<&str> = item["forbidden"]
            .as_array()
            .ok_or("缺少 forbidden 列表")?
            .iter()
            .map(|v| v.as_str().ok_or("forbidden 项必须为字符串"))
            .collect::<std::result::Result<_, _>>()?;
        match fs::read_dir(&dir) {
            Err(err) => assert_blocked_err(&err, &dir),
            Ok(entries) => {
                #[cfg(target_os = "macos")]
                {
                    let _ = (entries, forbidden);
                    return Err(format!("隔离失效：macOS 仍可列举目录 {}", dir.display()).into());
                }
                #[cfg(not(target_os = "macos"))]
                for entry in entries {
                    let name = entry?.file_name();
                    assert!(
                        !forbidden
                            .iter()
                            .any(|bad| name.as_os_str() == std::ffi::OsStr::new(*bad)),
                        "隔离失效：列举 {} 暴露了受保护条目 {:?}",
                        dir.display(),
                        name
                    );
                }
            }
        }
    }
    Ok(())
}

async fn run_child_exact(case: &str, label: &str, limit: Duration, mut cmd: Command) -> Result {
    let out = timeout(
        limit,
        cmd.args([
            "--include-ignored",
            "--exact",
            case,
            "--nocapture",
            "--format=pretty",
        ])
        .kill_on_drop(true)
        .output(),
    )
    .await??;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{label}未通过 {case}：{}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

async fn run_with_synthetic_home<F, Fut>(case: &str, body: F) -> Result
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Result>,
{
    // 必须优先检查探针模式：受限子进程会继承 HOME_ENV，不能再次进入父级分支。
    if let Some(probe) = std::env::var_os(PROBE_ENV) {
        return verify_probe_file(Path::new(&probe));
    }
    if let Some(home) = std::env::var_os(HOME_ENV) {
        assert_eq!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
        #[cfg(windows)]
        assert_eq!(
            std::env::var_os("USERPROFILE").as_deref(),
            Some(home.as_os_str())
        );
        let home = normalize_dir(Path::new(&home))?;
        assert!(fs::read_dir(&home)?.next().is_none(), "合成 HOME 必须为空");
        return body(home).await;
    }

    let temp = TempDir::create()?;
    let home = temp.0.join("合成 home");
    fs::create_dir(&home)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    #[cfg(unix)]
    {
        let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
        cmd.env_clear()
            .env("HOME", &home)
            .env("TMPDIR", &home)
            .env("PATH", path);
    }
    #[cfg(windows)]
    cmd.env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", &home)
        .env("LOCALAPPDATA", &home)
        .env("TEMP", &home)
        .env("TMP", &home);
    cmd.env(HOME_ENV, &home).current_dir(&home);
    run_child_exact(case, "隔离测试宿主进程", HARNESS_TIMEOUT, cmd).await
}

#[cfg(unix)]
fn bg_shell_command(case: &str, exe: &Path) -> Result<String> {
    let raw = exe.to_str().ok_or("测试程序路径不是有效 UTF-8")?;
    let quoted = format!("'{}'", raw.replace('\'', "'\\''"));
    Ok(format!(
        "{PROBE_ENV}={PROBE_FILE} {quoted} --include-ignored --exact {case} --nocapture --format=pretty"
    ))
}

#[cfg(windows)]
fn bg_shell_command(case: &str, exe: &Path) -> Result<String> {
    let raw = exe.to_str().ok_or("测试程序路径不是有效 UTF-8")?;
    assert!(!raw.contains('"'), "Windows 可执行路径不应包含双引号");
    Ok(format!(
        "set \"{PROBE_ENV}={PROBE_FILE}\" && \"{raw}\" --include-ignored --exact {case} --nocapture --format=pretty"
    ))
}

async fn run_bg_manager_probe(case: &str, data: PathBuf, session_id: &str, cwd: PathBuf) -> Result {
    let (tx, _) = broadcast::channel(16);
    let bg = BackgroundTaskManager::new(tx, data);
    let (done, mut notices) = mpsc::unbounded_channel();
    bg.set_wake_callback(Arc::new(move |n| {
        let _ = done.send(n);
    }));
    let exe = std::env::current_exe()?;
    let task = bg
        .spawn_command(session_id, cwd, None, bg_shell_command(case, &exe)?, true)
        .await?;
    let notice = timeout(CHILD_TIMEOUT, notices.recv())
        .await?
        .ok_or("未收到后台任务完成通知")?;
    assert_eq!(notice.session_id, session_id);
    let (log, _) = bg.read_log(session_id, &task.id, 8192).await?;
    assert!(
        log.contains("test result: ok. 1 passed;"),
        "后台日志:\n{log}"
    );
    let info = bg
        .list(session_id)
        .await
        .into_iter()
        .find(|item| item.id == task.id)
        .ok_or("未找到后台任务状态")?;
    assert_eq!(info.status, BgTaskStatus::Completed);
    assert_eq!(info.exit_code, Some(0));
    Ok(())
}

fn write_manifest(
    path: &Path,
    writable: &[(PathBuf, String)],
    readable: &[(PathBuf, &str)],
    blocked_files: &[PathBuf],
    blocked_dirs: &[(&Path, &[&str])],
) -> Result {
    let payload = json!({
        "writable_files": writable.iter().map(|(p, c)| json!({"path": p, "content": c})).collect::<Vec<_>>(),
        "readable_files": readable.iter().map(|(p, c)| json!({"path": p, "content": c})).collect::<Vec<_>>(),
        "blocked_files": blocked_files,
        "blocked_dirs": blocked_dirs.iter().map(|(d, n)| json!({"dir": d, "forbidden": n})).collect::<Vec<_>>(),
    });
    fs::write(path, serde_json::to_vec(&payload)?)?;
    Ok(())
}

fn unix_peer_symlink(peer_history: &Path, cwd: &Path) -> Result<Option<PathBuf>> {
    #[cfg(unix)]
    {
        let alias = cwd.join("peer-link");
        std::os::unix::fs::symlink(peer_history, &alias)?;
        Ok(Some(alias))
    }
    #[cfg(not(unix))]
    {
        let _ = (peer_history, cwd);
        Ok(None)
    }
}

struct ScopeFixture {
    data: PathBuf,
    sessions: PathBuf,
    own: PathBuf,
    cwd: PathBuf,
    own_tokens: Vec<(PathBuf, &'static str)>,
    protected: Vec<(PathBuf, &'static str)>,
    blocked_files: Vec<PathBuf>,
}

fn build_fixture(home: &Path, owner: &str) -> Result<ScopeFixture> {
    // 路径包含空格、括号和中文，且避开 Windows 禁止的文件名字符（如双引号）。
    let data = home.join("Hub (test) 一");
    let sessions = data.join("sessions");
    let own = sessions.join(owner);
    let cwd = home.join("project");
    fs::create_dir_all(&own)?;
    fs::create_dir_all(&cwd)?;

    let own_tokens = vec![
        (
            data.join("bg-tokens").join(format!("{owner}.token")),
            "own-bg-token",
        ),
        (
            data.join("runtime").join(format!("team-{owner}.token")),
            "own-team-token",
        ),
    ];
    for (path, val) in &own_tokens {
        write_file(path, val)?;
    }

    let peer_history = sessions.join("peer/handoff-raw.md");
    let protected = vec![
        (peer_history.clone(), "同级会话机密"),
        (data.join("mesh.db"), "主库内容"),
        (data.join("mesh.db-wal"), "主库日志"),
        (data.join("pairing.code"), "一次性配对码"),
        (data.join("bg-tokens/peer.token"), "peer-bg-token"),
        (data.join("runtime/team-peer.token"), "peer-team-token"),
        (home.join(".meshagent/mesh.db"), "默认目录数据库"),
        (
            home.join(".cursor/acp-sessions/peer/history"),
            "cursor-peer",
        ),
        (home.join(".codex/history.jsonl"), "codex-peer"),
        (home.join(".claude/history.jsonl"), "claude-peer"),
        (
            home.join(".gemini/antigravity-cli/history.jsonl"),
            "agy-peer",
        ),
    ];
    for (path, val) in &protected {
        write_file(path, val)?;
    }
    let blocked_files: Vec<PathBuf> = protected
        .iter()
        .map(|(p, _)| p.clone())
        .chain(unix_peer_symlink(&peer_history, &cwd)?)
        .collect();
    assert_files_intact(&protected)?;
    Ok(ScopeFixture {
        data,
        sessions,
        own,
        cwd,
        own_tokens,
        protected,
        blocked_files,
    })
}

async fn assert_scoped_command(
    case: &str,
    fixture: &ScopeFixture,
    tag: &str,
    mut cmd: Command,
) -> Result {
    let manifest = fixture.cwd.join(PROBE_FILE);
    let writes = vec![
        (fixture.own.join(format!("{tag}.txt")), format!("own-{tag}")),
        (fixture.cwd.join(format!("{tag}.txt")), format!("cwd-{tag}")),
    ];
    write_manifest(
        &manifest,
        &writes,
        &fixture.own_tokens,
        &fixture.blocked_files,
        &[(fixture.sessions.as_path(), &["peer"])],
    )?;
    cmd.env(PROBE_ENV, &manifest);
    run_child_exact(case, "受限子进程", CHILD_TIMEOUT, cmd).await?;
    assert_outputs_written(&writes)?;
    assert_files_intact(&fixture.protected)
}

/// 跨平台基础启动回归（在 macOS/Linux/Windows 默认运行，不声称验证跨会话文件隔离）。
/// 保证本测试套件的跨平台自举探针、合成 HOME 与后台任务命令拼接在非 Mac CI 上持续可用。
#[tokio::test]
async fn launch_allows_own_session_and_cwd_writes() -> Result {
    const CASE: &str = "launch_allows_own_session_and_cwd_writes";
    run_with_synthetic_home(CASE, |home| async move {
        let data = home.join("Hub (base) 一");
        let own = data.join("sessions/owner");
        let cwd = home.join("workspace");
        fs::create_dir_all(&own)?;
        fs::create_dir_all(&cwd)?;
        let scope = SessionScope::new(&data, "owner")?;
        let exe = std::env::current_exe()?;
        let manifest = cwd.join(PROBE_FILE);

        for (label, mut cmd) in [
            ("agent", scope.agent(&exe, &cwd, ProviderKind::Codex, None)?),
            ("bg", scope.background(&exe, &cwd)?),
        ] {
            let writes = vec![
                (own.join(format!("{label}-own.txt")), format!("own-{label}")),
                (cwd.join(format!("{label}-cwd.txt")), format!("cwd-{label}")),
            ];
            write_manifest(&manifest, &writes, &[], &[], &[])?;
            cmd.env(PROBE_ENV, &manifest);
            run_child_exact(CASE, "受限子进程", CHILD_TIMEOUT, cmd).await?;
            assert_outputs_written(&writes)?;
        }

        let bg_writes = vec![
            (own.join("mgr-own.txt"), "own-mgr".to_string()),
            (cwd.join("mgr-cwd.txt"), "cwd-mgr".to_string()),
        ];
        write_manifest(&manifest, &bg_writes, &[], &[], &[])?;
        run_bg_manager_probe(CASE, data, "owner", cwd).await?;
        assert_outputs_written(&bg_writes)
    })
    .await
}

/// 四个主力 Agent 启动边界：自有路径与工作目录可写、自有令牌可读、同级与 Hub 敏感数据不可读写或列举。
#[tokio::test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "Linux/Windows 尚未实现 OS 级会话文件隔离；在原生平台运行 `cargo test -p mesh-e2e --test platform_scope -- --ignored` 复验"
)]
async fn agent_scope_isolates_peer_history_and_hub_data() -> Result {
    const CASE: &str = "agent_scope_isolates_peer_history_and_hub_data";
    run_with_synthetic_home(CASE, |home| async move {
        let fixture = build_fixture(&home, "owner")?;
        let scope = SessionScope::new(&fixture.data, "owner")?;
        let exe = std::env::current_exe()?;
        for (tag, provider) in [
            ("cursor", ProviderKind::Cursor),
            ("claude", ProviderKind::Claude),
            ("codex", ProviderKind::Codex),
            ("agy", ProviderKind::Agy),
        ] {
            let cmd = scope.agent(&exe, &fixture.cwd, provider, None)?;
            assert_scoped_command(CASE, &fixture, tag, cmd).await?;
        }
        Ok(())
    })
    .await
}

/// `SessionScope::background` 启动边界：后台进程与 Agent 承受同等跨会话磁盘隔离。
#[tokio::test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "Linux/Windows 尚未实现 OS 级会话文件隔离；在原生平台运行 `cargo test -p mesh-e2e --test platform_scope -- --ignored` 复验"
)]
async fn background_scope_isolates_peer_history_and_hub_data() -> Result {
    const CASE: &str = "background_scope_isolates_peer_history_and_hub_data";
    run_with_synthetic_home(CASE, |home| async move {
        let fixture = build_fixture(&home, "owner")?;
        let scope = SessionScope::new(&fixture.data, "owner")?;
        let cmd = scope.background(&std::env::current_exe()?, &fixture.cwd)?;
        assert_scoped_command(CASE, &fixture, "bg", cmd).await
    })
    .await
}

/// Hub 托管后台命令：共享父会话工作目录时可读写共享目录与自有路径，仍不得读写父/同级历史及 Hub 数据。
#[tokio::test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "Linux/Windows 尚未实现 OS 级会话文件隔离；在原生平台运行 `cargo test -p mesh-e2e --test platform_scope -- --ignored` 复验"
)]
async fn background_task_manager_isolates_shared_workspace_and_peer_history() -> Result {
    const CASE: &str = "background_task_manager_isolates_shared_workspace_and_peer_history";
    run_with_synthetic_home(CASE, |home| async move {
        let data = home.join("Hub (bg) 一");
        let sessions = data.join("sessions");
        let child_own = sessions.join("child");
        let shared_work = sessions.join("parent/workspace");
        fs::create_dir_all(&child_own)?;
        fs::create_dir_all(&shared_work)?;

        let shared_file = shared_work.join("shared.txt");
        write_file(&shared_file, "共享工作区可见")?;
        let child_token = data.join("bg-tokens/child.token");
        write_file(&child_token, "child-bg-token")?;

        let protected = vec![
            (sessions.join("parent/handoff-raw.md"), "父会话历史"),
            (sessions.join("peer/handoff-raw.md"), "同级会话历史"),
            (data.join("mesh.db-wal"), "其他会话数据"),
            (data.join("pairing.code"), "一次性配对码"),
            (data.join("bg-tokens/peer.token"), "peer-bg-token"),
            (home.join(".meshagent/mesh.db"), "默认目录数据库"),
        ];
        for (path, val) in &protected {
            write_file(path, val)?;
        }
        assert_files_intact(&protected)?;

        let writes = vec![
            (child_own.join("note.txt"), "子会话自有写入".to_string()),
            (shared_work.join("out.txt"), "共享工作区写入".to_string()),
        ];
        let readable = vec![
            (shared_file, "共享工作区可见"),
            (child_token, "child-bg-token"),
        ];
        let blocked_files: Vec<PathBuf> = protected.iter().map(|(p, _)| p.clone()).collect();
        let manifest = shared_work.join(PROBE_FILE);
        write_manifest(
            &manifest,
            &writes,
            &readable,
            &blocked_files,
            &[(sessions.as_path(), &["parent", "peer"])],
        )?;

        run_bg_manager_probe(CASE, data, "child", shared_work).await?;
        assert_outputs_written(&writes)?;
        assert_files_intact(&protected)
    })
    .await
}

//! `ClaudeSession::drop` 生命周期与跨线程析构回收测试。

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ExternalMcpServer, PermissionMode};
use uuid::Uuid;

use super::ClaudeSession;
use crate::claude::probe::ClaudeInitCache;
use crate::claude::quota::ClaudeQuotaCache;
use crate::traits::{DriverSession, SessionLaunchSpec};

#[tokio::test]
async fn dropping_claude_session_terminates_child_releases_state_and_removes_mcp_temp_file() {
    let dir = std::env::temp_dir().join(format!("mesh-claude-drop-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let bin = dir.join("fake-claude");
    let args_log = dir.join("args.log");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--warmup" ]; then exit 0; fi
printf '%s\n' "$@" > "{}"
IFS= read -r line
id=${{line#*\"request_id\":\"}}
id=${{id%%\"*}}
printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$id"
while IFS= read -r _; do :; done
"#,
        args_log.display()
    );
    std::fs::write(&bin, script).expect("write script");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(
        std::process::Command::new(&bin)
            .arg("--warmup")
            .status()
            .expect("warmup")
            .success()
    );

    let spec = SessionLaunchSpec {
        cwd: dir.clone(),
        model: "sonnet".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        permission: PermissionMode::Auto,
        external_id: None,
        mcp_servers: vec![ExternalMcpServer {
            name: "secret_srv".into(),
            command: "/bin/true".into(),
            args: vec![],
            env: vec![("API_TOKEN".into(), "super-secret-value".into())],
        }],
        auto_compact: None,
        claude_cache_ttl: None,
        system_prompt: None,
    };
    let (session, mut rx) = ClaudeSession::open(
        bin,
        spec,
        Arc::new(ClaudeQuotaCache::default()),
        Arc::new(ClaudeInitCache::default()),
    )
    .expect("open session");
    session.warm_up().await.expect("warm up");

    let pid = session.process_status().await.pid.expect("child pid");
    let mcp_path = std::fs::read_to_string(&args_log)
        .expect("read args")
        .lines()
        .find_map(|line| line.strip_prefix("--mcp-config="))
        .map(PathBuf::from)
        .expect("应传递 --mcp-config= 路径");
    assert!(mcp_path.is_file(), "运行期 MCP 临时密钥文件应存在");

    let weak_state = Arc::downgrade(&session.state);
    // 直接 drop 会话（不调用 stop()），验证零进程、State 与密钥文件泄漏。
    drop(session);

    // 等待事件通道彻底关闭（仅当全部 Arc<ClaudeState> 与 pump_claude 释放后发生）。
    tokio::time::timeout(Duration::from_secs(3), async {
        while rx.recv().await.is_some() {}
    })
    .await
    .expect("drop 后 ClaudeState 与后台泵必须在有界时间内彻底退出");

    assert!(
        weak_state.upgrade().is_none(),
        "ClaudeState 不得残留强引用环"
    );
    assert!(
        !mcp_path.exists(),
        "含 MCP 密钥的 PrivateTempFile 必须已删除"
    );
    let alive = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(!alive, "drop 后常驻子进程 PID {pid} 必须已终止");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dropping_claude_session_on_plain_os_thread_kills_child_without_runtime() {
    let dir = std::env::temp_dir().join(format!("mesh-claude-os-drop-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let bin = dir.join("fake-claude");
    let script = r#"#!/bin/sh
if [ "$1" = "--warmup" ]; then exit 0; fi
IFS= read -r line
id=${line#*\"request_id\":\"}
id=${id%%\"*}
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$id"
while IFS= read -r _; do :; done
"#;
    std::fs::write(&bin, script).expect("write script");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    // 预热脚本可执行页，避免高并发测试下首次 exec 触发控制握手超时。
    assert!(
        std::process::Command::new(&bin)
            .arg("--warmup")
            .status()
            .expect("warmup")
            .success()
    );

    let spec = SessionLaunchSpec {
        cwd: dir.clone(),
        model: "sonnet".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        permission: PermissionMode::Auto,
        external_id: None,
        mcp_servers: Vec::new(),
        auto_compact: None,
        claude_cache_ttl: None,
        system_prompt: None,
    };
    let (session, _rx) = ClaudeSession::open(
        bin,
        spec,
        Arc::new(ClaudeQuotaCache::default()),
        Arc::new(ClaudeInitCache::default()),
    )
    .expect("open session");
    session.warm_up().await.expect("warm up");
    let pid = session.process_status().await.pid.expect("child pid");

    // V50-062：无 Tokio runtime 的普通 OS 线程 Drop 也必须立即终止子进程。
    std::thread::spawn(move || drop(session))
        .join()
        .expect("os thread drop");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if mesh_execution::process_identity(pid).await.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("OS 线程 Drop 后子进程 PID 必须已终止");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dropping_claude_session_with_frozen_runtime_and_pinned_channel_kills_process_group() {
    let dir = std::env::temp_dir().join(format!("mesh-claude-frozen-drop-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let bin = dir.join("fake-claude");
    let grand_file = dir.join("grand.pid");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--warmup" ]; then exit 0; fi
exec 3<&0
IFS= read -r line
id=${{line#*\"request_id\":\"}}
id=${{id%%\"*}}
/bin/cat <&3 >/dev/null &
echo $! > "{}"
printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$id"
while IFS= read -r _; do :; done
"#,
        grand_file.display()
    );
    std::fs::write(&bin, script).expect("write script");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(
        std::process::Command::new(&bin)
            .arg("--warmup")
            .status()
            .expect("warmup")
            .success()
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build rt");
    let (session, pid, grand_pid, pinned_ch) = rt.block_on(async {
        let spec = SessionLaunchSpec {
            cwd: dir.clone(),
            model: "sonnet".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: PermissionMode::Auto,
            external_id: None,
            mcp_servers: Vec::new(),
            auto_compact: None,
            claude_cache_ttl: None,
            system_prompt: None,
        };
        let (session, _rx) = ClaudeSession::open(
            bin,
            spec,
            Arc::new(ClaudeQuotaCache::default()),
            Arc::new(ClaudeInitCache::default()),
        )
        .expect("open session");
        session.warm_up().await.expect("warm up");
        let pid = session.process_status().await.pid.expect("child pid");
        let grand_pid: u32 = std::fs::read_to_string(&grand_file)
            .expect("read grand pid")
            .trim()
            .parse()
            .expect("parse grand pid");
        // 额外持有 Arc<NdjsonChannel> 阻止 NdjsonChannel::drop 触发；
        // 且退出 block_on 后 runtime 完全冻结，pump_claude 无法运行，仅 ClaudeSession::drop 可杀进程组。
        let pinned = session.state.channel.get().await.expect("pinned channel");
        (session, pid, grand_pid, pinned)
    });

    drop(session);

    let check_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("check rt");
    check_rt
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let root_alive = mesh_execution::process_identity(pid).await.is_some();
                    let grand_alive = mesh_execution::process_identity(grand_pid).await.is_some();
                    if !root_alive && !grand_alive {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
        })
        .expect("frozen runtime 下 Drop 必须同步终止根进程与同组孙进程");
    // 已回收通道再次调 abort_and_kill_sync 必须安全无副作用。
    rt.block_on(async {
        pinned_ch.shutdown().await;
        pinned_ch.abort_and_kill_sync();
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stop_clears_active_channel_so_drop_cannot_signal_stale_channel() {
    let (state, _rx) = crate::claude::conn::ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, _inbound, _peer) = crate::test_support::duplex_ndjson(256);
    state.channel.set(Arc::clone(&ch)).await;
    *state
        .active_channel
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&ch));
    let session = ClaudeSession::from_state(Arc::clone(&state));
    session.stop().await.expect("stop");
    assert!(
        state.abort_channel_sync().is_none(),
        "stop() 后必须清空 active_channel"
    );
    assert!(state.channel.abort_and_kill_sync(false).is_none());
}

#[tokio::test]
async fn dropping_claude_session_on_live_runtime_runs_terminate_with_turn_sigterm_first() {
    let dir = std::env::temp_dir().join(format!("mesh-claude-live-drop-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let bin = dir.join("fake-claude");
    let term_flag = dir.join("got_term");
    let hold_fifo = dir.join("hold.fifo");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--warmup" ]; then exit 0; fi
trap 'echo GOT_TERM > "{}"; exit 0' TERM
IFS= read -r line
id=${{line#*\"request_id\":\"}}
id=${{id%%\"*}}
printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$id"
mkfifo "{}" 2>/dev/null || true
exec 4<>"{}"
read -r _ <&4
"#,
        term_flag.display(),
        hold_fifo.display(),
        hold_fifo.display(),
    );
    std::fs::write(&bin, script).expect("write script");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(
        std::process::Command::new(&bin)
            .arg("--warmup")
            .status()
            .expect("warmup")
            .success()
    );

    let spec = SessionLaunchSpec {
        cwd: dir.clone(),
        model: "sonnet".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        permission: PermissionMode::Auto,
        external_id: None,
        mcp_servers: Vec::new(),
        auto_compact: None,
        claude_cache_ttl: None,
        system_prompt: None,
    };
    let (session, mut rx) = ClaudeSession::open(
        bin,
        spec,
        Arc::new(ClaudeQuotaCache::default()),
        Arc::new(ClaudeInitCache::default()),
    )
    .expect("open session");
    session.warm_up().await.expect("warm up");
    drop(session);

    tokio::time::timeout(Duration::from_secs(3), async {
        while rx.recv().await.is_some() {}
    })
    .await
    .expect("drop 后后台清理必须在有界时间内完成");
    assert!(
        term_flag.is_file(),
        "有 Tokio runtime 时 Drop 必须保留槽位交由 terminate_with_turn 先发 SIGTERM"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn claude_cache_ttl_injects_process_env_and_settings_without_touching_global() {
    use mesh_protocol::{ClaudeCacheTtl, ClaudeCacheTtlConfig};
    use serde_json::Value;

    let cases = [
        (
            "main",
            ClaudeCacheTtlConfig {
                main: ClaudeCacheTtl::OneHour,
                subagent: ClaudeCacheTtl::FiveMin,
            },
            Some("1h"),
            Some("5m"),
        ),
        (
            "child",
            ClaudeCacheTtlConfig {
                main: ClaudeCacheTtl::FiveMin,
                subagent: ClaudeCacheTtl::FiveMin,
            },
            Some("5m"),
            Some("5m"),
        ),
        (
            "auto",
            ClaudeCacheTtlConfig {
                main: ClaudeCacheTtl::Auto,
                subagent: ClaudeCacheTtl::Auto,
            },
            None,
            None,
        ),
    ];

    for (tag, cfg, want_main, want_sub) in cases {
        let dir =
            std::env::temp_dir().join(format!("mesh-claude-ttl-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let args_log = dir.join("args.log");
        let env_log = dir.join("env.log");
        let bin = dir.join("fake-claude.sh");
        let script = format!(
            "#!/bin/sh\n\
printf '%s\\n' \"$@\" > \"{}\"\n\
printf 'MAIN=%s\\nSUB=%s\\n' \"${{CLAUDE_CODE_PROMPT_CACHE_TTL:-}}\" \"${{CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL:-}}\" > \"{}\"\n\
while IFS= read -r line; do\n\
  case \"$line\" in\n\
    *'\"subtype\":\"initialize\"'*)\n\
      id=$(printf '%s' \"$line\" | sed -n 's/.*\"request_id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
      printf '{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"%s\",\"response\":{{}}}}}}\\n' \"$id\"\n\
      ;;\n\
  esac\n\
done\n",
            args_log.display(),
            env_log.display()
        );
        std::fs::write(&bin, script).expect("write script");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let spec = SessionLaunchSpec {
            cwd: dir.clone(),
            model: "sonnet".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: PermissionMode::Auto,
            external_id: None,
            mcp_servers: Vec::new(),
            auto_compact: None,
            claude_cache_ttl: Some(cfg),
            system_prompt: None,
        };
        let (session, _rx) = ClaudeSession::open(
            bin,
            spec,
            Arc::new(ClaudeQuotaCache::default()),
            Arc::new(ClaudeInitCache::default()),
        )
        .expect("open session");
        session.warm_up().await.expect("warm up");
        session.stop().await.expect("stop");

        let env_text = std::fs::read_to_string(&env_log).expect("read env");
        assert!(
            env_text.contains(&format!("MAIN={}\n", want_main.unwrap_or(""))),
            "{tag}: env={env_text}"
        );
        assert!(
            env_text.contains(&format!("SUB={}\n", want_sub.unwrap_or(""))),
            "{tag}: env={env_text}"
        );
        let args: Vec<String> = std::fs::read_to_string(&args_log)
            .expect("read args")
            .lines()
            .map(str::to_owned)
            .collect();
        let settings_idx = args
            .iter()
            .position(|a| a == "--settings")
            .expect("应包含 --settings");
        let parsed: Value =
            serde_json::from_str(&args[settings_idx + 1]).expect("合法 --settings JSON");
        assert_eq!(
            parsed.get("promptCacheTtl").and_then(Value::as_str),
            want_main,
            "{tag}: settings={parsed}"
        );
        assert_eq!(
            parsed.get("subagentPromptCacheTtl").and_then(Value::as_str),
            want_sub,
            "{tag}: settings={parsed}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

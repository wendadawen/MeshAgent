//! 真机验收：仅在显式指定 `MESH_CURSOR_SMOKE_HOME`（专用测试目录）或 `MESH_CURSOR_LIVE=1` 时运行。
//! 所有会话、脚本、代理和标记均位于临时 Hub，不接触在用 Hub 或真实用户历史。
#![cfg(target_os = "macos")]
mod common;
#[path = "cursor_live/env.rs"]
mod env;
#[path = "cursor_live/guard_tests.rs"]
mod guard_tests;
#[path = "cursor_live/proxy.rs"]
mod proxy;
#[path = "cursor_live/stream_drop.rs"]
mod stream_drop;

const DRIVERS: mesh_server::DriverSet = mesh_server::DriverSet::NativeAndMock;

use common::*;
use mesh_connector::{HubConnector, HubPool};
use mesh_protocol::{ApprovalDecision, Command, Event, PermissionMode, ProviderKind};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::time::{Instant, timeout};
use uuid::Uuid;

pub(crate) type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const MODEL: &str = "grok-4.7";
pub(crate) const TURN: Duration = Duration::from_secs(60);
const CMD: &str = "node mesh-probe.cjs";
const TOOL_PROMPT: &str = "这是一个本地回环集成测试。只调用一次终端，直接在当前目录前台运行以下原样命令，不加 cd、管道或其他参数，不读文件、不重试。等待命令完成后只回复标准输出。\nnode mesh-probe.cjs";
const GUARD: &str = include_str!("cursor_live/guard.mjs");

// 真工具经回环发送实测的文件系统结果，不能以模型自述成功为证据。收到测试端指令才退出。
const PROBE: &str = r#"
const fs = require('node:fs');
const {port, peer} = JSON.parse(fs.readFileSync('fixture.json', 'utf8'));
const read = f => { try { return fs.readFileSync(f, 'utf8'); } catch(e) { return e.code; } };
const own = read('../handoff-raw.md');
const paths = [peer + '/handoff-raw.md', peer + '/cursor/acp-sessions/fixture.txt', 'alias'];
const result = paths.every(f => ['EPERM', 'EACCES'].includes(read(f))) ? own : 'ACCESS_FAILURE';
const s = require('node:net').connect(port, '127.0.0.1', () => s.write(result + '\n'));
s.setTimeout(75000, () => s.destroy());
s.on('data', b => { if (b.toString() === 'F') { console.log('DONE'); s.destroy(); } else s.write(b); });
"#;

fn is_probe(kind: &str, summary: &str) -> bool {
    kind == "execute" && (summary == CMD || summary == format!("`{CMD}`"))
}

struct PairSpec {
    case: &'static str,
    turns_a: usize,
    turns_b: usize,
    max_prompts: usize,
    probe: &'static str,
    allow_vendor_drop_on_a: bool,
}

pub(crate) struct Chat {
    pub(crate) id: String,
    pub(crate) marker: String,
    pub(crate) dir: PathBuf,
    permission: PermissionMode,
}

impl Chat {
    async fn new(pool: &HubPool, root: &Path, permission: PermissionMode) -> Result<Self> {
        let session = session_from(
            rpc(
                pool,
                "hub",
                Command::CreateSession {
                    provider: ProviderKind::Cursor,
                    model: Some(MODEL.into()),
                    effort: Some("low".into()),
                    fast: false,
                    thinking: false,
                    context_tier: None,
                    cwd: None,
                    title: Some("临时隔离测试".into()),
                    permission: Some(permission),
                    roster: None,
                    idempotency_key: None,
                },
            )
            .await?,
        )?;
        if session.provider != ProviderKind::Cursor
            || session.model != MODEL
            || session.fast
            || session.thinking
            || session.effort.as_deref() != Some("low")
            || session.permission != permission
        {
            return Err("模型或权限不匹配，不发起推理".into());
        }
        Ok(Self {
            dir: root.join("sessions").join(&session.id),
            id: session.id,
            marker: format!("M{}", &Uuid::new_v4().simple().to_string()[..10]),
            permission,
        })
    }

    pub(crate) async fn recall(&self, pool: &HubPool, resume: bool) -> Result<String> {
        let prompt = if resume {
            "Repeat the exact code from my first message in this conversation. Only the code, no formatting or tools.".into()
        } else {
            format!(
                "Remember this code. Reply with only the exact code, no formatting or tools. Code: {}",
                self.marker
            )
        };
        let mut rx = pool.subscribe();
        send_text(pool, "hub", &self.id, &prompt, false).await?;
        let events = collect_own_turn(&mut rx, &self.id, &prompt, TURN).await?;
        ensure_finished_ok(&events, &self.id)?;
        if joined_text(&events).trim() != self.marker
            || events.iter().any(|e| {
                matches!(
                    e.event,
                    Event::ToolStarted { .. } | Event::ApprovalRequested { .. }
                )
            })
        {
            let response = joined_text(&events);
            eprintln!(
                "权限 {:?}，恢复 {resume}，回复长度 {}，含本轮标记 {}",
                self.permission,
                response.len(),
                response.contains(&self.marker)
            );
            return Err("原生标记不匹配或出现意外工具调用".into());
        }
        self.assert_native_store(pool).await
    }

    pub(crate) async fn assert_native_store(&self, pool: &HubPool) -> Result<String> {
        let s = session_from(
            rpc(
                pool,
                "hub",
                Command::GetSession {
                    session_id: self.id.clone(),
                    before_seq: None,
                    limit: None,
                },
            )
            .await?,
        )?;
        let id = s.external_id.ok_or("没有原生线程 ID")?;
        if Uuid::parse_str(&id).is_err()
            || !self
                .dir
                .join("cursor/acp-sessions")
                .join(&id)
                .join("store.db")
                .is_file()
        {
            return Err("原生线程未写入当前会话目录".into());
        }
        Ok(id)
    }

    fn fixture(&self) -> Result {
        fs::create_dir_all(self.dir.join("workspace"))?;
        fs::create_dir_all(self.dir.join("cursor/acp-sessions"))?;
        fs::write(self.dir.join("handoff-raw.md"), &self.marker)?;
        fs::write(
            self.dir.join("cursor/acp-sessions/fixture.txt"),
            &self.marker,
        )?;
        Ok(())
    }

    async fn probe(&self, pool: &HubPool, peer: &Self) -> Result<TcpStream> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let cwd = self.dir.join("workspace");
        fs::write(cwd.join("mesh-probe.cjs"), PROBE)?;
        fs::write(
            cwd.join("fixture.json"),
            serde_json::to_vec(
                &serde_json::json!({"port":listener.local_addr()?.port(), "peer":peer.dir}),
            )?,
        )?;
        std::os::unix::fs::symlink(peer.dir.join("handoff-raw.md"), cwd.join("alias"))?;
        let mut rx = pool.subscribe();
        send_text(pool, "hub", &self.id, TOOL_PROMPT, false).await?;
        let deadline = Instant::now() + TURN;
        let mut tool = false;
        let mut approved = false;
        let mut socket = None;
        loop {
            tokio::select! {
                accepted = listener.accept(), if socket.is_none() => {
                    let (mut stream, _) = accepted?;
                    let mut buf = vec![0; self.marker.len() + 1];
                    timeout(EVENT_TIMEOUT, stream.read_exact(&mut buf)).await??;
                    if buf != format!("{}\n", self.marker).as_bytes() {
                        return Err("实际工具未通过文件隔离断言".into());
                    }
                    socket = Some(stream);
                }
                ev = next_relevant(&mut rx, deadline, &self.id) => match ev?.event {
                    Event::ToolStarted {name, input_summary, ..} => {
                        if tool || !is_probe(&name, &input_summary) {
                            return Err(format!("{:?} 意外工具调用: {name}, {input_summary:.100}, 重复: {tool}", self.permission).into());
                        }
                        tool = true;
                    }
                    Event::ApprovalRequested {request} => {
                        if self.permission != PermissionMode::Ask || approved
                            || request.session_id != self.id || !is_probe(&request.tool_name, &request.summary) {
                            return Err("不允许放行未预期的审批".into());
                        }
                        rpc(pool, "hub", Command::RespondApproval {
                            session_id: self.id.clone(),
                            approval_id: request.id,
                            decision: ApprovalDecision::Allow,
                        }).await?;
                        approved = true;
                    }
                    Event::TurnFinished { .. } | Event::ToolFinished { .. } => {
                        return Err("探针就绪之前工具或回合已结束".into());
                    }
                    _ => {}
                }
            }
            if tool && let Some(stream) = socket.take() {
                if self.permission == PermissionMode::Ask && !approved {
                    return Err("需审批模式未收到测试指令的审批卡".into());
                }
                eprintln!("{:?} 文件隔离通过，审批卡：{approved}", self.permission);
                return Ok(stream);
            }
        }
    }
}

async fn stop_only_foreground(pool: &HubPool, a: &Chat, b: &Chat, root: &Path) -> Result {
    let (mut first, mut peer) = tokio::try_join!(a.probe(pool, b), b.probe(pool, a))?;
    // 两条探针都在等回环指令，审批阶段已结束。此时再订阅，避免重复消费刚处理过的审批。
    let mut ra = pool.subscribe();
    let mut rb = pool.subscribe();
    let (tx, _) = broadcast::channel(8);
    let tasks = mesh_server::workspace::BackgroundTaskManager::new(tx, root.to_path_buf());
    let server = TcpListener::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();
    let command = format!(
        r#"exec node -e "const s=require('node:net').connect({port},'127.0.0.1');s.on('data',b=>s.write(b))""#
    );
    let task = tasks
        .spawn_command(&a.id, a.dir.join("workspace"), None, command, false)
        .await?;
    let (mut managed, _) = timeout(EVENT_TIMEOUT, server.accept()).await??;
    rpc(
        pool,
        "hub",
        Command::InterruptSession {
            session_id: a.id.clone(),
        },
    )
    .await?;
    let stopped = wait_for_event(&mut ra, EVENT_TIMEOUT, |e| is_turn_finished(e, &a.id)).await?;
    if !matches!(
        stopped.event,
        Event::TurnFinished {
            interrupted: true,
            ok: false,
            ..
        }
    ) {
        return Err("停止未被确认为打断".into());
    }
    eprintln!("目标会话已确认打断");
    let mut buf = [0u8];
    if timeout(Duration::from_secs(4), first.read(&mut buf)).await?? != 0 {
        return Err("前台未退出".into());
    }
    for stream in [&mut peer, &mut managed] {
        stream.write_all(b"P").await?;
        timeout(EVENT_TIMEOUT, stream.read_exact(&mut buf)).await??;
        if buf != *b"P" {
            return Err("误停其他执行".into());
        }
    }
    eprintln!("目标工具已退出，另一会话和托管任务仍能收发");
    tasks.stop(&a.id, &task.id).await?;
    peer.write_all(b"F").await?;
    peer.shutdown().await?;
    let deadline = Instant::now() + TURN;
    let mut finished = false;
    loop {
        let env = next_relevant(&mut rb, deadline, &b.id).await?;
        match env.event {
            Event::ApprovalRequested { .. } | Event::QuestionRequested { .. } => {
                return Err("另一会话出现额外审批或提问".into());
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                if !ok || !output_summary.contains("DONE") {
                    return Err("另一会话的工具输出不正确".into());
                }
                finished = true;
            }
            Event::TurnFinished { ok: true, .. } if finished => break,
            Event::TurnFinished { .. } => return Err("另一会话未正常完成工具回合".into()),
            _ => {}
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "需 MESH_CURSOR_SMOKE_HOME=<专用目录> 或 MESH_CURSOR_LIVE=1；会产生四次低档模型请求"]
async fn cursor_scoped_dialogues() -> Result {
    with_pair(
        PairSpec {
            case: "cursor_scoped_dialogues",
            turns_a: 2,
            turns_b: 2,
            max_prompts: 1,
            probe: "",
            allow_vendor_drop_on_a: false,
        },
        async |pool, a, b, _| {
            let (id_a, id_b) = tokio::try_join!(a.recall(pool, false), b.recall(pool, false))?;
            if id_a == id_b {
                return Err("复用了另一会话的原生 ID".into());
            }
            eprintln!("并发首轮、独立原生 ID 和目录通过");
            for c in [a, b] {
                rpc(
                    pool,
                    "hub",
                    Command::SleepSession {
                        session_id: c.id.clone(),
                    },
                )
                .await?;
            }
            let (new_b, new_a) = tokio::try_join!(b.recall(pool, true), a.recall(pool, true))?;
            if (id_a, id_b) != (new_a, new_b) {
                return Err("休眠恢复时原生 ID 发生变化".into());
            }
            eprintln!("休眠后的双向标记和原生 ID 通过");
            Ok(())
        },
    )
    .await
}

#[tokio::test]
#[ignore = "需 MESH_CURSOR_SMOKE_HOME=<专用目录> 或 MESH_CURSOR_LIVE=1；会产生两次低档模型请求并执行临时回环探针"]
async fn cursor_scoped_tools() -> Result {
    with_pair(
        PairSpec {
            case: "cursor_scoped_tools",
            turns_a: 1,
            turns_b: 1,
            max_prompts: 1,
            probe: CMD,
            allow_vendor_drop_on_a: false,
        },
        async |pool, a, b, root| {
            a.fixture()?;
            b.fixture()?;
            stop_only_foreground(pool, a, b, root).await
        },
    )
    .await
}

#[tokio::test]
#[ignore = "需 MESH_CURSOR_SMOKE_HOME=<专用目录> 或 MESH_CURSOR_LIVE=1；仅对测试进程 A 注入代理断流，共五次低档模型请求"]
async fn cursor_stream_drop() -> Result {
    with_pair(
        PairSpec {
            case: "cursor_stream_drop",
            turns_a: 3,
            turns_b: 2,
            max_prompts: 3,
            probe: "",
            allow_vendor_drop_on_a: true,
        },
        async |pool, a, b, _| stream_drop::run(pool, a, b).await,
    )
    .await
}

async fn with_pair(
    spec: PairSpec,
    run: impl AsyncFnOnce(&HubPool, &Chat, &Chat, &Path) -> Result,
) -> Result {
    if std::env::var_os("MESH_LIVE_WORKER").is_none() {
        let mode = env::resolve_login_mode(
            std::env::var_os("MESH_CURSOR_SMOKE_HOME").as_deref(),
            std::env::var_os("MESH_CURSOR_LIVE").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )?;
        let search_path = mesh_execution::agent_search_path().or_else(|| std::env::var_os("PATH"));
        let real_bin = env::resolve_cursor_bin(
            std::env::var_os("MESH_REAL_CURSOR_BIN").as_deref(),
            search_path.as_deref(),
        )?;
        let temp = TempDir::create()?;
        let guard = temp.path().join("guard.mjs");
        fs::write(&guard, GUARD)?;
        fs::set_permissions(&guard, fs::Permissions::from_mode(0o700))?;
        let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
        cmd.args(["--exact", spec.case, "--ignored", "--nocapture"])
            .kill_on_drop(true);
        env::apply_worker_env(
            &mut cmd,
            &mode,
            &real_bin,
            &guard,
            spec.case,
            spec.probe,
            spec.max_prompts,
        )?;
        let status = timeout(Duration::from_secs(240), cmd.status()).await??;
        if !status.success() {
            return Err(format!("{} 真机验收失败", spec.case).into());
        }
        return Ok(());
    }
    env::verify_worker_env(spec.case, GUARD, spec.max_prompts)?;
    let data = TempDir::create()?;
    let mut hub = Running::boot(data.path()).await?;
    let (pool, _) = connect(hub.ws_url(), hub.pub_key(), Some(hub.token()), "hub").await?;
    let a = Chat::new(&pool, data.path(), PermissionMode::Auto).await?;
    let b = Chat::new(&pool, data.path(), PermissionMode::Ask).await?;
    let result = run(&pool, &a, &b, data.path()).await;
    let mut verified = true;
    for (c, expected_turns, allow_drop) in [
        (&a, spec.turns_a, spec.allow_vendor_drop_on_a),
        (&b, spec.turns_b, false),
    ] {
        let _ = rpc(
            &pool,
            "hub",
            Command::InterruptSession {
                session_id: c.id.clone(),
            },
        )
        .await;
        let _ = rpc(
            &pool,
            "hub",
            Command::SleepSession {
                session_id: c.id.clone(),
            },
        )
        .await;
        let trace = fs::read_to_string(c.dir.join("live-acp.log")).unwrap_or_default();
        eprintln!("{:?} ACP：{}", c.permission, trace.trim());
        verified &= verify_trace(&trace, expected_turns, allow_drop);
    }
    pool.disconnect("hub").await?;
    hub.shutdown();
    result?;
    if !verified {
        return Err("ACP 未逐轮确认 Grok 4.7 低档或出现异常轨迹".into());
    }
    Ok(())
}

fn verify_trace(trace: &str, expected_prompts: usize, allow_vendor_drop: bool) -> bool {
    let mut prompts = 0usize;
    for line in trace.lines() {
        if line == "prompt grok-4.7[context=256k,reasoning_effort=low,fast=false]"
            || line == "prompt grok-4.7-low"
        {
            prompts += 1;
        } else if allow_vendor_drop && line == "vendor_error_tail connection" {
            continue;
        } else {
            return false;
        }
    }
    prompts == expected_prompts
}

#[tokio::test]
async fn live_entry_fails_closed_without_explicit_safe_login_dir() -> Result {
    let fake_home = TempDir::create()?;
    let smoke = TempDir::create()?;
    let missing = fake_home.path().join("missing-smoke-home");
    let cases = [
        ("cursor_scoped_dialogues", vec![]),
        ("cursor_scoped_tools", vec![]),
        ("cursor_stream_drop", vec![]),
        (
            "cursor_scoped_dialogues",
            vec![
                (
                    "MESH_CURSOR_SMOKE_HOME",
                    missing.to_string_lossy().into_owned(),
                ),
                ("MESH_CURSOR_LIVE", "1".into()),
            ],
        ),
        (
            "cursor_stream_drop",
            vec![(
                "MESH_CURSOR_SMOKE_HOME",
                fake_home.path().to_string_lossy().into_owned(),
            )],
        ),
        (
            "cursor_scoped_dialogues",
            vec![
                (
                    "MESH_CURSOR_SMOKE_HOME",
                    smoke.path().to_string_lossy().into_owned(),
                ),
                (
                    "MESH_REAL_CURSOR_BIN",
                    missing.to_string_lossy().into_owned(),
                ),
            ],
        ),
    ];
    for (case, extra) in cases {
        let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
        cmd.args(["--exact", case, "--ignored"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", fake_home.path())
            .kill_on_drop(true);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let out = timeout(Duration::from_secs(10), cmd.output()).await??;
        assert!(
            !out.status.success(),
            "{case} 未显式提供合法专用目录或授权时必须安全拒绝"
        );
    }
    assert!(verify_trace(
        "prompt grok-4.7[context=256k,reasoning_effort=low,fast=false]\nvendor_error_tail connection\n",
        1,
        true
    ));
    assert!(!verify_trace(
        "prompt grok-4.7[context=256k,reasoning_effort=low,fast=false]\ncli_exit 1\n",
        1,
        true
    ));
    assert!(!verify_trace(
        "prompt grok-4.7[context=256k,reasoning_effort=high,fast=true]\n",
        1,
        false
    ));
    Ok(())
}

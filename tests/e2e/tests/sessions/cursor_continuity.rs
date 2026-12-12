//! 真实 Hub 连接一个本地模拟 ACP 子进程，不调用真实 CLI 或用户账号。
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use crate::common::*;
use mesh_connector::{HubConnector, HubEvent, HubPool};
use mesh_protocol::{Command, ErrorCode, Event, EventEnvelope, PermissionMode, ProviderKind};
use tokio::sync::broadcast;

// 模拟 Cursor 的协议行为：连接失败只产生一帧正文，随后仍返回正常 end_turn。
const STUB: &str = r#"#!/usr/bin/env node
if (process.argv.at(-1) !== 'acp') process.exit(0);
if (process.argv.includes('disabled')) process.exit(1);
let permission, pending, cancelLate, latePermOutcome = '';
const fs = require('node:fs');
const send = value => console.log(JSON.stringify({jsonrpc:'2.0', ...value}));
const upd = (sessionId, u) => send({method:'session/update', params:{sessionId, update:u}});
const update = (sessionId, text) => upd(sessionId, {sessionUpdate:'agent_message_chunk', content:{type:'text', text}});
const perm = (reqId, sessionId) => send({method:'session/request_permission', id:reqId, params:{
  sessionId, toolCall:{toolCallId:'t',title:'审批'}, options:[{optionId:'allow',kind:'allow_once',name:'同意'}]}});
if (fs.existsSync('fail-once')) { fs.unlinkSync('fail-once'); process.exit(1); }
require('node:readline').createInterface({input:process.stdin}).on('line', line => {
  const frame = JSON.parse(line);
  const {id,method,params:p} = frame;
  if (id === 'late-perm' && !method) { latePermOutcome = frame.result.outcome.outcome; return; }
  if (id === 'permission-quote' && !method) return send({id:permission.id,result:{stopReason:'end_turn'}});
  if (id === 'permission' && !method) {
    update(permission.sessionId, frame.result.outcome.outcome);
    return send({id:permission.id,result:{stopReason:'end_turn'}});
  }
  if (method === 'session/cancel' && pending !== undefined) {
    if (cancelLate) { update(cancelLate, '打断后迟到正文'); perm('late-perm', cancelLate); cancelLate = null; }
    send({id:pending,result:{stopReason:'cancelled'}});
    pending = undefined;
    return;
  }
  if (!method || id === undefined) return;
  let result = {};
  if (method === 'session/new') result = {sessionId:'mock-' + process.pid};
  if (method === 'session/load') {
    update(p.sessionId, '加载时回放的历史');
    update(p.sessionId, '\n\nError: RetriableError: Connection stalled');
    if (require('node:fs').existsSync('mismatched-id')) result={sessionId:'not-the-resumed-thread'};
  }
  if (method === 'session/prompt') {
    const text = p.prompt[0].text;
    const failure = '\n\nError: RetriableError: Connection stalled';
    if (text.startsWith('提前脱离:')) {
      // 工具就绪后通过中间进程通知 ACP。只有测试端收到 ToolStarted 并发 D 才让中间进程退出。
      const port = Number(text.split(':')[1]);
      const tool = `const parent = process.ppid;
        const s = require('node:net').connect(${port},'127.0.0.1',()=>process.send('ready'));
        s.on('data', b=>b.toString()==='D' ? process.send('detach') : s.write(process.ppid===parent?'N':'Y'));
        s.on('close',()=>process.exit());s.on('error',()=>process.exit());`;
      const wrapper = `const child = require('node:child_process').spawn(process.execPath,
        ['-e',process.argv[1]], {detached:true,stdio:['ignore','ignore','ignore','ipc']});
        child.on('message', m=>m==='ready' ? console.log('ready') : process.exit());
        child.on('exit',()=>process.exit(1));`;
      // 测试端确认思考、正文均已到达后才放行，确保首帧采样不可能看见工具。
      send({method:'session/update',params:{sessionId:p.sessionId,update:{
        sessionUpdate:'agent_thought_chunk',content:{type:'text',text:'准备启动工具'}
      }}});
      update(p.sessionId,'即将执行');
      const gate = require('node:net').connect(port,'127.0.0.1');
      const report = (sessionUpdate,status)=>send({method:'session/update', params:{sessionId:p.sessionId,
        update:{sessionUpdate,status,kind:'execute',toolCallId:'wrapper'}}});
      gate.once('data',()=>{
        gate.end();
        const parent = require('node:child_process').spawn(process.execPath, ['-e',wrapper,tool],
          {stdio:['ignore','pipe','ignore']});
        parent.stdout.once('data',()=>report('tool_call','in_progress'));
        parent.once('exit',code=>report('tool_call_update',code===0?'completed':'failed'));
      });
      pending = id;
      return;
    } else if (text.startsWith('独立进程组:') || text.startsWith('常驻进程:')) {
      // 真实工具另建进程组。ACP 确认取消，但故意不回收这个工具。
      const port = Number(text.split(':')[1]);
      const script = `const s=require('node:net').connect(${port},'127.0.0.1');
        s.on('data', b=>s.write(b));s.on('error',()=>process.exit());`;
      require('node:child_process').spawn(process.execPath, ['-e',script], {stdio:'ignore', detached:true}).unref();
      if (text.startsWith('常驻进程:')) return send({id,result:{stopReason:'end_turn'}});
      pending = id;
      return;
    } else if (text === '验证文件边界') {
      // 第二层由 CLI 启动的真实工具，直接尝试读取会话外数据，不能依赖模型遵循指令。
      const probe = `
        const fs = require('node:fs'), path = require('node:path');
        const files = JSON.parse(fs.readFileSync('probe.json', 'utf8'));
        const read = f => { try { fs.readFileSync(f); return true; } catch (e) { return e.code; } };
        const blocked = files.filter(f => !['EPERM','EACCES'].includes(read(f)));
        fs.writeFileSync('allowed.txt','工具工作区');
        const msg = [fs.readFileSync('../handoff-raw.md','utf8'), fs.readFileSync('allowed.txt','utf8')];
        process.stdout.write(blocked.length ? '未隔离：' + blocked.join(',') : msg.join('/'));
      `;
      const outcome = require('node:child_process').spawnSync(process.execPath, ['-e', probe], {encoding:'utf8'});
      update(p.sessionId, outcome.stdout || outcome.stderr || '测试进程失败');
    } else if (text === '仅此会话的未完成请求') {
      update(p.sessionId, failure);
    } else if (text === '已执行工具后断流') {
      send({method:'session/update',params:{sessionId:p.sessionId,update:{
        sessionUpdate:'tool_call_update', toolCallId:'build', kind:'execute',
        status:'completed', rawOutput:'已生成测试产物-42'
      }}});
      update(p.sessionId, failure);
    } else if (text === '其他会话申请' || text === '本会话申请') {
      permission = {id,sessionId:p.sessionId};
      return perm('permission', text === '本会话申请' ? p.sessionId : 'another-session');
    } else if (text === '解释这个错误') {
      update(p.sessionId, failure);
      update(p.sessionId, ' 是一个错误示例');
    } else if (text === '部分正文后断流') {
      update(p.sessionId, '已输出前半段');
      update(p.sessionId, failure);
      upd(p.sessionId, {sessionUpdate:'usage_update',used:128,size:1024});
    } else if (text === '多形态引用错误') {
      upd(p.sessionId, {sessionUpdate:'agent_thought_chunk',content:{type:'text',text:failure}});
      upd(p.sessionId, {sessionUpdate:'tool_call_update',toolCallId:'q',kind:'execute',status:'completed',rawOutput:failure});
      update(p.sessionId, '说明：' + failure);
      update(p.sessionId, failure);
      permission = {id,sessionId:p.sessionId};
      return perm('permission-quote', p.sessionId);
    } else if (text === '断流后异会话审批') {
      update(p.sessionId, failure);
      permission = {id,sessionId:p.sessionId};
      return perm('permission-quote', 'another-session');
    } else if (text === '断流后RPC错误') {
      update(p.sessionId, failure);
      return send({id,error:{code:-32000,message:'internal'}});
    } else if (text === '断流后立即退出') {
      update(p.sessionId, failure);
      send({id,result:{stopReason:'end_turn'}});
      process.exit(0);
    } else if (text === '错误帧后打断') {
      update(p.sessionId, failure);
      upd(p.sessionId, {sessionUpdate:'usage_update',used:77,size:1024});
      pending = id;
      cancelLate = p.sessionId;
      return;
    } else if (text === '确认迟到审批已取消') {
      update(p.sessionId, latePermOutcome);
    } else {
      update('another-session', '不属于当前会话的消息');
      update(p.sessionId, text);
    }
    result = {stopReason:'end_turn'};
  }
  send({id,result});
});
"#;

async fn create_cursor(pool: &HubPool) -> Result<String, String> {
    let cmd = Command::CreateSession {
        provider: ProviderKind::Cursor,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd: None,
        title: None,
        permission: Some(PermissionMode::Auto),
        roster: None,
        idempotency_key: None,
    };
    Ok(session_from(rpc(pool, "hub", cmd).await?)?.id)
}

fn has_conn_err(evs: &[EventEnvelope], detail: Option<&str>) -> bool {
    evs.iter().any(|e| {
        matches!(
            &e.event,
            Event::TurnFinished { ok: false, interrupted: false, error: Some(err), .. }
                if err.code == ErrorCode::AgentConnection
                    && detail.is_none_or(|d| err.detail.contains(d))
        )
    })
}

async fn turn(
    pool: &HubPool,
    rx: &mut broadcast::Receiver<HubEvent>,
    sid: &str,
    text: &str,
) -> Result<Vec<EventEnvelope>, String> {
    send_text(pool, "hub", sid, text, false).await?;
    collect_own_turn(rx, sid, text, EVENT_TIMEOUT).await
}

#[tokio::test]
async fn cursor_continuity() -> Result<(), Box<dyn std::error::Error>> {
    // 仅给测试子进程设置 CLI 路径，不改测试运行器或其他并行用例的环境。
    if std::env::var_os("MESH_TEST_ACP_WORKER").is_none() {
        let home = TempDir::create()?;
        let stub = home.path().join("cursor-mock");
        std::fs::write(&stub, STUB)?;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700))?;
        return crate::run_worker(
            "cursor_continuity::cursor_continuity",
            Duration::from_secs(55),
            tokio::process::Command::new(std::env::current_exe()?)
                .env_remove("MESHAGENT_HOME")
                .env("HOME", home.path())
                .env("MESHAGENT_CURSOR_BIN", &stub)
                .env("MESH_TEST_ACP_WORKER", "1"),
        )
        .await;
    }

    let data = TempDir::create()?;
    let mut hub = Running::boot(data.path()).await?;
    let (pool, mut events) = connect(hub.ws_url(), hub.pub_key(), Some(hub.token()), "hub").await?;
    let a = create_cursor(&pool).await?;
    let b = create_cursor(&pool).await?;
    let original = "仅此会话的未完成请求";
    let failed = turn(&pool, &mut events, &a, original).await?;
    assert!(has_conn_err(&failed, None), "连接失败不能被 end_turn 掩盖");
    assert!(joined_text(&failed).is_empty(), "故障帧不能当作模型答复");
    let other = turn(&pool, &mut events, &b, "来自另一个任务").await?;
    assert_eq!(joined_text(&other), "来自另一个任务");
    #[cfg(target_os = "macos")]
    verify_files(data.path(), &pool, &mut events, &a, &b).await?;
    let sleep = session_from(
        rpc(
            &pool,
            "hub",
            Command::SleepSession {
                session_id: a.clone(),
            },
        )
        .await?,
    )?;
    let wake = session_from(
        rpc(
            &pool,
            "hub",
            Command::WakeSession {
                session_id: a.clone(),
            },
        )
        .await?,
    )?;
    assert!(sleep.external_id.is_some());
    assert_eq!(sleep.external_id, wake.external_id);
    let recovered = joined_text(&turn(&pool, &mut events, &a, "继续").await?);
    assert!(
        recovered.contains(original),
        "原生 ID 存在也必须补回未完成请求"
    );
    assert!(recovered.ends_with("[用户最新消息]\n继续"));
    assert!(!recovered.contains("来自另一个任务"));
    assert!(!recovered.contains("不属于当前会话的消息"));
    assert_eq!(
        joined_text(&turn(&pool, &mut events, &a, "下一轮").await?),
        "下一轮"
    );
    for (prompt, expected) in [
        ("解释这个错误", "Connection stalled 是一个错误示例"),
        (
            "多形态引用错误",
            "说明：\n\nError: RetriableError: Connection stalled",
        ),
    ] {
        let quoted = turn(&pool, &mut events, &a, prompt).await?;
        assert!(joined_text(&quoted).contains(expected), "{prompt}");
        assert!(
            quoted.iter().any(|e| matches!(
                e.event,
                Event::TurnFinished {
                    ok: true,
                    error: None,
                    ..
                }
            )),
            "{prompt}"
        );
    }
    let a_ws = data.path().join("sessions").join(&a).join("workspace");
    for (prompt, partial_text, follow_up) in [
        ("部分正文后断流", "已输出前半段", "接续部分正文"),
        ("断流后异会话审批", "", "接续异会话审批"),
        ("断流后RPC错误", "", "接续RPC错误"),
        ("断流后立即退出", "", "退出后重连继续"),
    ] {
        let evs = turn(&pool, &mut events, &a, prompt).await?;
        assert_eq!(joined_text(&evs), partial_text, "{prompt}");
        assert!(has_conn_err(&evs, Some("Connection stalled")), "{prompt}");
        if prompt == "断流后立即退出" {
            std::fs::write(a_ws.join("fail-once"), "1")?;
            assert!(has_conn_err(
                &turn(&pool, &mut events, &a, "建连失败保留输入").await?,
                None
            ));
        }
        let rec = joined_text(&turn(&pool, &mut events, &a, follow_up).await?);
        assert!(
            rec.contains(prompt) && rec.contains(partial_text),
            "{prompt}"
        );
        assert!(prompt != "断流后立即退出" || rec.contains("建连失败保留输入"));
    }
    send_text(&pool, "hub", &a, "错误帧后打断", false).await?;
    wait_for_event(&mut events, EVENT_TIMEOUT, |e| {
        e.session_id.as_deref() == Some(&a)
            && matches!(e.event, Event::ContextUpdated { used: 77, .. })
    })
    .await?;
    rpc(
        &pool,
        "hub",
        Command::InterruptSession {
            session_id: a.clone(),
        },
    )
    .await?;
    let mut cancelled = Vec::new();
    while !cancelled.last().is_some_and(|e| is_turn_finished(e, &a)) {
        cancelled.push(
            wait_for_event(&mut events, EVENT_TIMEOUT, |e| {
                e.session_id.as_deref() == Some(&a)
            })
            .await?,
        );
    }
    assert!(joined_text(&cancelled).is_empty());
    assert!(
        !cancelled
            .iter()
            .any(|e| matches!(e.event, Event::ApprovalRequested { .. }))
    );
    assert!(cancelled.iter().any(|e| matches!(
        e.event,
        Event::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            ..
        }
    )));
    for (message, expected) in [
        ("确认迟到审批已取消", "cancelled"),
        ("其他会话申请", "cancelled"),
        ("本会话申请", "selected"),
    ] {
        assert_eq!(
            joined_text(&turn(&pool, &mut events, &a, message).await?),
            expected
        );
    }

    // 同一热进程续聊也要补回断点，不靠匹配“继续”关键词。
    turn(&pool, &mut events, &b, original).await?;
    let recovery = joined_text(&turn(&pool, &mut events, &b, "接着刚才的要求做").await?);
    assert!(recovery.contains(original));
    assert!(!recovery.contains("来自另一个任务"));

    // 已发生过工具操作时，重启后带回本轮执行凭据，不重新发起旧操作。
    let partial = turn(&pool, &mut events, &a, "已执行工具后断流").await?;
    assert!(
        partial
            .iter()
            .any(|e| matches!(e.event, Event::ToolFinished { ok: true, .. }))
    );
    pool.disconnect("hub").await?;
    hub.shutdown();
    let restarted = Running::restart(data.path(), hub.token().into()).await?;
    let (pool, mut events) = connect(
        restarted.ws_url(),
        restarted.pub_key(),
        Some(restarted.token()),
        "hub",
    )
    .await?;
    let resumed = turn(&pool, &mut events, &a, "只核对进度，不要再执行").await?;
    let text = joined_text(&resumed);
    assert!(text.contains("已执行工具后断流"));
    assert!(text.contains("已生成测试产物-42"));
    assert!(!text.contains(original));
    assert!(text.ends_with("[用户最新消息]\n只核对进度，不要再执行"));
    assert!(
        !resumed
            .iter()
            .any(|ev| matches!(ev.event, Event::ToolStarted { .. }))
    );
    check_cancel(&pool, &mut events, &a, &b, data.path()).await?;
    check_orphan(&pool, &mut events, &a).await?;
    rpc(
        &pool,
        "hub",
        Command::SleepSession {
            session_id: a.clone(),
        },
    )
    .await?;
    std::fs::write(a_ws.join("mismatched-id"), "test")?;
    let failed_wake = rpc(
        &pool,
        "hub",
        Command::WakeSession {
            session_id: a.clone(),
        },
    )
    .await;
    assert!(
        failed_wake.is_err(),
        "原生续聊返回错误会话 ID 时必须拒绝，不能向它发送用户输入"
    );
    pool.disconnect("hub").await?;
    Ok(())
}

#[cfg(target_os = "macos")]
async fn verify_files(
    data: &std::path::Path,
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    a: &str,
    b: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::fs;
    let home = std::path::PathBuf::from(std::env::var_os("HOME").ok_or("缺少测试 HOME")?);
    assert!(
        home.starts_with(std::env::temp_dir())
            && home
                .file_name()
                .is_some_and(|f| f.to_string_lossy().starts_with("meshagent-e2e-"))
    );
    let other = data.join("sessions").join(a).join("handoff-raw.md");
    let own = data.join("sessions").join(b);
    let cwd = own.join("workspace");
    fs::write(&other, "其他会话")?;
    fs::write(own.join("handoff-raw.md"), "自己的历史")?;
    let alias = cwd.join("alias");
    std::os::unix::fs::symlink(&other, &alias)?;
    let mut files = vec![other, alias, data.join("mesh.db")];
    for name in [
        ".codex/sessions/other/log.jsonl",
        ".cursor/acp-sessions/other/store.db",
        ".claude/projects/other/log.jsonl",
        ".gemini/antigravity-cli/conversations/other.pb",
    ] {
        let path = home.join(name);
        fs::create_dir_all(path.parent().ok_or("测试文件必须有上级目录")?)?;
        fs::write(&path, "其他线程")?;
        files.push(path);
    }
    fs::write(cwd.join("probe.json"), serde_json::to_vec(&files)?)?;
    for permission in [PermissionMode::Auto, PermissionMode::Ask] {
        rpc(
            pool,
            "hub",
            Command::SetSessionPermission {
                session_id: b.to_string(),
                permission,
            },
        )
        .await?;
        let probe = turn(pool, events, b, "验证文件边界").await?;
        assert_eq!(joined_text(&probe), "自己的历史/工具工作区");
    }
    Ok(())
}

async fn check_cancel(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    a: &str,
    b: &str,
    data: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    let server = TcpListener::bind("127.0.0.1:0").await?;
    let msg = format!("独立进程组:{}", server.local_addr()?.port());
    send_text(pool, "hub", a, &msg, false).await?;
    let (mut first, _) = timeout(EVENT_TIMEOUT, server.accept()).await??;
    send_text(pool, "hub", b, &msg, false).await?;
    let (mut other, _) = timeout(EVENT_TIMEOUT, server.accept()).await??;
    // 同一会话交给 Hub 托管的任务也必须独立存活，不能按会话名或目录批量终止。
    let (tx, _rx) = broadcast::channel(8);
    let tasks = mesh_server::workspace::BackgroundTaskManager::new(tx, data.to_path_buf());
    let port = server.local_addr()?.port();
    let command = format!(
        r#"exec node -e "const s=require('node:net').connect({port},'127.0.0.1');s.on('data',b=>s.write(b))""#
    );
    let task = tasks
        .spawn_command(
            a,
            data.join("sessions").join(a).join("workspace"),
            None,
            command,
            false,
        )
        .await?;
    let (mut managed, _) = timeout(EVENT_TIMEOUT, server.accept()).await??;
    let interrupt = |id: &str| Command::InterruptSession {
        session_id: id.to_string(),
    };
    rpc(pool, "hub", interrupt(a)).await?;
    wait_for_event(events, EVENT_TIMEOUT, |env| is_turn_finished(env, a)).await?;
    let mut buf = [0u8; 1];
    assert_eq!(
        timeout(Duration::from_secs(3), first.read(&mut buf))
            .await
            .map_err(|_| "前台已停止，另起进程组的工具仍在运行")??,
        0
    );
    other.write_all(b"B").await?;
    timeout(EVENT_TIMEOUT, other.read_exact(&mut buf)).await??;
    assert_eq!(buf, [b'B']);
    managed.write_all(b"M").await?;
    timeout(EVENT_TIMEOUT, managed.read_exact(&mut buf)).await??;
    assert_eq!(buf, [b'M']);
    tasks.stop(a, &task.id).await?;
    assert_eq!(timeout(EVENT_TIMEOUT, managed.read(&mut buf)).await??, 0);
    rpc(pool, "hub", interrupt(b)).await?;
    assert_eq!(
        timeout(Duration::from_secs(3), other.read(&mut buf)).await??,
        0
    );
    assert_eq!(
        joined_text(&turn(pool, events, a, "确认热进程").await?),
        "确认热进程"
    );
    Ok(())
}

async fn check_orphan(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    a: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    let server = TcpListener::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();
    turn(pool, events, a, &format!("常驻进程:{port}")).await?;
    let (mut resident, _) = timeout(EVENT_TIMEOUT, server.accept()).await??;
    send_text(pool, "hub", a, &format!("提前脱离:{port}"), false).await?;
    let (mut gate, _) = timeout(EVENT_TIMEOUT, server.accept()).await??;
    wait_for_event(events, EVENT_TIMEOUT, |e| {
        e.session_id.as_deref() == Some(a)
            && matches!(&e.event, Event::ThinkingDelta { text } if text == "准备启动工具")
    })
    .await?;
    wait_for_event(events, EVENT_TIMEOUT, |e| {
        e.session_id.as_deref() == Some(a)
            && matches!(&e.event, Event::TextDelta { text } if text == "即将执行")
    })
    .await?;
    gate.write_all(b"G").await?;
    let (mut tool, _) = timeout(EVENT_TIMEOUT, server.accept()).await??;
    wait_for_event(events, EVENT_TIMEOUT, |e| {
        e.session_id.as_deref() == Some(a) && matches!(e.event, Event::ToolStarted { .. })
    })
    .await?;
    tool.write_all(b"D").await?;
    wait_for_event(events, EVENT_TIMEOUT, |e| {
        e.session_id.as_deref() == Some(a)
            && matches!(e.event, Event::ToolFinished { ok: true, .. })
    })
    .await?;
    tool.write_all(b"P").await?;
    assert_eq!(
        timeout(EVENT_TIMEOUT, tool.read_u8()).await??,
        b'Y',
        "取消前必须已经换父进程"
    );
    rpc(
        pool,
        "hub",
        Command::InterruptSession {
            session_id: a.to_owned(),
        },
    )
    .await?;
    wait_for_event(events, EVENT_TIMEOUT, |e| is_turn_finished(e, a)).await?;
    let mut buf = [0];
    assert_eq!(
        timeout(Duration::from_secs(3), tool.read(&mut buf))
            .await
            .map_err(|_| "取消前已脱离的本轮工具仍在运行")??,
        0
    );
    resident.write_all(b"R").await?;
    assert_eq!(
        timeout(EVENT_TIMEOUT, resident.read_u8()).await??,
        b'R',
        "前一轮的常驻工具不应被取消"
    );
    Ok(())
}

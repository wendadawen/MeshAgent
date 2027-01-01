//! 会话端到端隔离回归：GUI 精简 PATH 恢复、原生插话不伪造停止、Codex 主/子线程归属隔离与恢复校验。
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Command, Event, ModelSelection, PermissionMode, ProviderKind};
use mesh_server::workspace::BackgroundTaskManager;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

use crate::common::*;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const RUN_SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/run-script.sh");

fn make_probe_tool(root: &Path, name: &str, marker: &str) -> TestResult {
    let file = root.join(name);
    fs::create_dir_all(file.parent().ok_or("缺少工具目录")?)?;
    fs::write(
        file.with_extension("sh"),
        format!("printf '%s\\n' '{marker}'\n"),
    )?;
    symlink(RUN_SCRIPT, file)?;
    Ok(())
}

#[tokio::test]
async fn gui_hub_recovers_build_tools_without_loading_shell_profiles() -> TestResult {
    if std::env::var_os("MESH_PATH_WORKER").is_none() {
        let tmp = temp_dir()?;
        let home = tmp.path().join("含空格的 home");
        make_probe_tool(
            &home,
            ".nvm/versions/node/v20.9.0/bin/mesh-nvm-probe",
            "旧版",
        )?;
        make_probe_tool(
            &home,
            ".nvm/versions/node/v20.10.0/bin/mesh-nvm-probe",
            "新版",
        )?;
        make_probe_tool(&home, ".cargo/bin/mesh-cargo-probe", "工具链")?;
        make_probe_tool(&home, ".local/bin/mesh-priority-probe", "不可覆盖指定路径")?;
        make_probe_tool(&home, "pinned/mesh-priority-probe", "显式路径")?;
        fs::write(home.join(".profile"), "echo 不应加载; exit 1\n")?;
        let path = std::env::join_paths([home.join("pinned"), "/usr/bin".into(), "/bin".into()])?;
        return crate::run_worker(
            "session_flows::gui_hub_recovers_build_tools_without_loading_shell_profiles",
            Duration::from_secs(20),
            tokio::process::Command::new(std::env::current_exe()?)
                .env_clear()
                .env("MESH_PATH_WORKER", "1")
                .env("HOME", &home)
                .env("PATH", path),
        )
        .await;
    }
    let data = temp_dir()?;
    let (tx, _) = broadcast::channel(8);
    let tasks = BackgroundTaskManager::new(tx, data.path().to_owned());
    let (tx, mut notices) = mpsc::unbounded_channel();
    tasks.set_wake_callback(Arc::new(move |notice| {
        let _ = tx.send(notice);
        Box::pin(async { Ok(()) })
    }));
    let res: TestResult = async {
        let task = tasks
            .spawn_command(
                "owner",
                data.path().to_owned(),
                None,
                "set -e; mesh-nvm-probe; mesh-cargo-probe; mesh-priority-probe".into(),
                true,
            )
            .await?;
        timeout(Duration::from_secs(8), notices.recv())
            .await?
            .ok_or("后台任务没有完成")?;
        let (log, _) = tasks.read_log("owner", &task.id, 2048).await?;
        assert_eq!(log.trim(), "新版\n工具链\n显式路径");
        Ok(())
    }
    .await;
    tasks.shutdown().await;
    res
}

const STEER_CLI: &str = r#"#!/usr/bin/env node
if (!process.argv.includes('app-server')) process.exit(0);
const send=msg=>console.log(JSON.stringify({jsonrpc:'2.0',...msg}));
const threadId='this-thread';
let number=0;
const delta=(turnId,text,thread=threadId)=>send({method:'item/agentMessage/delta',params:{threadId:thread,turnId,itemId:'message',delta:text}});
const finish=turnId=>send({method:'turn/completed',params:{threadId,turn:{id:turnId,status:'completed'}}});
require('node:readline').createInterface({input:process.stdin}).on('line',line=>{
 const {id,method,params}=JSON.parse(line);
 if (id===undefined || !method) return;
 const ok=result=>send({id,result});
 if(method==='model/list')return ok({data:[{id:'test',model:'test',displayName:'test'}]});
 if(method==='thread/start')return ok({thread:{id:threadId}});
 if(method==='turn/start'){
   const turnId='t'+ ++number;
   ok({turn:{id:turnId}});
   delta(turnId,'其他线程内容','other-thread');
   delta(turnId,'已就绪');
   if(params.input[0].text==='排队的请求')finish(turnId);
   return;
 }
 if(method==='turn/interrupt')process.exit(17);
 if(method==='turn/steer'){
   const turnId='t'+number;
   if(params.threadId!==threadId || params.expectedTurnId!==turnId) process.exit(18);
   if(params.input[0].text==='旧版'){
     send({id,error:{code:-32601,message:'Unsupported'}});
     finish(turnId);return;
   }
   if(params.input[0].text==='错误回执'){ok({turnId:'another-turn'});return;}
   ok({turnId});
   delta(turnId,'收到：'+params.input[0].text);
   finish(turnId);return;
 }
 ok({});
});
"#;

#[tokio::test]
async fn steer_does_not_stop_or_replay() -> TestResult {
    if std::env::var_os("MESH_TEST_STEER_WORKER").is_none() {
        let home = temp_dir()?;
        let bin = home.path().join("mock-codex");
        fs::write(bin.with_extension("cjs"), STEER_CLI)?;
        symlink(RUN_SCRIPT, &bin)?;
        return crate::run_worker(
            "session_flows::steer_does_not_stop_or_replay",
            Duration::from_secs(55),
            tokio::process::Command::new(std::env::current_exe()?)
                .env("MESH_TEST_STEER_WORKER", "1")
                .env("HOME", home.path())
                .env_remove("MESHAGENT_HOME")
                .env("MESHAGENT_CODEX_BIN", bin),
        )
        .await;
    }
    let data = temp_dir()?;
    let mut hub = Running::boot(data.path()).await?;
    let (pool, mut rx) = hub.connect("hub").await?;
    let sid = session_from(
        rpc(
            &pool,
            "hub",
            session_cmd(ProviderKind::Codex, None, None, ModelSelection::default()),
        )
        .await?,
    )?
    .id;
    send_text(&pool, "hub", &sid, "开始", false).await?;
    let first = wait_text_delta(&mut rx, &sid, "", EVENT_TIMEOUT).await?;
    assert_eq!(first, "已就绪");
    assert!(send_text(&pool, "hub", &sid, "排队的请求", false).await?.0);
    assert!(
        send_text(&pool, "hub", &sid, "错误回执", true)
            .await
            .is_err(),
        "不能拿错误回执当成功或自动重发"
    );
    assert_eq!(
        send_text(&pool, "hub", &sid, "换个角度", true).await?,
        (false, None)
    );
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let env = next_relevant(&mut rx, deadline, &sid).await?;
        let done = is_turn_finished(&env, &sid);
        seen.push(env);
        if done {
            break;
        }
    }
    assert_eq!(
        seen.iter()
            .filter(|e| matches!(&e.event, Event::UserSteered{text,..} if text=="换个角度"))
            .count(),
        1
    );
    assert!(!seen.iter().any(|e| matches!(
        e.event,
        Event::UserMessage { .. }
            | Event::TurnStarted { .. }
            | Event::TurnFinished { ok: false, .. }
    )));
    assert_eq!(joined_text(&seen), "收到：换个角度");
    let queued = collect_own_turn(&mut rx, &sid, "排队的请求", EVENT_TIMEOUT).await?;
    assert_eq!(joined_text(&queued), "已就绪");
    send_text(&pool, "hub", &sid, "再次开始", false).await?;
    wait_text_delta(&mut rx, &sid, "", EVENT_TIMEOUT).await?;
    assert!(send_text(&pool, "hub", &sid, "旧版", true).await?.0);
    wait_for_event(&mut rx, EVENT_TIMEOUT, |env| is_user(env, &sid, "旧版")).await?;
    pool.disconnect("hub").await?;
    hub.shutdown_async().await;
    Ok(())
}

const OWNERSHIP_CLI: &str = r#"#!/usr/bin/env node
if (!process.argv.includes('app-server')) process.exit(0);
const send = frame => console.log(JSON.stringify({jsonrpc:'2.0',...frame}));
const note = (method, params) => send({method, params});
const delta = (threadId,turnId,delta,itemId='msg') => note('item/agentMessage/delta',{threadId,turnId,itemId,delta});
const finish = (threadId,id) => note('turn/completed',{threadId,turn:{id,status:'completed'}});
let approvals = 0, resumed = false;
require('node:readline').createInterface({input:process.stdin}).on('line',line=>{
  const {id,method,params,error} = JSON.parse(line);
  if (!method) {
    if (!error) process.exit(25);
    if (++approvals === 2) {
      note('item/started',{threadId:'main',turnId:'current',item:{type:'agentMessage',id:'msg-retry-1'}});
      delta('main','current','断流废稿⭐🚀'.repeat(200),'msg-retry-1');
      note('error',{threadId:'main','turnId':'current',willRetry:true,error:{message:'stream eof'}});
      note('item/started',{threadId:'main',turnId:'current',item:{type:'agentMessage',id:'msg-retry-2'}});
      delta('main','current','短废稿','msg-retry-2');
      note('error',{threadId:'main',turnId:'current',willRetry:true,error:{message:'stream eof 2'}});
      note('item/started',{threadId:'main',turnId:'current',item:{type:'agentMessage',id:'msg-final'}});
      delta('main','current','主任务完成','msg-final');
      note('item/completed',{threadId:'main',turnId:'current',item:{type:'agentMessage',id:'msg-final',text:'主任务完成'}});
      finish('main','current');
    }
    return;
  }
  if (id === undefined) return;
  const ok = result => send({id,result});
  if (method === 'model/list') return ok({data:[{id:'test',model:'test',displayName:'test'}]});
  if (method === 'thread/start') {
    if (!String(params.developerInstructions || '').includes('MeshAgent')) process.exit(28);
    return ok({thread:{id:'main'}});
  }
  if (method === 'thread/resume') {
    const fs = require('node:fs');
    if (params.threadId !== 'main' || !String(params.developerInstructions || '').includes('MeshAgent')) process.exit(26);
    if (fs.existsSync('disconnected')) return ok({thread:{id:'unrelated'}});
    if (fs.existsSync('resumed')) {
      fs.renameSync('resumed', 'disconnected');
      process.exit(27);
    }
    const turns = params.excludeTurns === true ? [] : [{text:'x'.repeat(17 * 1024 * 1024)}];
    fs.writeFileSync('resumed', 'main');
    resumed = true;
    return ok({thread:{id:'main',turns}});
  }
  if (method !== 'turn/start') return ok({});
  if (resumed && params.threadId === 'main') {
    ok({turn:{id:'next'}});
    delta('main','next','原线程已续聊');
    return finish('main','next');
  }
  delta('child','worker','可交由主代理审阅合入');
  finish('child','worker');
  delta('main','previous','上一轮迟到的正文');
  finish('main','previous');
  ok({turn:{id:'current'}});
  note('item/started',{threadId:'main',turnId:'current',item:{type:'agentMessage',id:'msg-intro'}});
  delta('main','current','主任务进行中。','msg-intro');
  note('error',{threadId:'worker-1',turnId:'sub-1',willRetry:true,error:{message:'foreign retry'}});
  note('item/completed',{threadId:'main',turnId:'current',item:{type:'agentMessage',id:'msg-intro',text:'主任务进行中。'}});
  const spawn={type:'collabAgentToolCall',id:'spawn-1',tool:'spawnAgent',status:'completed',senderThreadId:'main',
    receiverThreadIds:['worker-1'],model:'worker-model',prompt:'核对测试\n不应显示的完整内部指令',
    agentsStates:{'worker-1':{status:'running',message:'内部草稿'}}};
  const report=item=>note('item/completed',{threadId:'main',turnId:'current',item});
  report({...spawn,senderThreadId:'other',receiverThreadIds:['unrelated']});
  report(spawn);
  report(spawn);
  note('turn/started',{threadId:'worker-1',turn:{id:'sub-1',status:'inProgress'}});
  finish('worker-1','stale');
  delta('worker-1','sub-1','子代理报告不得作为正文');
  finish('worker-1','sub-1');
  note('item/completed',{threadId:'child',turnId:'worker',item:{type:'agentMessage',id:'other',text:'子代理内部报告'}});
  note('turn/completed',{threadId:'main',turn:{status:'completed'}});
  note('turn/completed',{turn:{id:'current',status:'completed'}});
  note('turn/completed',{threadId:'main',turnId:'current',turn:{id:'other',status:'completed'}});
  finish('child','current');
  for (const [threadId,turnId] of [['child','current'],['main','previous']]) {
    send({id:threadId,method:'item/commandExecution/requestApproval',params:{threadId,turnId,command:'wrong'}});
  }
});
"#;

#[tokio::test]
async fn worker_completion_does_not_end_parent_turn() -> TestResult {
    if std::env::var_os("MESH_TEST_CODEX_OWNER").is_none() {
        let home = temp_dir()?;
        let bin = home.path().join("codex");
        fs::write(bin.with_extension("cjs"), OWNERSHIP_CLI)?;
        symlink(RUN_SCRIPT, &bin)?;
        return crate::run_worker(
            "session_flows::worker_completion_does_not_end_parent_turn",
            Duration::from_secs(40),
            tokio::process::Command::new(std::env::current_exe()?)
                .env("MESH_TEST_CODEX_OWNER", "1")
                .env("HOME", home.path())
                .env_remove("MESHAGENT_HOME")
                .env("MESHAGENT_CODEX_BIN", bin),
        )
        .await;
    }
    let data = temp_dir()?;
    let mut hub = Running::boot(data.path()).await?;
    let (pool, mut rx) = hub.connect("hub").await?;
    let sid = session_from(
        rpc(
            &pool,
            "hub",
            Command::CreateSession {
                provider: ProviderKind::Codex,
                selection: ModelSelection::default(),
                cwd: None,
                title: None,
                permission: Some(PermissionMode::Auto),
                idempotency_key: None,
            },
        )
        .await?,
    )?
    .id;
    let text = "并行执行";
    send_text(&pool, "hub", &sid, text, false).await?;
    let events = collect_own_turn(&mut rx, &sid, text, EVENT_TIMEOUT).await?;
    assert_eq!(joined_text(&events), "主任务进行中。主任务完成");
    assert!(
        events.iter().any(|e| matches!(
            e.event,
            Event::StreamRollback {
                channel: mesh_protocol::StreamChannel::Text,
                chars
            } if chars > 0
        )),
        "超阈值已落盘废稿必须触发真实 StreamRollback 事件"
    );
    ensure_finished_ok(&events, &sid)?;
    let raw = serde_json::to_string(&events)?;
    for private in [
        "内部草稿",
        "不应显示的完整内部指令",
        "子代理报告不得作为正文",
    ] {
        assert!(!raw.contains(private));
    }
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::ApprovalRequested { .. }))
    );
    rpc(
        &pool,
        "hub",
        Command::SleepSession {
            session_id: sid.clone(),
        },
    )
    .await?;
    let wake = Command::WakeSession {
        session_id: sid.clone(),
    };
    let restored = session_from(rpc(&pool, "hub", wake.clone()).await?)?;
    assert_eq!(restored.external_id.as_deref(), Some("main"));
    send_text(&pool, "hub", &sid, "继续", false).await?;
    let events = collect_own_turn(&mut rx, &sid, "继续", EVENT_TIMEOUT).await?;
    ensure_finished_ok(&events, &sid)?;
    assert_eq!(joined_text(&events), "原线程已续聊");
    rpc(
        &pool,
        "hub",
        Command::SleepSession {
            session_id: sid.clone(),
        },
    )
    .await?;
    let err = rpc(&pool, "hub", wake.clone())
        .await
        .err()
        .ok_or("断流不能回退到新线程")?;
    assert!(err.contains("底层常驻进程意外退出"), "{err}");
    let err = rpc(&pool, "hub", wake)
        .await
        .err()
        .ok_or("必须拒绝恢复到其他线程")?;
    assert!(err.contains("恢复的 Codex 线程与当前会话不符"), "{err}");
    pool.disconnect("hub").await?;
    hub.shutdown_async().await;
    Ok(())
}

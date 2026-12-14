//! 一个 app-server 连接交错报告主、子线程。子线程的报告、审批和完成绝不能冒充主线程。
#![cfg(unix)]
use crate::common::*;
use mesh_protocol::{Command, Event, ModelSelection, PermissionMode, ProviderKind};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

const CLI: &str = r#"#!/usr/bin/env node
if (!process.argv.includes('app-server')) process.exit(0);
const send = frame => console.log(JSON.stringify({jsonrpc:'2.0',...frame}));
const note = (method, params) => send({method, params});
const delta = (threadId,turnId,delta,itemId='msg') => note('item/agentMessage/delta',{threadId,turnId,itemId,delta});
const finish = (threadId,id) => note('turn/completed',{threadId,turn:{id,status:'completed'}});
let approvals = 0, resumed = false;
require('node:readline').createInterface({input:process.stdin}).on('line',line=>{
  const {id,method,params,error} = JSON.parse(line);
  if (!method) {
    if (!error) process.exit(25); // 其他线程不能获得自动放行。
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
    // 依次模拟长历史、恢复时断流、返回错误线程。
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
async fn worker_completion_does_not_end_parent_turn() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("MESH_TEST_CODEX_OWNER").is_none() {
        let home = TempDir::create()?;
        let bin = home.path().join("codex");
        std::fs::write(&bin, CLI)?;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700))?;
        return crate::run_worker(
            "codex_ownership::worker_completion_does_not_end_parent_turn",
            Duration::from_secs(40),
            tokio::process::Command::new(std::env::current_exe()?)
                .env("MESH_TEST_CODEX_OWNER", "1")
                .env("HOME", home.path())
                .env_remove("MESHAGENT_HOME")
                .env("MESHAGENT_CODEX_BIN", bin),
        )
        .await;
    }
    let data = TempDir::create()?;
    let hub = Running::boot(data.path()).await?;
    let (pool, mut rx) = connect(hub.ws_url(), hub.pub_key(), Some(hub.token()), "hub").await?;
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
    Ok(())
}

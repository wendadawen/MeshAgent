//! Hub → 会话工具 → 真人选源 → 快照；只使用临时 Hub、模拟 CLI 与合成对话。
#![cfg(unix)]
use crate::common::*;
use mesh_connector::HubConnector;
use mesh_protocol::{
    ApprovalDecision, Command, DecisionActor, Event, PermissionMode, ProviderKind, Reply,
    SessionStatus,
};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

// 读取 Hub 实际挂载给这个合成线程的桥接参数。不给工具任何来源会话编号。
const FAKE_CLI: &str = r#"#!/usr/bin/env node
if (!process.argv.includes('app-server')) process.exit(0);
const line = require('node:readline');
const send = frame => console.log(JSON.stringify({jsonrpc:'2.0', ...frame}));
let count=0, snapshot, lastNext;
line.createInterface({input:process.stdin}).on('line',s=>{
  const {id,method,params}=JSON.parse(s);
  if(id===undefined || !method) return;
  const ok=result=>send({id,result});
  if(method==='model/list') return ok({data:[{id:'test',model:'test',displayName:'test'}]});
  if(method==='thread/start') return ok({thread:{id:'test-thread'}});
  if(method!=='turn/start') return ok({});
  const threadId='test-thread', turnId='turn-'+ ++count;
  ok({turn:{id:turnId}});
  const cfg=process.argv.find(a=>a.startsWith('mcp_servers.mesh_history.args='));
  if(!cfg || process.argv.some(a=>a.startsWith('mcp_servers.mesh_team.args='))) process.exit(43);
  const args=JSON.parse(cfg.slice(cfg.indexOf('=')+1));
  if(!args.includes('--history-only')) process.exit(44);
  const [host,port]=args[args.indexOf('--addr')+1].split(':');
  if(host!=='127.0.0.1') process.exit(42);
  const token=require('node:fs').readFileSync(args[args.indexOf('--token-file')+1],'utf8').trim();
  const callTool=(tool,arg)=>new Promise(resolve=>{
    const sock=require('node:net').connect(Number(port),host,()=>sock.write(JSON.stringify({token,tool,arguments:arg})+'\n'));
    line.createInterface({input:sock}).once('line',s=>{ sock.destroy(); resolve(JSON.parse(s)); });
  });
  const call=arg=>callTool('mesh_history_read',arg);
  const text=params.input[0].text;
  (async()=>{
    let delta='拒绝';
    if(text.startsWith('{')){
      const cmd=JSON.parse(text);
      if(cmd.teamTool){
        const r=await callTool(cmd.teamTool,cmd.args||{});
        delta=r.ok?'OK':'拒绝';
      } else if(cmd.call){
        const r=await call(cmd.call);
        delta=r.ok?'OK':'拒绝';
      } else if(cmd.firstPage){
        const r=await call({reason:'分页查阅'});
        if(r.ok){
          const d=JSON.parse(r.text); snapshot=d.snapshot; lastNext=d.next;
          const u=d.messages.filter(m=>m.role==='user').map(m=>m.text).join('');
          delta=JSON.stringify({snapshot,hasNext:!!lastNext,text:u});
        }
      } else if(cmd.restPages){
        let acc='', pages=0;
        while(lastNext){
          const r=await call({snapshot,before:lastNext.before,skip_bytes:lastNext.skip_bytes});
          if(!r.ok){ acc='ERR'; break; }
          const d=JSON.parse(r.text); pages++; lastNext=d.next;
          acc=d.messages.filter(m=>m.role==='user').map(m=>m.text).join('')+acc;
        }
        delta=JSON.stringify({pages,text:acc});
      }
    } else {
      const arg=text==='续读'?{snapshot}:{reason:'查阅已讨论的方案'};
      const r=await call(arg);
      if(r.ok){
        const data=JSON.parse(r.text); snapshot=data.snapshot;
        delta=data.messages.filter(m=>m.role==='user').map(m=>m.text).join(',');
      }
    }
    send({method:'item/agentMessage/delta',params:{threadId,turnId,itemId:'result',delta}});
    send({method:'turn/completed',params:{threadId,turn:{id:turnId,status:'completed'}}});
  })();
});
"#;

async fn create_codex_receiver(
    pool: &mesh_connector::HubPool,
    cwd: &std::path::Path,
) -> Result<String, Box<dyn std::error::Error>> {
    Ok(session_from(
        rpc(
            pool,
            "hub",
            Command::CreateSession {
                provider: ProviderKind::Codex,
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: Some(cwd.display().to_string()),
                title: None,
                permission: Some(PermissionMode::Auto),
                roster: None,
                idempotency_key: None,
            },
        )
        .await?,
    )?
    .id)
}

#[tokio::test]
async fn link_selects_one_read_only_source_even_in_auto_mode()
-> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("MESH_HISTORY_WORKER").is_none() {
        let home = TempDir::create()?;
        let cli = home.path().join("codex");
        std::fs::write(&cli, FAKE_CLI)?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700))?;
        return crate::run_worker(
            "history_access::link_selects_one_read_only_source_even_in_auto_mode",
            Duration::from_secs(65),
            tokio::process::Command::new(std::env::current_exe()?)
                .env_remove("MESHAGENT_HOME")
                .env("HOME", home.path())
                .env("MESH_HISTORY_WORKER", "1")
                .env("MESHAGENT_CODEX_BIN", cli),
        )
        .await;
    }
    let data = TempDir::create()?;
    let hub = Running::boot(data.path()).await?;
    let (pool, mut rx) = connect(hub.ws_url(), hub.pub_key(), Some(hub.token()), "hub").await?;
    let project = TempDir::create()?;
    let cwd = project.path().join("shared");
    std::fs::create_dir_all(&cwd)?;
    let source = create_session(&pool, "hub", &cwd).await?;
    send_text(&pool, "hub", &source, "授权时已有内容", false).await?;
    let first = collect_own_turn(&mut rx, &source, "授权时已有内容", EVENT_TIMEOUT).await?;
    ensure_finished_ok(&first, &source)?;
    let receiver = create_codex_receiver(&pool, &cwd).await?;
    for (prompt, allow, expected) in [
        ("拒绝查阅", false, "拒绝"),
        ("新申请", true, "授权时已有内容"),
    ] {
        let mut approvals = pool.subscribe();
        send_text(&pool, "hub", &receiver, prompt, false).await?;
        let event=wait_for_event(&mut approvals,EVENT_TIMEOUT,|e|matches!(&e.event, Event::ApprovalRequested{request} if request.history==Some(true)&&request.session_id==receiver)).await?;
        let Event::ApprovalRequested { request } = event.event else {
            return Err("没有选源卡片".into());
        };
        let form = |decision| Command::RespondApproval {
            session_id: receiver.clone(),
            approval_id: request.id.clone(),
            decision,
        };
        assert!(
            rpc(&pool, "hub", form(ApprovalDecision::Allow))
                .await
                .is_err()
        );
        let grant = || Command::GrantHistory {
            session_id: receiver.clone(),
            approval_id: request.id.clone(),
            source_session_id: source.clone(),
        };
        let status = rpc(
            &pool,
            "hub",
            if allow {
                grant()
            } else {
                form(ApprovalDecision::Deny)
            },
        )
        .await?;
        assert!(matches!(status, Reply::Ok));
        assert!(
            rpc(&pool, "hub", grant()).await.is_err(),
            "不能二次消费卡片"
        );
        let events = collect_own_turn(&mut rx, &receiver, prompt, EVENT_TIMEOUT).await?;
        ensure_finished_ok(&events, &receiver)?;
        assert_eq!(joined_text(&events), expected);
    }
    send_text(&pool, "hub", &source, "授权后新增，不能读到", false).await?;
    let newer = collect_own_turn(&mut rx, &source, "授权后新增，不能读到", EVENT_TIMEOUT).await?;
    ensure_finished_ok(&newer, &source)?;
    send_text(&pool, "hub", &receiver, "续读", false).await?;
    let events = collect_own_turn(&mut rx, &receiver, "续读", EVENT_TIMEOUT).await?;
    assert_eq!(joined_text(&events), "授权时已有内容");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::ApprovalRequested { .. }))
    );
    // 未开全局派工授权时，同一主会话令牌绝不能越权调用协作派工工具。
    let escalate_prompt = r#"{"teamTool":"mesh_team_spawn_child","args":{"provider":"mock","model":"mock-fast","task":"illegal"}}"#;
    send_text(&pool, "hub", &receiver, escalate_prompt, false).await?;
    let esc_events = collect_own_turn(&mut rx, &receiver, escalate_prompt, EVENT_TIMEOUT).await?;
    ensure_finished_ok(&esc_events, &receiver)?;
    assert_eq!(joined_text(&esc_events), "拒绝");
    pool.disconnect("hub").await?;
    Ok(())
}

#[tokio::test]
async fn history_paging_peer_isolation_and_archive_race_over_bridge()
-> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("MESH_HISTORY_WORKER").is_none() {
        let home = TempDir::create()?;
        let cli = home.path().join("codex");
        std::fs::write(&cli, FAKE_CLI)?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700))?;
        return crate::run_worker(
            "history_access::history_paging_peer_isolation_and_archive_race_over_bridge",
            Duration::from_secs(65),
            tokio::process::Command::new(std::env::current_exe()?)
                .env_remove("MESHAGENT_HOME")
                .env("HOME", home.path())
                .env("MESH_HISTORY_WORKER", "1")
                .env("MESHAGENT_CODEX_BIN", cli),
        )
        .await;
    }
    let data = TempDir::create()?;
    let hub = Running::boot(data.path()).await?;
    let (pool, mut rx) = connect(hub.ws_url(), hub.pub_key(), Some(hub.token()), "hub").await?;
    let project = TempDir::create()?;
    let cwd = project.path().join("shared");
    std::fs::create_dir_all(&cwd)?;
    let archived_source = create_session(&pool, "hub", &cwd).await?;
    rpc(
        &pool,
        "hub",
        Command::ArchiveSession {
            session_id: archived_source.clone(),
            archived: true,
        },
    )
    .await?;
    let source = create_session(&pool, "hub", &cwd).await?;
    let original = "前界📁".repeat(3200);
    send_text(&pool, "hub", &source, &original, false).await?;
    let seed = collect_own_turn(&mut rx, &source, &original, EVENT_TIMEOUT).await?;
    ensure_finished_ok(&seed, &source)?;
    let receiver = create_codex_receiver(&pool, &cwd).await?;
    let peer = create_codex_receiver(&pool, &cwd).await?;
    // 1. 申请第一页：先尝试授权已归档来源必须失败，原卡仍可改选有效来源。
    let mut approvals = pool.subscribe();
    let first_prompt = r#"{"firstPage":true}"#;
    send_text(&pool, "hub", &receiver, first_prompt, false).await?;
    let ev = wait_for_event(&mut approvals, EVENT_TIMEOUT, |e| {
        matches!(&e.event, Event::ApprovalRequested { request } if request.history == Some(true) && request.session_id == receiver)
    })
    .await?;
    let Event::ApprovalRequested { request } = ev.event else {
        return Err("缺少查阅审批卡".into());
    };
    assert!(
        rpc(
            &pool,
            "hub",
            Command::GrantHistory {
                session_id: receiver.clone(),
                approval_id: request.id.clone(),
                source_session_id: archived_source,
            },
        )
        .await
        .is_err(),
        "已归档来源不能被授权"
    );
    assert!(matches!(
        rpc(
            &pool,
            "hub",
            Command::GrantHistory {
                session_id: receiver.clone(),
                approval_id: request.id.clone(),
                source_session_id: source.clone(),
            },
        )
        .await?,
        Reply::Ok
    ));
    let ev1 = collect_own_turn(&mut rx, &receiver, first_prompt, EVENT_TIMEOUT).await?;
    ensure_finished_ok(&ev1, &receiver)?;
    let page1: serde_json::Value = serde_json::from_str(&joined_text(&ev1))?;
    let snapshot = page1["snapshot"].as_str().ok_or("缺少快照")?.to_owned();
    assert_eq!(page1["hasNext"], serde_json::json!(true));
    // 2. 两页之间向来源追加后文：翻页结果必须精确还原原文且绝不混入后文，越界游标被拒。
    send_text(&pool, "hub", &source, "翻页期间新增后文", false).await?;
    let newer = collect_own_turn(&mut rx, &source, "翻页期间新增后文", EVENT_TIMEOUT).await?;
    ensure_finished_ok(&newer, &source)?;
    let rest_prompt = r#"{"restPages":true}"#;
    send_text(&pool, "hub", &receiver, rest_prompt, false).await?;
    let ev2 = collect_own_turn(&mut rx, &receiver, rest_prompt, EVENT_TIMEOUT).await?;
    ensure_finished_ok(&ev2, &receiver)?;
    let rest: serde_json::Value = serde_json::from_str(&joined_text(&ev2))?;
    assert!(rest["pages"].as_u64().unwrap_or(0) >= 1);
    let combined = format!(
        "{}{}",
        rest["text"].as_str().unwrap_or_default(),
        page1["text"].as_str().unwrap_or_default()
    );
    assert_eq!(combined, original);
    assert!(!combined.contains("翻页期间新增后文"));
    let cutoff: u64 = snapshot.split_once(':').ok_or("无效快照")?.0.parse()?;
    let oob_prompt =
        serde_json::json!({"call":{"snapshot":snapshot,"before":cutoff+1}}).to_string();
    send_text(&pool, "hub", &receiver, &oob_prompt, false).await?;
    let ev_oob = collect_own_turn(&mut rx, &receiver, &oob_prompt, EVENT_TIMEOUT).await?;
    ensure_finished_ok(&ev_oob, &receiver)?;
    assert_eq!(joined_text(&ev_oob), "拒绝");
    // 3. 另一接收会话经真实桥接令牌复用该快照必须被拒。
    let steal_prompt = serde_json::json!({"call":{"snapshot":snapshot}}).to_string();
    send_text(&pool, "hub", &peer, &steal_prompt, false).await?;
    let ev_peer = collect_own_turn(&mut rx, &peer, &steal_prompt, EVENT_TIMEOUT).await?;
    ensure_finished_ok(&ev_peer, &peer)?;
    assert_eq!(joined_text(&ev_peer), "拒绝");
    // 4. 审批挂起期间归档接收会话：立即结束挂起调用，恢复归档后旧卡也不能补批。
    let mut approvals2 = pool.subscribe();
    send_text(&pool, "hub", &receiver, "归档取消", false).await?;
    let ev_arch = wait_for_event(&mut approvals2, EVENT_TIMEOUT, |e| {
        matches!(&e.event, Event::ApprovalRequested { request } if request.history == Some(true) && request.session_id == receiver)
    })
    .await?;
    let Event::ApprovalRequested { request: req2 } = ev_arch.event else {
        return Err("缺少第二次查阅审批卡".into());
    };
    rpc(
        &pool,
        "hub",
        Command::ArchiveSession {
            session_id: receiver.clone(),
            archived: true,
        },
    )
    .await?;
    let ev_done = collect_own_turn(&mut rx, &receiver, "归档取消", EVENT_TIMEOUT).await?;
    assert_archive_cancel_events(&ev_done, &receiver, &req2.id)?;
    rpc(
        &pool,
        "hub",
        Command::ArchiveSession {
            session_id: receiver.clone(),
            archived: false,
        },
    )
    .await?;
    assert!(
        rpc(
            &pool,
            "hub",
            Command::GrantHistory {
                session_id: receiver.clone(),
                approval_id: req2.id.clone(),
                source_session_id: source,
            },
        )
        .await
        .is_err(),
        "归档恢复后旧审批卡绝不可补批"
    );
    let Reply::SessionDetail {
        session: restored,
        events: persisted,
        pending_approvals,
        ..
    } = rpc(
        &pool,
        "hub",
        Command::GetSession {
            session_id: receiver.clone(),
            before_seq: None,
            limit: Some(200),
        },
    )
    .await?
    else {
        return Err("GetSession 未返回 SessionDetail".into());
    };
    assert!(!restored.archived);
    assert_eq!(restored.status, SessionStatus::Idle);
    assert!(pending_approvals.is_empty(), "恢复归档后不得残留待审批卡片");
    let cancel_pos = persisted
        .iter()
        .position(|e| matches!(&e.event, Event::UserMessage { text, .. } if text == "归档取消"))
        .ok_or("持久化历史缺少归档取消输入")?;
    let tail = &persisted[cancel_pos..];
    assert_archive_cancel_events(tail, &receiver, &req2.id)?;
    let started_ids: Vec<&str> = tail
        .iter()
        .filter_map(|e| match &e.event {
            Event::TurnStarted { turn_id, .. } if e.session_id.as_deref() == Some(&receiver) => {
                Some(turn_id.as_str())
            }
            _ => None,
        })
        .collect();
    let finished_ids: Vec<&str> = tail
        .iter()
        .filter_map(|e| match &e.event {
            Event::TurnFinished { turn_id, .. } if e.session_id.as_deref() == Some(&receiver) => {
                Some(turn_id.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(started_ids.len(), 1, "归档取消及恢复后不得重跑新轮次");
    assert_eq!(
        started_ids, finished_ids,
        "归档取消轮必须有且仅有一个匹配的终态"
    );
    pool.disconnect("hub").await?;
    Ok(())
}

/// 严格校验审批挂起期间归档的真实终态（同时兼容原语义与“归档即停止”语义）：
/// 必须落盘真人拒绝回执（无来源）、无内容泄露、且仅有一个合法终态。
fn assert_archive_cancel_events(
    events: &[mesh_protocol::EventEnvelope],
    session_id: &str,
    approval_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let resolved: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::ApprovalResolved {
                approval_id: id,
                history_source_id,
                decision,
                resolved_by,
            } if e.session_id.as_deref() == Some(session_id) && id == approval_id => {
                Some((history_source_id.as_deref(), *decision, *resolved_by))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        resolved,
        vec![(None, ApprovalDecision::Deny, DecisionActor::Human)],
        "归档取消必须产生唯一一条真人拒绝且无来源的历史查阅回执"
    );
    let finished: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::TurnFinished {
                ok,
                interrupted,
                error,
                ..
            } if e.session_id.as_deref() == Some(session_id) => Some((*ok, *interrupted, error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        finished.len(),
        1,
        "归档取消轮必须有且仅有一个终态 TurnFinished"
    );
    let (ok, interrupted, error) = finished[0];
    assert!(error.is_none(), "归档取消不得以异常错误收尾: {error:?}");
    let text = joined_text(events);
    assert!(
        !text.contains("前界📁") && !text.contains("翻页期间新增后文"),
        "归档取消绝不得泄露来源历史内容: {text}"
    );
    match (ok, interrupted) {
        (true, false) => assert_eq!(text, "拒绝", "正常收尾时只能返回拒绝"),
        (false, true) => assert!(
            text.is_empty() || text == "拒绝",
            "归档即停止中断时只能无输出或拒绝，实际: {text}"
        ),
        other => return Err(format!("归档取消出现非法终态 (ok, interrupted)={other:?}").into()),
    }
    Ok(())
}

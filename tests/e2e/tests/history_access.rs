//! Hub → 会话工具 → 真人选源 → 快照；只使用临时 Hub、模拟 CLI 与合成对话。
#![cfg(unix)]
mod common;

use common::*;
use mesh_connector::HubConnector;
use mesh_protocol::{
    ApprovalDecision, Command, Event, PermissionMode, ProviderKind, Reply, RosterRow, SessionRoster,
};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

// 读取 Hub 实际挂载给这个合成线程的桥接参数。不给工具任何来源会话编号。
const FAKE_CLI: &str = r#"#!/usr/bin/env node
if (!process.argv.includes('app-server')) process.exit(0);
const line = require('node:readline');
const send = frame => console.log(JSON.stringify({jsonrpc:'2.0', ...frame}));
let count=0, snapshot;
line.createInterface({input:process.stdin}).on('line',s=>{
  const {id,method,params}=JSON.parse(s);
  if(id===undefined || !method) return;
  const ok=result=>send({id,result});
  if(method==='model/list') return ok({data:[{id:'test',model:'test',displayName:'test'}]});
  if(method==='thread/start') return ok({thread:{id:'test-thread'}});
  if(method!=='turn/start') return ok({});
  const threadId='test-thread', turnId='turn-'+ ++count;
  ok({turn:{id:turnId}});
  const cfg=process.argv.find(a=>a.startsWith('mcp_servers.mesh_team.args='));
  const args=JSON.parse(cfg.slice(cfg.indexOf('=')+1));
  const [host,port]=args[args.indexOf('--addr')+1].split(':');
  if(host!=='127.0.0.1') process.exit(42);
  const token=require('node:fs').readFileSync(args[args.indexOf('--token-file')+1],'utf8').trim();
  const arg=params.input[0].text==='续读'?{snapshot}:{reason:'查阅已讨论的方案'};
  const sock=require('node:net').connect(Number(port),host,()=>sock.write(JSON.stringify({token,tool:'mesh_history_read',arguments:arg})+'\n'));
  line.createInterface({input:sock}).once('line',s=>{
    sock.destroy(); const r=JSON.parse(s);
    let delta='拒绝';
    if(r.ok){
      const data=JSON.parse(r.text); snapshot=data.snapshot;
      delta=data.messages.filter(m=>m.role==='user').map(m=>m.text).join(',');
    }
    send({method:'item/agentMessage/delta',params:{threadId,turnId,itemId:'result',delta}});
    send({method:'turn/completed',params:{threadId,turn:{id:turnId,status:'completed'}}});
  });
});
"#;

#[tokio::test]
async fn link_selects_one_read_only_source_even_in_auto_mode()
-> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("MESH_HISTORY_WORKER").is_none() {
        let home = TempDir::create()?;
        let cli = home.path().join("codex");
        std::fs::write(&cli, FAKE_CLI)?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700))?;
        let out = tokio::time::timeout(
            Duration::from_secs(65),
            tokio::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "link_selects_one_read_only_source_even_in_auto_mode",
                    "--nocapture",
                ])
                .env_remove("MESHAGENT_HOME")
                .env("HOME", home.path())
                .env("MESH_HISTORY_WORKER", "1")
                .env("MESHAGENT_CODEX_BIN", cli)
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return Ok(());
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
    let receiver = session_from(
        rpc(
            &pool,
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
                roster: Some(SessionRoster {
                    rows: vec![RosterRow {
                        id: "worker".into(),
                        provider: ProviderKind::Mock,
                        model: "mock-fast".into(),
                        effort: None,
                        fast: false,
                        thinking: false,
                        context_tier: None,
                        permission: None,
                        count: 1,
                    }],
                    silent_wake_minutes: 0,
                }),
                idempotency_key: None,
            },
        )
        .await?,
    )?
    .id;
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
    pool.disconnect("hub").await?;
    Ok(())
}

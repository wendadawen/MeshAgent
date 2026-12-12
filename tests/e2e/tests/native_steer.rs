//! 真实 Hub + 模拟 app-server。客户端只能请求原生插话，不能用停止伪造插话。
#![cfg(unix)]
mod common;

use common::*;
use mesh_connector::HubConnector;
use mesh_protocol::{Command, Event, ProviderKind};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

const CLI: &str = r#"#!/usr/bin/env node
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
async fn steer_does_not_stop_or_replay() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("MESH_TEST_STEER_WORKER").is_none() {
        let home = TempDir::create()?;
        let bin = home.path().join("mock-codex");
        std::fs::write(&bin, CLI)?;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700))?;
        let out = tokio::time::timeout(
            Duration::from_secs(55),
            tokio::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "steer_does_not_stop_or_replay", "--nocapture"])
                .env("MESH_TEST_STEER_WORKER", "1")
                .env("HOME", home.path())
                .env_remove("MESHAGENT_HOME")
                .env("MESHAGENT_CODEX_BIN", bin)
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
    let sid = session_from(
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
                cwd: None,
                title: None,
                permission: None,
                roster: None,
                idempotency_key: None,
            },
        )
        .await?,
    )?
    .id;
    send_text(&pool, "hub", &sid, "开始", false).await?;
    let first = wait_for_event(&mut rx, EVENT_TIMEOUT, |env| {
        matches!(env.event, Event::TextDelta { .. })
    })
    .await?;
    assert!(matches!(&first.event,Event::TextDelta{text} if text=="已就绪"));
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
    // 旧版驱动明确不支持时只能排队，不能中断或悄悄重复投递。
    send_text(&pool, "hub", &sid, "再次开始", false).await?;
    wait_for_event(&mut rx, EVENT_TIMEOUT, |env| {
        matches!(env.event, Event::TextDelta { .. })
    })
    .await?;
    assert!(send_text(&pool, "hub", &sid, "旧版", true).await?.0);
    wait_for_event(&mut rx, EVENT_TIMEOUT, |env| is_user(env, &sid, "旧版")).await?;
    pool.disconnect("hub").await?;
    Ok(())
}

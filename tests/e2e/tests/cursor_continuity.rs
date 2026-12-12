//! 真实 Hub 连接一个本地模拟 ACP 子进程，不调用真实 CLI 或用户账号。
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use common::*;
use mesh_connector::{HubConnector, HubEvent, HubPool};
use mesh_protocol::{Command, ErrorCode, Event, EventEnvelope, PermissionMode, ProviderKind};
use tokio::sync::broadcast;

// 模拟 Cursor 的协议行为：连接失败只产生一帧正文，随后仍返回正常 end_turn。
const STUB: &str = r#"#!/usr/bin/env node
if (process.argv.at(-1) !== 'acp') process.exit(0);
if (process.argv.includes('disabled')) process.exit(1);
let permission;
const send = value => console.log(JSON.stringify({jsonrpc:'2.0', ...value}));
const update = (sessionId, text) => send({method:'session/update', params:{sessionId,
  update:{sessionUpdate:'agent_message_chunk', content:{type:'text', text}}}});
require('node:readline').createInterface({input:process.stdin}).on('line', line => {
  const frame = JSON.parse(line);
  const {id,method,params:p} = frame;
  if (id === 'permission' && !method) {
    update(permission.sessionId, frame.result.outcome.outcome);
    send({id:permission.id,result:{stopReason:'end_turn'}});
    return;
  }
  if (!method || id === undefined) return;
  let result = {};
  if (method === 'session/new') result = {sessionId:'mock-' + process.pid};
  if (method === 'session/load') update(p.sessionId, '加载时回放的历史');
  if (method === 'session/prompt') {
    const text = p.prompt[0].text;
    const failure = '\n\nError: RetriableError: Connection stalled';
    if (text === '仅此会话的未完成请求') {
      update(p.sessionId, failure);
    } else if (text === '已执行工具后断流') {
      send({method:'session/update',params:{sessionId:p.sessionId,update:{
        sessionUpdate:'tool_call_update', toolCallId:'build', kind:'execute',
        status:'completed', rawOutput:'已生成测试产物-42'
      }}});
      update(p.sessionId, failure);
    } else if (text === '其他会话申请' || text === '本会话申请') {
      permission = {id,sessionId:p.sessionId};
      send({method:'session/request_permission',id:'permission',params:{
        sessionId:text === '本会话申请' ? p.sessionId : 'another-session',
        toolCall:{toolCallId:'test',title:'验证权限归属'},
        options:[{optionId:'allow',kind:'allow_once',name:'同意'}]
      }});
      return;
    } else if (text === '解释这个错误') {
      update(p.sessionId, failure);
      update(p.sessionId, ' 是一个错误示例');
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
        let result = tokio::time::timeout(
            Duration::from_secs(55),
            tokio::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "cursor_continuity", "--nocapture"])
                .env("HOME", home.path())
                .env("MESHAGENT_CURSOR_BIN", &stub)
                .env("MESH_TEST_ACP_WORKER", "1")
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return Ok(());
    }

    let data = TempDir::create()?;
    let mut hub = Running::boot(data.path()).await?;
    let (pool, mut events) = connect(hub.ws_url(), hub.pub_key(), Some(hub.token()), "hub").await?;
    let a = create_cursor(&pool).await?;
    let b = create_cursor(&pool).await?;
    let original = "仅此会话的未完成请求";
    let failed = turn(&pool, &mut events, &a, original).await?;
    assert!(
        failed.iter().any(|e| matches!(
            &e.event,
            Event::TurnFinished { ok: false, interrupted: false, error: Some(err), .. }
                if err.code == ErrorCode::AgentConnection
        )),
        "连接失败不能被 end_turn 掩盖"
    );
    assert!(joined_text(&failed).is_empty(), "故障帧不能当作模型答复");
    let other = turn(&pool, &mut events, &b, "来自另一个任务").await?;
    assert_eq!(joined_text(&other), "来自另一个任务");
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
    let quoted = turn(&pool, &mut events, &a, "解释这个错误").await?;
    assert!(joined_text(&quoted).contains("Connection stalled 是一个错误示例"));
    assert!(
        quoted
            .iter()
            .any(|e| matches!(e.event, Event::TurnFinished { ok: true, .. }))
    );
    for (message, expected) in [("其他会话申请", "cancelled"), ("本会话申请", "selected")]
    {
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
    pool.disconnect("hub").await?;
    Ok(())
}

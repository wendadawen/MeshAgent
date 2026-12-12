//! `guard.mjs` 离线负例与隔离回归测试：仅用临时目录和本地模拟脚本，不调用真实 CLI 或用户账号。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;

use crate::common::TempDir;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const GUARD: &str = include_str!("guard.mjs");
const TIMEOUT: Duration = Duration::from_secs(10);

const MOCK_CLI: &str = r#"#!/usr/bin/env node
const readline = require("node:readline");
const send = (obj) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...obj }) + "\n");
let cfg = { model: "grok-4.7", reasoning_effort: "high", fast: "true" };
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  if (method === "initialize") {
    return send({ id, result: { proxy: process.env.HTTPS_PROXY || "" } });
  }
  if (method === "session/new") {
    return send({ id, result: { sessionId: "sid-1" } });
  }
  if (method === "session/set_config_option") {
    cfg[params.configId] = params.value;
    const configOptions = Object.entries(cfg).map(([k, v]) => ({ id: k, currentValue: v }));
    return send({ id, result: { configOptions } });
  }
  if (method === "session/prompt") {
    const mode = params.prompt?.[0]?.text || "";
    if (mode === "vendor_tail") {
      send({
        method: "session/update",
        params: {
          sessionId: params.sessionId,
          update: {
            sessionUpdate: "agent_message_chunk",
            content: { type: "text", text: "\n\nError: RetriableError: Connection stalled" },
          },
        },
      });
      return send({ id, result: { stopReason: "end_turn" } });
    }
    if (mode === "crash") {
      process.exit(42);
    }
    return send({ id, result: { stopReason: "end_turn" } });
  }
  send({ id, result: {} });
});
"#;

async fn setup_guard_dir(
    proxy_json: Option<&str>,
) -> Result<(TempDir, std::path::PathBuf, std::path::PathBuf)> {
    let dir = TempDir::create()?;
    let workspace = dir.path().join("workspace");
    let config = dir.path().join("cursor");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&config)?;
    let guard = dir.path().join("guard.mjs");
    let mock = dir.path().join("mock-agent.cjs");
    fs::write(&guard, GUARD)?;
    fs::write(&mock, MOCK_CLI)?;
    fs::set_permissions(&guard, fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&mock, fs::Permissions::from_mode(0o700))?;
    if let Some(json) = proxy_json {
        fs::write(dir.path().join("proxy.json"), json)?;
    }
    Ok((dir, guard, mock))
}

async fn run_guard_frames(
    dir: &Path,
    guard: &Path,
    mock: &Path,
    max_prompts: &str,
    frames: &[Value],
) -> Result<(Vec<Value>, String)> {
    let mut child = Command::new(guard)
        .arg("acp")
        .current_dir(dir.join("workspace"))
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env("CURSOR_CONFIG_DIR", dir.join("cursor"))
        .env("MESH_REAL_CURSOR_BIN", mock)
        .env("MESH_LIVE_MAX_PROMPTS", max_prompts)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("缺少 stdin")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("缺少 stdout")?).lines();
    let mut replies = Vec::new();
    for frame in frames {
        let _ = stdin.write_all(format!("{frame}\n").as_bytes()).await;
        if let Ok(Ok(Some(line))) = timeout(Duration::from_secs(2), lines.next_line()).await {
            replies.push(serde_json::from_str(&line)?);
            if replies
                .last()
                .and_then(|v: &Value| v.get("method"))
                .is_some()
            {
                // 通知后还有对应响应帧，继续读一条。
                if let Ok(Ok(Some(next))) = timeout(Duration::from_secs(2), lines.next_line()).await
                {
                    replies.push(serde_json::from_str(&next)?);
                }
            }
        }
    }
    drop(stdin);
    let _ = timeout(TIMEOUT, child.wait()).await;
    let trace = fs::read_to_string(dir.join("live-acp.log")).unwrap_or_default();
    Ok((replies, trace))
}

fn low_tier_setup_frames() -> Vec<Value> {
    vec![
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"sid-1","configId":"model","value":"grok-4.7"}}),
        json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"sid-1","configId":"reasoning_effort","value":"low"}}),
        json!({"jsonrpc":"2.0","id":5,"method":"session/set_config_option","params":{"sessionId":"sid-1","configId":"fast","value":"false"}}),
    ]
}

#[tokio::test]
async fn guard_enforces_low_tier_model_and_prompt_budget() -> Result {
    let (dir, guard, mock) = setup_guard_dir(None).await?;
    let mut frames = low_tier_setup_frames();
    frames.push(json!({"jsonrpc":"2.0","id":6,"method":"session/prompt","params":{"sessionId":"sid-1","prompt":[{"type":"text","text":"ok"}]}}));
    frames.push(json!({"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"sid-1","prompt":[{"type":"text","text":"extra"}]}}));
    let (_, trace) = run_guard_frames(dir.path(), &guard, &mock, "1", &frames).await?;
    let lines: Vec<&str> = trace.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some("prompt grok-4.7[context=256k,reasoning_effort=low,fast=false]")
    );
    assert!(
        lines.iter().any(|l| l.starts_with("拒绝：")),
        "超出单进程推理上限时必须拒绝：{trace}"
    );
    Ok(())
}

#[tokio::test]
async fn guard_blocks_high_fast_model_fallback_and_unconfirmed_prompt() -> Result {
    let (dir, guard, mock) = setup_guard_dir(None).await?;
    let frames = vec![
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":3,"method":"session/set_model","params":{"sessionId":"sid-1","modelId":"grok-4.7[context=256k,reasoning_effort=high,fast=true]"}}),
    ];
    let (_, trace) = run_guard_frames(dir.path(), &guard, &mock, "1", &frames).await?;
    assert!(
        trace.contains("拒绝：驱动回退到 Grok 4.7 high/fast"),
        "{trace}"
    );

    let (dir2, guard2, mock2) = setup_guard_dir(None).await?;
    let frames2 = vec![
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"sid-1","configId":"model","value":"grok-4.7"}}),
        json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"sid-1","configId":"reasoning_effort","value":"low"}}),
        json!({"jsonrpc":"2.0","id":5,"method":"session/set_config_option","params":{"sessionId":"sid-1","configId":"fast","value":"true"}}),
    ];
    let (_, trace2) = run_guard_frames(dir2.path(), &guard2, &mock2, "1", &frames2).await?;
    assert!(
        trace2.contains("拒绝：模型、档位或参数所属线程不匹配"),
        "{trace2}"
    );
    Ok(())
}

#[tokio::test]
async fn guard_scopes_proxy_to_session_with_loopback_proxy_file_only() -> Result {
    let init = vec![json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})];

    let (dir_a, guard_a, mock_a) =
        setup_guard_dir(Some(r#"{"url":"http://127.0.0.1:43210"}"#)).await?;
    let (replies_a, _) = run_guard_frames(dir_a.path(), &guard_a, &mock_a, "1", &init).await?;
    assert_eq!(
        replies_a[0]["result"]["proxy"],
        json!("http://127.0.0.1:43210")
    );

    let (dir_b, guard_b, mock_b) = setup_guard_dir(None).await?;
    let (replies_b, _) = run_guard_frames(dir_b.path(), &guard_b, &mock_b, "1", &init).await?;
    assert_eq!(replies_b[0]["result"]["proxy"], json!(""));

    let (dir_bad, guard_bad, mock_bad) =
        setup_guard_dir(Some(r#"{"url":"http://example.com:8080"}"#)).await?;
    let (_, trace_bad) =
        run_guard_frames(dir_bad.path(), &guard_bad, &mock_bad, "1", &init).await?;
    assert!(
        trace_bad.contains("拒绝：非本机回环代理地址"),
        "{trace_bad}"
    );
    Ok(())
}

#[tokio::test]
async fn guard_distinguishes_vendor_error_tail_from_cli_exit() -> Result {
    let (dir_tail, guard_tail, mock_tail) = setup_guard_dir(None).await?;
    let mut tail_frames = low_tier_setup_frames();
    tail_frames.push(json!({"jsonrpc":"2.0","id":6,"method":"session/prompt","params":{"sessionId":"sid-1","prompt":[{"type":"text","text":"vendor_tail"}]}}));
    let (_, trace_tail) =
        run_guard_frames(dir_tail.path(), &guard_tail, &mock_tail, "1", &tail_frames).await?;
    assert!(
        trace_tail.contains("vendor_error_tail connection"),
        "{trace_tail}"
    );
    assert!(!trace_tail.contains("cli_exit"), "{trace_tail}");

    let (dir_crash, guard_crash, mock_crash) = setup_guard_dir(None).await?;
    let mut crash_frames = low_tier_setup_frames();
    crash_frames.push(json!({"jsonrpc":"2.0","id":6,"method":"session/prompt","params":{"sessionId":"sid-1","prompt":[{"type":"text","text":"crash"}]}}));
    let (_, trace_crash) = run_guard_frames(
        dir_crash.path(),
        &guard_crash,
        &mock_crash,
        "1",
        &crash_frames,
    )
    .await?;
    assert!(trace_crash.contains("cli_exit 42"), "{trace_crash}");
    assert!(!trace_crash.contains("vendor_error_tail"), "{trace_crash}");
    Ok(())
}

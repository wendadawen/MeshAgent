//! `--resume` 续聊回退条件：仅会话明确缺失才新建并清 `external_id`，其余失败原样上抛。

use std::os::unix::fs::PermissionsExt;

use uuid::Uuid;

use super::*;

#[test]
fn only_process_exit_with_missing_session_marker_counts_as_resume_missing() {
    let exited =
        |stderr: &str| ProviderError::Process(format!("{EXIT_REASON_PREFIX}退出: {stderr}"));
    assert!(resume_session_missing(&exited(
        "No conversation found with session ID: sid-old"
    )));
    assert!(resume_session_missing(&exited("Session not found")));
    assert!(!resume_session_missing(&exited("rate limited")));
    assert!(!resume_session_missing(&ProviderError::Process(
        "等待 Claude 控制回包超时".into()
    )));
    assert!(!resume_session_missing(&ProviderError::Process(
        "等待 Claude 控制回包时通道断开".into()
    )));
    assert!(!resume_session_missing(&ProviderError::Process(
        "No conversation found".into()
    )));
    assert!(!resume_session_missing(&ProviderError::Unavailable(
        "no conversation found".into()
    )));
}

struct FakeClaude {
    dir: PathBuf,
    bin: PathBuf,
    log: PathBuf,
}

impl Drop for FakeClaude {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 写入伪 `claude`：带 `--resume` 时按 `on_resume` 行为，否则应答 `initialize`；调用参数记入 `calls.log`。
/// 创建后先执行一次 `--warmup` 空跑，避免 macOS 首次执行新脚本触发安全扫描挤占 500ms 握手超时窗口。
fn fake_claude(on_resume: &str) -> FakeClaude {
    let dir = std::env::temp_dir().join(format!("meshagent-resume-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("创建临时目录");
    let bin = dir.join("claude");
    let log = dir.join("calls.log");
    let log_str = log.display();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--warmup" ]; then exit 0; fi
printf '%s\n' "$*" >> "{log_str}"
case "$*" in *--resume*) {on_resume};; esac
IFS= read -r line
id=${{line#*\"request_id\":\"}}
id=${{id%%\"*}}
printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$id"
while IFS= read -r _; do :; done
"#
    );
    std::fs::write(&bin, script).expect("写入伪 claude");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("授予执行权限");
    let status = std::process::Command::new(&bin)
        .arg("--warmup")
        .status()
        .expect("预热伪 claude 失败");
    assert!(status.success(), "预热伪 claude 应正常退出: {status}");
    FakeClaude { dir, bin, log }
}

fn state_with_bin(
    bin: &std::path::Path,
) -> (Arc<ClaudeState>, mpsc::UnboundedReceiver<DriverEvent>) {
    let (mut state, events) = ClaudeState::for_test(PermissionMode::Auto, Some("sid-old"));
    Arc::get_mut(&mut state).expect("独占状态").bin = bin.to_path_buf();
    (state, events)
}

fn call_lines(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn missing_resume_session_falls_back_to_fresh_and_resets_external_id() {
    let fake = fake_claude(r#"echo "No conversation found with session ID: sid-old" >&2; exit 1"#);
    let (state, mut events) = state_with_bin(&fake.bin);

    state
        .ensure_channel()
        .await
        .expect("会话缺失应回退新建成功");

    let calls = call_lines(&fake.log);
    assert_eq!(calls.len(), 2, "应先续聊失败再新建: {calls:?}");
    assert!(calls[0].contains("--resume") && !calls[1].contains("--resume"));
    assert_eq!(state.external_id.lock().await.as_deref(), None);
    let mut reset = false;
    while let Ok(event) = events.try_recv() {
        reset |= matches!(event, DriverEvent::SessionReset { .. });
    }
    assert!(reset, "回退新建必须发出 SessionReset");
    state.channel.shutdown().await;
}

#[tokio::test]
async fn initialize_timeout_keeps_native_external_id() {
    let fake = fake_claude("while IFS= read -r _; do :; done");
    let (state, mut events) = state_with_bin(&fake.bin);

    let Err(err) = state.ensure_channel().await else {
        panic!("握手超时应上抛");
    };

    assert!(err.to_string().contains("超时"), "{err}");
    assert_eq!(call_lines(&fake.log).len(), 1, "超时不得触发回退新建");
    assert_eq!(state.external_id.lock().await.as_deref(), Some("sid-old"));
    assert!(!matches!(
        events.try_recv(),
        Ok(DriverEvent::SessionReset { .. })
    ));
}

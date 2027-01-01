//! 本机真实 CLI 驱动只读冒烟测试（零 LLM 请求、不消耗 token，发版前手动执行）。
//!
//! 执行方式：
//! `cargo test -p mesh-providers --lib real_ -- --ignored --nocapture`

use mesh_protocol::PermissionMode;

use crate::{AgyDriver, ClaudeDriver, CodexDriver, SessionDriver, SessionLaunchSpec};

#[tokio::test]
#[ignore = "需要本机安装并登录 claude CLI，用于发版前真机只读冒烟验证"]
async fn real_claude_probe_discovers_models() {
    let info = ClaudeDriver::new().probe().await;
    eprintln!(
        "[real_smoke] claude available={} version={:?} default={:?} models={:?}",
        info.available,
        info.version,
        info.default_model,
        info.models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(info.available, "本机 Claude CLI 不可用: {info:?}");
    assert!(
        !info.models.is_empty(),
        "Claude 探针未返回任何模型（可能初始化失败）: {info:?}"
    );
}

#[tokio::test]
#[ignore = "需要本机安装 codex CLI，用于发版前真机只读冒烟验证"]
async fn real_codex_probe_discovers_models() {
    let info = CodexDriver::new().probe().await;
    eprintln!(
        "[real_smoke] codex available={} version={:?} default={:?} models={:?}",
        info.available,
        info.version,
        info.default_model,
        info.models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(info.available, "本机 Codex CLI 不可用: {info:?}");
    assert!(
        !info.models.is_empty(),
        "Codex 探针未返回任何模型: {info:?}"
    );
}

#[tokio::test]
#[ignore = "需要本机安装并登录 agy CLI，用于发版前真机 ACP 握手与模型切换冒烟验证"]
async fn real_agy_probe_and_acp_model_sync() {
    let driver = AgyDriver::new();
    let info = driver.probe().await;
    eprintln!(
        "[real_smoke] agy available={} version={:?} default={:?} models={:?}",
        info.available,
        info.version,
        info.default_model,
        info.models
            .iter()
            .map(|m| (&m.id, &m.efforts))
            .collect::<Vec<_>>()
    );
    assert!(info.available, "本机 Agy CLI 不可用: {info:?}");
    assert!(!info.models.is_empty(), "Agy 探针未返回任何模型: {info:?}");

    // 优先选择首个带推理强度档位的非 default 模型，若无则退回首个非 default 模型。
    let target = info
        .models
        .iter()
        .find(|m| !m.id.eq_ignore_ascii_case("default") && !m.efforts.is_empty())
        .or_else(|| {
            info.models
                .iter()
                .find(|m| !m.id.eq_ignore_ascii_case("default"))
        })
        .expect("Agy 模型列表应包含至少一个非 default 模型");
    let effort = target.efforts.first().map(String::as_str);

    let workdir =
        std::env::temp_dir().join(format!("mesh-agy-smoke-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&workdir).expect("创建临时工作目录失败");

    let spec = SessionLaunchSpec {
        cwd: workdir.clone(),
        model: "default".to_owned(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        permission: PermissionMode::Auto,
        external_id: None,
        mcp_servers: Vec::new(),
        auto_compact: None,
        claude_cache_ttl: None,
        system_prompt: None,
    };
    let (session, _rx) = driver.open(spec).await.expect("打开 Agy ACP 会话失败");

    // 仅做 ACP 握手 + 模型切换 + 切回 default，绝不发 session/prompt，结束后必定回收子进程。
    let run_res: Result<(), String> = async {
        session
            .warm_up()
            .await
            .map_err(|e| format!("agy acp 握手失败: {e}"))?;
        let status = session.process_status().await;
        if !status.alive {
            return Err("agy acp 握手后常驻进程未处于存活态".to_owned());
        }
        eprintln!(
            "[real_smoke] agy acp pid={:?}, 切换模型={} effort={:?}",
            status.pid, target.id, effort
        );
        session
            .set_model(&target.id, effort, false, false, None)
            .await
            .map_err(|e| format!("切换至模型 {} ({effort:?}) 失败: {e}", target.id))?;
        session
            .set_model("default", None, false, false, None)
            .await
            .map_err(|e| format!("切回 default 模型失败: {e}"))?;
        Ok(())
    }
    .await;

    let stop_res = session.stop().await;
    let status_after = session.process_status().await;
    let _ = std::fs::remove_dir_all(&workdir);

    if let Err(err) = run_res {
        panic!("{err}");
    }
    stop_res.expect("关闭 agy acp 进程失败");
    assert!(!status_after.alive, "关闭后 agy acp 进程应已退出");
}

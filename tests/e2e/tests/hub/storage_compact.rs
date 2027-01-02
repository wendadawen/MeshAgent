//! 端到端回归：运行中 Hub 存储统计（`GetHubStorage`）与一键瘦身（`CleanupHubStorage`）。
//!
//! 全链路纯进程内 `SqliteStore` 预置 + 隔离 `MESHAGENT_APP_DATA_DIR` 真实 `mesh-server` 子进程，
//! 零外部 `sqlite3` CLI、零运行态活库并发直写、零硬编码 `/tmp/*` 路径：
//! - 清理遗留与隔离 Electron 浏览器缓存、非活跃 `browser-output/`、遗留 `bg-tokens/` 与孤儿附件；
//! - 保留活动会话、活跃图片附件、活跃 `browser-output/`、`Cookies`、`runtime/bg-tokens/` 与 `secrets/`；
//! - 验证 `GetHubStorage` / `CleanupHubStorage` 统计一致性、`reclaimed_bytes` 与 `other_bytes` 精确差额、
//!   重复执行幂等性，以及清理后活动会话与已归档会话完整可读。
//!
//! 注：无效厂商僵尸行删除、健康子会话解绑与 空闲页增量回收 细粒度断言已由进程内单测
//! `crates/server/src/storage/sqlite/hygiene_tests.rs` 覆盖。

use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_connector::HubPool;
use mesh_protocol::{
    Command, Event, HubStorageStats, ImageAttachment, PermissionMode, ProviderKind, Reply, Session,
    SessionStatus,
};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_server::storage::SqliteStore;
use mesh_transport::MeshDialer;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command as TokioCommand};
use tokio::time::timeout;

use crate::common::*;

const CACHE_BYTES: usize = 4096;
const ELECTRON_CACHE_BYTES: usize = 1536;
const STALE_OUTPUT_BYTES: usize = 2048;
const ACTIVE_OUTPUT_BYTES: usize = 512;
const LEGACY_TOKEN_BYTES: usize = 256;
const ORPHAN_BLOB_BYTES: usize = 1024;

struct ServerProcGuard(Option<Child>);

impl ServerProcGuard {
    async fn wait_exit(&mut self) -> Result<(), String> {
        if let Some(mut child) = self.0.take() {
            let status = timeout(Duration::from_secs(15), child.wait())
                .await
                .map_err(|_| "等待隔离 mesh-server 退出超时".to_owned())?
                .map_err(|e| format!("等待隔离 mesh-server 退出失败: {e}"))?;
            if !status.success() {
                return Err(format!("隔离 mesh-server 退出码异常: {status}"));
            }
        }
        Ok(())
    }
}

impl Drop for ServerProcGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.start_kill();
        }
    }
}

fn seeded_session(id: &str, cwd: &Path, archived: bool) -> Session {
    Session {
        id: id.to_owned(),
        title: id.to_owned(),
        provider: ProviderKind::Mock,
        model: "mock-fast".to_owned(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_models: Default::default(),
        cwd: Some(cwd.display().to_string()),
        permission: PermissionMode::Auto,
        status: SessionStatus::Idle,
        external_id: None,
        parent_id: None,
        archived,
        unread: false,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: false,
        active_bg_tasks: 0,
        running_commands: 0,
        pending_summary: None,
        created_at: 100,
        updated_at: 100,
        last_user_message_at: 100,
    }
}

/// 启动隔离 `MESHAGENT_APP_DATA_DIR` 的真实 `mesh-server` 子进程，防止清理测试触碰宿主机浏览器分区缓存。
async fn spawn_isolated_server(
    data_dir: &Path,
    app_data_dir: &Path,
) -> Result<(ServerProcGuard, String, String, String), String> {
    let bin = find_or_build_server_bin()?;
    let mut cmd = TokioCommand::new(bin);
    cmd.env("MESHAGENT_APP_DATA_DIR", app_data_dir)
        .args([
            "--bind",
            "127.0.0.1:0",
            "--data-dir",
            &data_dir.to_string_lossy(),
            "--name",
            "e2e-storage",
            "--mock-only",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("拉起隔离 mesh-server 失败: {e}"))?;
    let stderr = child.stderr.take().ok_or("缺少 stderr 管道")?;
    let mut lines = BufReader::new(stderr).lines();
    timeout(Duration::from_secs(10), async {
        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|e| format!("读取启动日志失败: {e}"))?
        {
            if line.contains("MeshAgent 后台服务已启动") {
                return Ok::<(), String>(());
            }
        }
        Err("隔离 mesh-server 在输出启动完成日志前提前退出".to_owned())
    })
    .await
    .map_err(|_| "等待隔离 mesh-server 启动日志超时".to_owned())??;
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

    let raw = fs::read_to_string(data_dir.join("server.json"))
        .map_err(|e| format!("读取 server.json 失败: {e}"))?;
    let info: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 server.json 失败: {e}"))?;
    let ws_url = info
        .get("ws_url")
        .and_then(serde_json::Value::as_str)
        .ok_or("server.json 缺少 ws_url")?
        .to_owned();
    let pub_key = info
        .get("pub_key")
        .and_then(serde_json::Value::as_str)
        .ok_or("server.json 缺少 pub_key")?
        .to_owned();
    let code = fs::read_to_string(data_dir.join(FIRST_PAIRING_FILE))
        .map_err(|e| format!("读取首次配对码失败: {e}"))?;
    let token = HubPool::new(Arc::new(MeshDialer))
        .pair(&code, "e2e-storage-link")
        .await
        .map_err(|e| format!("首次配对失败: {e}"))?
        .token
        .ok_or("首次配对未返回凭证")?;
    Ok((ServerProcGuard(Some(child)), ws_url, pub_key, token))
}

fn assert_stats_sum(stats: &HubStorageStats, label: &str) -> Result<(), String> {
    let expected = stats
        .db_bytes
        .saturating_add(stats.browser_cache_bytes)
        .saturating_add(stats.browser_output_bytes)
        .saturating_add(stats.logs_bytes)
        .saturating_add(stats.other_bytes);
    if stats.total_bytes != expected {
        return Err(format!(
            "{label} total_bytes 不一致: 期望 {expected}，实际 {stats:?}"
        ));
    }
    Ok(())
}

fn write_bytes(path: &Path, len: usize, fill: u8) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }
    fs::write(path, vec![fill; len]).map_err(|e| format!("写入 {} 失败: {e}", path.display()))
}

fn count_bin_blobs(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            count += count_bin_blobs(&p);
        } else if p.extension().and_then(|s| s.to_str()) == Some("bin") {
            count += 1;
        }
    }
    count
}

#[tokio::test]
async fn hub_storage_stats_cleanup_reclaims_cache_outputs_and_orphans() -> Result<(), String> {
    let data = temp_dir()?;
    let app_data = temp_dir()?;
    let active_work = temp_dir()?;
    let archived_work = temp_dir()?;
    let active_id = "sess-storage-active";
    let archived_id = "sess-storage-archived";
    let live_png = vec![
        0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 1, 2, 3, 4, 5, 6,
    ];
    let live_b64 = STANDARD.encode(&live_png);
    let active_text = "storage-compact-active-msg";
    let archived_text = "storage-compact-archived-msg";

    // 1. 离线经 SqliteStore 预置活动与已归档会话（均使用隔离 tempdir，并释放库锁后再拉起服务）。
    {
        let store = SqliteStore::open(data.path())
            .await
            .map_err(|e| e.to_string())?;
        store
            .save_session(&seeded_session(active_id, active_work.path(), false))
            .await
            .map_err(|e| e.to_string())?;
        store
            .save_session(&seeded_session(archived_id, archived_work.path(), true))
            .await
            .map_err(|e| e.to_string())?;
        store
            .append_event(
                Some(active_id),
                Event::UserMessage {
                    text: active_text.to_owned(),
                    images: vec![ImageAttachment {
                        name: "keep.png".into(),
                        mime_type: "image/png".into(),
                        data_base64: live_b64.clone(),
                    }],
                    send_key: None,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        store
            .append_event(
                Some(archived_id),
                Event::UserMessage {
                    text: archived_text.to_owned(),
                    images: Vec::new(),
                    send_key: None,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        store.flush_search().await;
        store.close().await;
    }

    let att_dir = data.path().join("attachments");
    assert_eq!(count_bin_blobs(&att_dir), 1, "活动图片附件应已外置落盘");

    // 2. 启动隔离 MESHAGENT_APP_DATA_DIR 的真实 mesh-server（启动卫生清扫已完成）。
    let (mut proc_guard, ws_url, pub_key, token) =
        spawn_isolated_server(data.path(), app_data.path()).await?;
    let hub_id = "e2e-storage-compact";
    let (pool, _) = connect(&ws_url, &pub_key, Some(&token), hub_id).await?;

    // 3. 在启动卫生清扫完成后写入待清理产物与应保留文件，确保由 CleanupHubStorage 实测回收。
    let orphan_blob = att_dir.join("00").join(format!("{}.bin", "0".repeat(64)));
    write_bytes(&orphan_blob, ORPHAN_BLOB_BYTES, b'o')?;
    write_bytes(
        &data.path().join("browser-profile/Cache/entry"),
        CACHE_BYTES,
        b'c',
    )?;
    write_bytes(&data.path().join("browser-profile/Cookies"), 64, b'k')?;
    let electron_cache = app_data
        .path()
        .join("Partitions/meshagent-browser/Cache/entry");
    let electron_cookies = app_data.path().join("Partitions/meshagent-browser/Cookies");
    write_bytes(&electron_cache, ELECTRON_CACHE_BYTES, b'e')?;
    write_bytes(&electron_cookies, 32, b'k')?;
    let stale_output_dir = data.path().join("browser-output").join(archived_id);
    write_bytes(&stale_output_dir.join("snap.png"), STALE_OUTPUT_BYTES, b's')?;
    let active_output = data
        .path()
        .join("browser-output")
        .join(active_id)
        .join("live.png");
    write_bytes(&active_output, ACTIVE_OUTPUT_BYTES, b'l')?;
    write_bytes(
        &data.path().join("bg-tokens/stale.token"),
        LEGACY_TOKEN_BYTES,
        b't',
    )?;
    let live_bg_token = data.path().join("runtime/bg-tokens/live.token");
    write_bytes(&live_bg_token, 48, b'r')?;
    let secret_key = data.path().join("secrets/keep.key");
    write_bytes(&secret_key, 32, b'p')?;

    // 4. 调用 GetHubStorage 核验清理前占用口径。
    let before = rpc_expect!(
        &pool,
        hub_id,
        Command::GetHubStorage,
        Reply::HubStorage(stats) => stats
    );
    assert_stats_sum(&before, "清理前")?;
    assert_eq!(
        before.browser_cache_bytes,
        (CACHE_BYTES + ELECTRON_CACHE_BYTES) as u64
    );
    assert_eq!(
        before.browser_output_bytes,
        (STALE_OUTPUT_BYTES + ACTIVE_OUTPUT_BYTES) as u64
    );
    let expected_other_reclaimed = (ORPHAN_BLOB_BYTES + LEGACY_TOKEN_BYTES) as u64;
    assert!(
        before.other_bytes >= expected_other_reclaimed,
        "清理前 other_bytes 应包含孤儿附件与遗留 bg-tokens（actual={}，expected>={}）",
        before.other_bytes,
        expected_other_reclaimed
    );
    assert!(before.db_bytes > 0, "清理前 db_bytes 应大于 0");

    // 5. 调用 CleanupHubStorage 执行一键瘦身、孤儿附件回收与安全压缩。
    let cleanup = rpc_expect!(
        &pool,
        hub_id,
        Command::CleanupHubStorage,
        Reply::HubStorageCleanup(res) => res
    );
    assert_stats_sum(&cleanup.storage, "清理后")?;
    assert_eq!(cleanup.storage.browser_cache_bytes, 0);
    assert_eq!(
        cleanup.storage.browser_output_bytes,
        ACTIVE_OUTPUT_BYTES as u64
    );
    assert!(
        cleanup.storage.total_bytes < before.total_bytes,
        "总占用应显著下降（before={}，after={}）",
        before.total_bytes,
        cleanup.storage.total_bytes
    );
    assert_eq!(
        before.other_bytes.checked_sub(cleanup.storage.other_bytes),
        Some(expected_other_reclaimed),
        "other_bytes 差额应精确等于孤儿附件与遗留 bg-tokens（before={}，after={}，expected={}）",
        before.other_bytes,
        cleanup.storage.other_bytes,
        expected_other_reclaimed
    );
    assert!(
        cleanup.reclaimed_bytes
            >= (CACHE_BYTES
                + ELECTRON_CACHE_BYTES
                + STALE_OUTPUT_BYTES
                + ORPHAN_BLOB_BYTES
                + LEGACY_TOKEN_BYTES) as u64,
        "reclaimed_bytes 应至少覆盖已删缓存、非活跃输出、孤儿附件与遗留 bg-tokens，实际 {}",
        cleanup.reclaimed_bytes
    );

    // 6. 核验文件系统清理边界与孤儿附件回收。
    assert!(!orphan_blob.exists(), "孤儿附件必须被回收");
    assert!(!electron_cache.exists(), "隔离 Electron 缓存必须被清理");
    assert!(electron_cookies.exists(), "隔离 Electron Cookies 必须保留");
    assert_eq!(count_bin_blobs(&att_dir), 1, "活动会话附件必须保留");
    assert!(
        !data.path().join("bg-tokens").exists(),
        "遗留 bg-tokens 目录应被删除"
    );
    assert!(
        !stale_output_dir.exists(),
        "非活跃会话 browser-output 应被删除"
    );
    assert!(active_output.exists(), "活跃会话 browser-output 必须保留");
    assert!(
        data.path().join("browser-profile/Cookies").exists(),
        "登录 Cookies 必须保留"
    );
    assert!(live_bg_token.exists(), "runtime/bg-tokens 活跃令牌必须保留");
    assert!(secret_key.exists(), "secrets 密钥文件必须保留");

    // 7. 核验活动会话（含外置图片）与已归档会话历史均完好可读。
    let (active_session, active_history) = session_events(&pool, hub_id, active_id).await?;
    assert_eq!(active_session.provider, ProviderKind::Mock);
    let kept_img = active_history.iter().find_map(|env| match &env.event {
        Event::UserMessage { text, images, .. } if text == active_text => {
            images.first().map(|img| img.data_base64.as_str())
        }
        _ => None,
    });
    assert_eq!(
        kept_img,
        Some(live_b64.as_str()),
        "活动会话图片附件必须完整可读"
    );
    let (archived_session, archived_history) = session_events(&pool, hub_id, archived_id).await?;
    assert!(archived_session.archived);
    assert!(
        archived_history.iter().any(
            |env| matches!(&env.event, Event::UserMessage { text, .. } if text == archived_text)
        )
    );

    // 8. 重复执行瘦身幂等性与最终 GetHubStorage 一致性核验。
    let second = rpc_expect!(
        &pool,
        hub_id,
        Command::CleanupHubStorage,
        Reply::HubStorageCleanup(res) => res
    );
    assert_stats_sum(&second.storage, "二次清理后")?;
    assert_eq!(second.storage.browser_cache_bytes, 0);
    assert_eq!(
        second.storage.browser_output_bytes,
        ACTIVE_OUTPUT_BYTES as u64
    );

    let after = rpc_expect!(
        &pool,
        hub_id,
        Command::GetHubStorage,
        Reply::HubStorage(stats) => stats
    );
    assert_stats_sum(&after, "最终查询")?;
    assert_eq!(after.browser_cache_bytes, 0);
    assert_eq!(after.browser_output_bytes, ACTIVE_OUTPUT_BYTES as u64);

    let _ = rpc(&pool, hub_id, Command::StopHub).await?;
    let _ = pool.disconnect(hub_id).await;
    proc_guard.wait_exit().await?;
    Ok(())
}

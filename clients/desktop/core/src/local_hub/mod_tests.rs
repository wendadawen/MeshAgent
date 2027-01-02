//! 同机 Hub 更新闸门、软链防护、快败退出码与停服错误语义单元测试。

use super::*;

#[tokio::test]
async fn update_without_a_live_hub_does_not_request_restart() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let bin = dir.path().join("embedded");
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(bin.clone()),
        ..Default::default()
    });
    assert_eq!(hub.embedded_server_bin(), Some(bin));
    assert!(hub.need_spawn()?);
    assert!(
        !hub.stop_embedded_for_update()
            .await
            .map_err(|e| e.to_string())?
    );
    assert!(hub.need_spawn()?);
    Ok(())
}

#[tokio::test]
async fn update_gate_refcounts_overlapping_and_committed_gates() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(dir.path().join("missing-server")),
        ..Default::default()
    });
    let g1 = hub.enter_update_gate();
    let g2 = hub.enter_update_gate();
    assert!(hub.is_updating());
    drop(g2);
    assert!(hub.is_updating(), "重叠闸门未全部释放前必须保持锁闭");
    let blocked = hub.start().await.expect_err("更新期间应拒绝启动旧版 Hub");
    assert!(blocked.contains("更新"));
    drop(g1);
    assert!(!hub.is_updating());

    let committed = hub.enter_update_gate();
    committed.commit();
    // 已 commit 后再进入并回滚一个临时闸门，不得击穿已提交的锁闭状态。
    let temp = hub.enter_update_gate();
    drop(temp);
    assert!(hub.is_updating());
    assert!(hub.start().await.is_err());
    Ok(())
}

#[tokio::test]
async fn stale_server_file_with_dead_or_unrelated_pid_never_blocks_start() -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| err.to_string())?;
    let addr = listener.local_addr().map_err(|err| err.to_string())?;
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    for pid in [99_999_999_u32, std::process::id()] {
        let stale = format!(r#"{{"ws_url":"ws://{addr}/ws","listen_addr":"{addr}","pid":{pid}}}"#);
        std::fs::write(dir.path().join("server.json"), stale).map_err(|err| err.to_string())?;

        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(dir.path().to_owned()),
            server_bin: Some(dir.path().join("missing-server")),
            port_release_timeout: Some(Duration::from_millis(80)),
            ..Default::default()
        });
        let err = hub
            .start()
            .await
            .expect_err("应跳过陈旧端口文件并继续尝试拉起缺失的测试二进制");
        assert!(
            err.contains("无法启动同机 Hub"),
            "陈旧发现文件不应以端口占用阻断启动: {err}"
        );
        assert!(
            !dir.path().join("server.json").exists(),
            "已死亡或无关 PID 的陈旧 server.json 应被清理"
        );
    }
    drop(listener);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_data_dir_is_rejected_and_new_dir_uses_0700() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().map_err(|err| err.to_string())?;
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&outside).map_err(|err| err.to_string())?;
    let secret = outside.join("server.json");
    std::fs::write(&secret, b"keep").map_err(|err| err.to_string())?;
    let link = root.path().join("symlink-data");
    std::os::unix::fs::symlink(&outside, &link).map_err(|err| err.to_string())?;

    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(link),
        server_bin: Some(root.path().join("missing")),
        ..Default::default()
    });
    let err = hub.start().await.expect_err("符号链接数据目录必须被拒绝");
    assert!(err.contains("符号链接"), "unexpected err: {err}");
    assert!(secret.exists(), "不得跟随软链删除目标 server.json");

    let fresh = root.path().join("fresh-data");
    ensure_private_data_dir(&fresh)?;
    let mode = std::fs::metadata(&fresh)
        .map_err(|err| err.to_string())?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700, "新建数据目录权限应为 0o700，实际 {mode:#o}");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn start_reports_fast_exit_status_and_concurrent_stop_without_waiting_15s()
-> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let script = |name: &str, body: &str| -> Result<_, String> {
        let bin = dir.path().join(name);
        std::fs::write(bin.with_extension("sh"), body).map_err(|err| err.to_string())?;
        std::os::unix::fs::symlink(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../tests/fixtures/run-script.sh"
            ),
            &bin,
        )
        .map_err(|err| err.to_string())?;
        Ok(bin)
    };
    let fast_fail = script("fast-fail", "exit 42")?;

    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(fast_fail),
        ..Default::default()
    });
    let err = tokio::time::timeout(Duration::from_secs(3), hub.start())
        .await
        .map_err(|_| "快败子进程卡满超时未即时报错")?
        .expect_err("秒退子进程应报错");
    assert!(err.contains("意外退出") && err.contains("42"), "err={err}");

    // 模拟已退出托管子进程：stop_embedded_with_plan 必须返回 Ok(false) 而非误返 Ok(true)。
    let exited_child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .map_err(|err| err.to_string())?;
    let exited_pid = exited_child.id();
    *lock_child(&hub.child)? = Some(exited_child);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while stop::is_pid_alive(exited_pid) && tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    assert!(
        !hub.stop_embedded_with_plan(EmbeddedStopPlan::default())
            .await
            .map_err(|e| e.to_string())?,
        "已自行退出的内嵌 Hub 不得误报 stopped=true"
    );

    // 验证 BUG-546：退旧等待循环中旧子进程已退出且其端口仍被占用时，
    // 必须保留 stopped_managed_pid 并按 owns_port 报端口占用，而非强删 server.json。
    let busy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| err.to_string())?;
    let busy_addr = busy_listener.local_addr().map_err(|err| err.to_string())?;
    let old_child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .map_err(|err| err.to_string())?;
    let old_pid = old_child.id();
    let old_meta = format!(
        r#"{{"ws_url":"ws://{busy_addr}/ws","listen_addr":"{busy_addr}","pid":{old_pid}}}"#
    );
    let server_json = dir.path().join("server.json");
    std::fs::write(&server_json, old_meta).map_err(|err| err.to_string())?;
    let wait_old_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while stop::is_pid_alive(old_pid) && tokio::time::Instant::now() < wait_old_deadline {
        tokio::task::yield_now().await;
    }
    let hub_port = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(dir.path().join("missing-server")),
        port_release_timeout: Some(Duration::from_millis(80)),
        ..Default::default()
    });
    *lock_child(&hub_port.child)? = Some(old_child);
    let port_err = tokio::time::timeout(Duration::from_secs(1), hub_port.start())
        .await
        .map_err(|_| "退旧等待循环未即时感知旧子进程退出")?
        .expect_err("应保留 stopped_managed_pid 并报端口占用");
    assert!(port_err.contains("端口"), "unexpected err: {port_err}");
    assert!(server_json.exists(), "端口仍被占用时不应删除 server.json");
    drop(busy_listener);

    // 验证 BUG-197：READY_WAIT 期间进入更新闸门必须立刻停止子进程并报错。
    let sleeper = script(
        "sleeper",
        r#"mkfifo "$MESHAGENT_HOME/hold" && read -r line < "$MESHAGENT_HOME/hold""#,
    )?;
    let hub_gate = std::sync::Arc::new(LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(sleeper.clone()),
        graceful_stop_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    }));
    let gate_task = tokio::spawn({
        let h = std::sync::Arc::clone(&hub_gate);
        async move { h.start().await }
    });
    let wait_gate_spawn = tokio::time::Instant::now() + Duration::from_secs(2);
    while hub_gate.peek_managed_pid().is_none() && tokio::time::Instant::now() < wait_gate_spawn {
        tokio::task::yield_now().await;
    }
    let gate = hub_gate.enter_update_gate();
    let gate_err = tokio::time::timeout(Duration::from_secs(3), gate_task)
        .await
        .map_err(|_| "READY_WAIT 期间进入更新闸门后 start() 卡满超时")?
        .map_err(|err| err.to_string())?
        .expect_err("更新闸门期间应终止旧 Hub 并报错");
    assert!(gate_err.contains("更新"), "err={gate_err}");
    assert!(hub_gate.peek_managed_pid().is_none());
    drop(gate);

    // 并发 stop_managed 夺走 child 时，READY_WAIT 必须立即感知并报错，不卡满 15s。
    let hub2 = std::sync::Arc::new(LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(sleeper),
        graceful_stop_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    }));
    let stopper = std::sync::Arc::clone(&hub2);
    let start_task = tokio::spawn({
        let h = std::sync::Arc::clone(&hub2);
        async move { h.start().await }
    });
    let wait_spawn = tokio::time::Instant::now() + Duration::from_secs(2);
    while hub2.peek_managed_pid().is_none() && tokio::time::Instant::now() < wait_spawn {
        tokio::task::yield_now().await;
    }
    tokio::task::spawn_blocking(move || stopper.stop_managed())
        .await
        .map_err(|err| err.to_string())?;
    let err = tokio::time::timeout(Duration::from_secs(3), start_task)
        .await
        .map_err(|_| "并发 stop_managed 后 start() 卡满超时")?
        .map_err(|err| err.to_string())?
        .expect_err("启动途中被停止应报错");
    assert!(err.contains("停止"), "err={err}");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn stop_embedded_preserves_stopped_running_on_port_timeout() -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| err.to_string())?;
    let addr = listener.local_addr().map_err(|err| err.to_string())?;
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        graceful_stop_timeout: Some(Duration::from_millis(100)),
        port_release_timeout: Some(Duration::from_millis(80)),
        ..Default::default()
    });
    let child = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 30"])
        .spawn()
        .map_err(|err| err.to_string())?;
    *lock_child(&hub.child)? = Some(child);
    let plan = EmbeddedStopPlan {
        target: addr.to_string(),
        verified_reused: None,
    };
    let err = hub
        .stop_embedded_with_plan(plan)
        .await
        .expect_err("端口仍被占用时应返回错误");
    assert!(
        err.stopped_running,
        "已实际杀死托管 Hub 后端口超时必须保留 stopped_running=true"
    );
    drop(listener);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn stop_embedded_rejects_mismatched_reused_plan_without_lying() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        graceful_stop_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    });
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .map_err(|err| err.to_string())?;
    let pid = child.id();
    let plan = EmbeddedStopPlan {
        target: String::new(),
        verified_reused: Some(VerifiedReused {
            pid,
            expected_canon: PathBuf::from("/nonexistent/moved/mesh-server"),
            #[cfg(unix)]
            file_id: None,
        }),
    };
    let res = hub.stop_embedded_with_plan(plan).await;
    let alive_after = stop::is_pid_alive(pid);
    let _ = child.kill();
    let _ = child.wait();
    assert!(alive_after, "路径失配时不得误杀进程");
    let err = res.expect_err("发 0 信号且进程仍存活时不得谎报 Ok(true)");
    assert!(!err.stopped_running);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn status_does_not_reap_exited_child_while_start_lock_is_held() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        ..Default::default()
    });
    let child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 7"])
        .spawn()
        .map_err(|err| err.to_string())?;
    let pid = child.id();
    *lock_child(&hub.child)? = Some(child);

    // 等待子进程变为可回收状态，但不要提前收割。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while stop::is_pid_alive(pid) && tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }

    let guard = hub.start_lock.lock().await;
    let status = hub.status().await;
    assert!(!status.running);
    assert_eq!(hub.peek_managed_pid(), Some(pid));
    drop(guard);

    let reaped = hub
        .reap_exited()?
        .ok_or("status 不应吞掉已退出子进程状态")?;
    assert_eq!(reaped.code(), Some(7));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn status_reap_preserves_last_managed_pid_for_port_guard() -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| err.to_string())?;
    let addr = listener.local_addr().map_err(|err| err.to_string())?;
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .map_err(|err| err.to_string())?;
    let pid = child.id();
    let server_json = dir.path().join("server.json");
    std::fs::write(
        &server_json,
        format!(r#"{{"ws_url":"ws://{addr}/ws","listen_addr":"{addr}","pid":{pid}}}"#),
    )
    .map_err(|err| err.to_string())?;

    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(dir.path().join("missing-server")),
        port_release_timeout: Some(Duration::from_millis(80)),
        ..Default::default()
    });
    *lock_child(&hub.child)? = Some(child);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while stop::is_pid_alive(pid) && tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }

    // status() 调用 reap_exited() 回收子进程后，仍必须保留 last_managed_pid。
    let status = hub.status().await;
    assert!(!status.running);
    assert!(hub.peek_managed_pid().is_none());
    assert_eq!(hub.last_managed_pid(), Some(pid));

    // 后续 start() 仍须等待端口释放，不得删除 server.json。
    let err = hub
        .start()
        .await
        .expect_err("应因端口仍被旧托管进程占用而拒绝启动");
    assert!(err.contains("端口"), "unexpected err: {err}");
    assert!(server_json.exists(), "不得删除仍占用端口的 server.json");
    drop(listener);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn start_does_not_kill_healthy_managed_child_when_server_json_corrupt() -> Result<(), String>
{
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let server_json = dir.path().join("server.json");
    std::fs::write(&server_json, "{truncated").map_err(|err| err.to_string())?;

    let child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .map_err(|err| err.to_string())?;
    let pid = child.id();
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(dir.path().join("missing-server")),
        graceful_stop_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    });
    *lock_child(&hub.child)? = Some(child);

    let err = tokio::time::timeout(Duration::from_secs(4), hub.start())
        .await
        .map_err(|_| "server.json 损坏时 start() 超时")?
        .expect_err("应拒绝强杀并返回损坏错误");
    assert!(err.contains("损坏"), "unexpected err: {err}");
    assert!(stop::is_pid_alive(pid), "不得强杀仍存活的托管子进程");
    assert_eq!(hub.peek_managed_pid(), Some(pid));
    hub.stop_managed();
    Ok(())
}

#[tokio::test]
async fn start_reuse_branch_respects_update_gate_entered_during_probe() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(dir.path().join("missing-server")),
        ..Default::default()
    });
    let gate = hub.enter_update_gate();
    let err = hub.start().await.expect_err("更新闸门期间不得返回 Ok");
    assert!(err.contains("更新"), "unexpected err: {err}");
    drop(gate);
    Ok(())
}

#[tokio::test]
async fn start_waits_for_hub_lock_release_and_preserves_server_json_on_timeout()
-> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let lock_path = dir.path().join(mesh_protocol::HUB_LOCK_FILE);
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| err.to_string())?;
    lock_file.try_lock().map_err(|err| err.to_string())?;
    assert!(activity::is_hub_lock_held(dir.path()).await?);

    let server_json = dir.path().join("server.json");
    std::fs::write(
        &server_json,
        r#"{"ws_url":"ws://127.0.0.1:1/ws","listen_addr":"127.0.0.1:1","pid":99999999}"#,
    )
    .map_err(|err| err.to_string())?;

    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(dir.path().join("missing-server")),
        lock_release_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    });
    let err = hub
        .start()
        .await
        .expect_err("旧 Hub 仍持有 hub.lock 时不得强删发现文件并抢跑拉新");
    assert!(err.contains("退出中"), "unexpected err: {err}");
    assert!(server_json.exists(), "等待锁超时时必须保留 server.json");

    // 释放独占锁后，start() 立即通过等待阶段、清理旧 server.json 并继续执行拉起。
    let _ = lock_file.unlock();
    drop(lock_file);
    assert!(!activity::is_hub_lock_held(dir.path()).await?);
    let next_err = hub
        .start()
        .await
        .expect_err("锁释放后应进入拉起并命中缺失测试二进制错误");
    assert!(
        next_err.contains("无法启动同机 Hub"),
        "unexpected next_err: {next_err}"
    );
    assert!(!server_json.exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn restart_outdated_embedded_refuses_unknown_activity_and_keeps_unrelated_child()
-> Result<(), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| err.to_string())?;
    let addr = listener.local_addr().map_err(|err| err.to_string())?;
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let current_exe = std::env::current_exe().map_err(|err| err.to_string())?;
    std::fs::write(
        dir.path().join("server.json"),
        format!(
            r#"{{"ws_url":"ws://{addr}/ws","listen_addr":"{addr}","pid":{},"version":"0.10.4","embedded":true}}"#,
            std::process::id()
        ),
    )
    .map_err(|err| err.to_string())?;

    let other_child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .map_err(|err| err.to_string())?;
    let other_pid = other_child.id();

    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(current_exe),
        graceful_stop_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    });
    *lock_child(&hub.child)? = Some(other_child);

    // 缺少 runtime/activity.json（活跃状态未知）时必须返回 Ok(false)，且不得丢失其他托管 Child。
    assert!(!hub.restart_outdated_embedded_if_idle("0.10.5").await?);
    assert_eq!(hub.peek_managed_pid(), Some(other_pid));
    hub.stop_managed();
    drop(listener);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn preserve_hub_update_gate_blocks_spawn_without_killing_running_child() -> Result<(), String>
{
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        server_bin: Some(dir.path().join("missing-server")),
        graceful_stop_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    });
    let child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .map_err(|err| err.to_string())?;
    let pid = child.id();
    *lock_child(&hub.child)? = Some(child);

    let gate = hub.enter_update_gate_for(true);
    assert!(hub.is_updating() && !hub.is_stopping_for_update());
    assert!(hub.start().await.is_err_and(|e| e.contains("更新")));
    assert!(
        hub.check_updating_abort()
            .await
            .is_err_and(|e| e.contains("更新"))
    );
    assert!(stop::is_pid_alive(pid), "保活模式不得杀死既有托管 Hub");
    assert_eq!(hub.peek_managed_pid(), Some(pid));

    // commit() 后仍保持阻止新拉但不得强杀既有托管 Hub。
    gate.commit();
    assert!(hub.is_updating() && !hub.is_stopping_for_update());
    assert!(hub.check_updating_abort().await.is_err());
    assert!(stop::is_pid_alive(pid));

    // 若叠加停服替换闸门，则严格升级为停服模式。
    let stop_gate = hub.enter_update_gate();
    assert!(hub.is_stopping_for_update());
    drop(stop_gate);
    assert!(!hub.is_stopping_for_update());
    hub.stop_managed();
    Ok(())
}

/// 升级后首次启动要整理旧库，可能远超平时的就绪时间：进程还在就不能停掉它。
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn slow_first_start_keeps_waiting_for_the_live_hub() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let bin = dir.path().join("slow-hub");
    std::fs::write(&bin, "#!/bin/sh\nexec sleep 30\n").map_err(|err| err.to_string())?;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700))
        .map_err(|err| err.to_string())?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().join("data")),
        server_bin: Some(bin),
        graceful_stop_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    });
    let waited = tokio::time::timeout(Duration::from_secs(120), hub.start()).await;
    assert!(waited.is_err(), "不应提前放弃: {waited:?}");
    assert!(hub.peek_managed_pid().is_some());
    hub.stop_managed();
    Ok(())
}

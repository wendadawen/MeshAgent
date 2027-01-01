//! `session_kit` 单元测试：验证取消唤醒、`ConnSlot` 无锁停机与代号隔离防覆盖 `alive: false`。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

#[tokio::test]
async fn cancellation_wakes_existing_and_late_waiters() {
    let flags = TurnFlags::default();
    let generation = flags.try_begin_turn().unwrap();
    let waiting = flags.wait_cancelled(generation);
    tokio::pin!(waiting);
    tokio::select! { biased;
        _ = &mut waiting => panic!("轮次仍在运行"),
        _ = std::future::ready(()) => {}
    }
    flags.mark_cancelled();
    tokio::time::timeout(Duration::from_secs(1), async {
        waiting.await;
        flags.wait_cancelled(generation).await;
    })
    .await
    .unwrap();
}

struct SlowConn {
    started: Notify,
    release: Notify,
    shutdown_called: AtomicBool,
}

impl SlowConn {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Notify::new(),
            release: Notify::new(),
            shutdown_called: AtomicBool::new(false),
        })
    }
}

impl crate::conn_slot::LiveProcess for SlowConn {
    fn is_closed(&self) -> bool {
        self.shutdown_called.load(Ordering::SeqCst)
    }

    fn is_writable(&self) -> bool {
        !self.is_closed()
    }

    fn pid(&self) -> Option<u32> {
        None
    }

    async fn shutdown(&self) {
        self.shutdown_called.store(true, Ordering::SeqCst);
        self.started.notify_one();
        self.release.notified().await;
    }
}

#[tokio::test]
async fn shutdown_does_not_hold_slot_lock_while_reaping() {
    let slot = Arc::new(ConnSlot::default());
    let conn = SlowConn::new();
    slot.set(Arc::clone(&conn)).await;
    let task = tokio::spawn({
        let slot = Arc::clone(&slot);
        async move { slot.shutdown().await }
    });
    conn.started.notified().await;

    let probe = async {
        assert!(slot.get_alive().await.is_none());
        assert!(!slot.is_current(&conn).await);
    };
    tokio::time::timeout(Duration::from_secs(2), probe)
        .await
        .expect("shutdown 期间槽位查询不应被阻塞");

    conn.release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("shutdown 应在连接释放后返回")
        .expect("shutdown 任务异常");
}

#[tokio::test]
async fn stale_detach_shutdown_never_overrides_new_conn_alive_state() {
    let slot = Arc::new(ConnSlot::default());
    let flags = Arc::new(TurnFlags::default());
    let (tx, mut rx) = mpsc::unbounded_channel();

    let old_conn = SlowConn::new();
    let new_conn = SlowConn::new();
    slot.install_and_notify(Arc::clone(&old_conn), &flags, &tx)
        .await
        .expect("安装旧连接");
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ProcessStateChanged { alive: true })
    ));

    // 启动旧连接摘槽停机并卡在 shutdown().await。
    let detach_task = tokio::spawn({
        let slot = Arc::clone(&slot);
        let old = Arc::clone(&old_conn);
        let tx = tx.clone();
        let flags = Arc::clone(&flags);
        async move {
            slot.detach_if_and_shutdown(|cur| Arc::ptr_eq(cur, &old), &tx, &flags)
                .await
        }
    });
    old_conn.started.notified().await;

    // 期间新连接装入并在槽锁内原子广播 alive: true。
    slot.install_and_notify(Arc::clone(&new_conn), &flags, &tx)
        .await
        .expect("安装新连接");

    // 放行旧连接 shutdown，旧连接绝不能补发 alive: false 覆盖新连接状态。
    old_conn.release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), detach_task)
            .await
            .expect("detach 完成")
            .expect("detach 无 panic")
    );

    let first = rx.try_recv().expect("应收到新连接的 alive: true");
    assert!(matches!(
        first,
        DriverEvent::ProcessStateChanged { alive: true }
    ));
    assert!(
        rx.try_recv().is_err(),
        "旧连接延迟收尾不应再发出 alive: false 覆盖新连接"
    );
}

#[tokio::test]
async fn on_conn_closed_shuts_down_detached_conn_and_respects_generation() {
    let slot = Arc::new(ConnSlot::default());
    let flags = Arc::new(TurnFlags::default());
    let (tx, mut rx) = mpsc::unbounded_channel();

    let old_conn = SlowConn::new();
    slot.install_and_notify(Arc::clone(&old_conn), &flags, &tx)
        .await
        .expect("安装旧连接");
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ProcessStateChanged { alive: true })
    ));

    let closed_task = tokio::spawn({
        let slot = Arc::clone(&slot);
        let old = Arc::clone(&old_conn);
        let tx = tx.clone();
        let flags = Arc::clone(&flags);
        async move {
            on_conn_closed(
                &slot,
                |cur| Arc::ptr_eq(cur, &old),
                ConnClosed {
                    driver: "Test",
                    stderr: "",
                    mcp_servers: &[],
                    flags: &flags,
                    events: &tx,
                },
                |_, _, _| std::future::ready(()),
            )
            .await
        }
    });
    old_conn.started.notified().await;
    assert!(
        old_conn.shutdown_called.load(Ordering::SeqCst),
        "on_conn_closed 必须主动调用 shutdown 回收底层子进程"
    );

    // 若关闭期间无新连接装入，应正常广播 alive: false。
    old_conn.release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), closed_task)
            .await
            .expect("on_conn_closed 完成")
            .expect("无 panic")
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ProcessStateChanged { alive: false })
    ));
}

#[tokio::test]
async fn on_conn_closed_skips_unbound_or_new_conn_turn_and_stopped_offline_event() {
    let slot = Arc::new(ConnSlot::default());
    let flags = Arc::new(TurnFlags::default());
    let (tx, mut rx) = mpsc::unbounded_channel();

    let old_conn = SlowConn::new();
    slot.install_and_notify(Arc::clone(&old_conn), &flags, &tx)
        .await
        .expect("安装旧连接");
    let _ = rx.try_recv();
    // 新轮 T2 尚未绑定到旧连接（或已绑定其他连接代号）。
    let t2 = flags.try_begin_turn().expect("begin T2");
    assert!(flags.bind_conn(t2, 999));

    let finish_called = AtomicBool::new(false);
    old_conn.release.notify_one();
    assert!(
        on_conn_closed(
            &slot,
            |cur| Arc::ptr_eq(cur, &old_conn),
            ConnClosed {
                driver: "Test",
                stderr: "boom",
                mcp_servers: &[],
                flags: &flags,
                events: &tx,
            },
            |_, _, _| {
                finish_called.store(true, Ordering::SeqCst);
                std::future::ready(())
            },
        )
        .await
    );
    assert!(
        !finish_called.load(Ordering::SeqCst),
        "旧连接收尾绝不能误杀新轮 T2"
    );
    assert!(flags.running(t2));
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ProcessStateChanged { alive: false })
    ));

    // 主动停机态下 on_conn_closed 不得再广播 alive: false。
    let last_conn = SlowConn::new();
    slot.install_and_notify(Arc::clone(&last_conn), &flags, &tx)
        .await
        .expect("安装新连接");
    let _ = rx.try_recv();
    flags.mark_stopped();
    last_conn.release.notify_one();
    assert!(
        on_conn_closed(
            &slot,
            |cur| Arc::ptr_eq(cur, &last_conn),
            ConnClosed {
                driver: "Test",
                stderr: "",
                mcp_servers: &[],
                flags: &flags,
                events: &tx,
            },
            |_, _, _| std::future::ready(()),
        )
        .await
    );
    assert!(rx.try_recv().is_err(), "停机态不得广播 alive: false");
}

#[tokio::test]
async fn bind_turn_is_atomic_with_detach_and_rejects_cancelled_turn() {
    let slot = ConnSlot::default();
    let flags = TurnFlags::default();
    let (tx, _rx) = mpsc::unbounded_channel();
    let conn = SlowConn::new();
    slot.install_and_notify(Arc::clone(&conn), &flags, &tx)
        .await
        .expect("安装连接");

    let t1 = flags.try_begin_turn().expect("begin T1");
    let conn_gen = slot
        .bind_turn(&conn, &flags, t1)
        .await
        .expect("活跃连接绑定成功");
    assert_eq!(flags.current_for_conn(conn_gen), Some(t1));

    // 连接摘除后 bind_turn 必须返回 None，不再错误绑定旧连接代号。
    let detached = slot
        .take_if(|cur| Arc::ptr_eq(cur, &conn))
        .await
        .expect("摘除连接");
    assert_eq!(detached.generation(), conn_gen);
    let _ = flags.finish_turn(t1);
    let t2 = flags.try_begin_turn().expect("begin T2");
    assert_eq!(slot.bind_turn(&conn, &flags, t2).await, None);
    assert_eq!(flags.current_for_conn(conn_gen), None);

    // 新连接安装但轮次已取消时，bind_turn 必须拒绝绑定。
    let conn2 = SlowConn::new();
    slot.install_and_notify(Arc::clone(&conn2), &flags, &tx)
        .await
        .expect("安装新连接");
    assert_eq!(flags.mark_cancelled(), Some(t2));
    assert_eq!(slot.bind_turn(&conn2, &flags, t2).await, None);
}

#[tokio::test]
async fn get_alive_for_turn_rejects_replaced_connection() {
    let slot = ConnSlot::default();
    let flags = TurnFlags::default();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let conn1 = SlowConn::new();
    slot.install_and_notify(Arc::clone(&conn1), &flags, &tx)
        .await
        .expect("安装 conn1");
    let _ = rx.try_recv();
    let t1 = flags.try_begin_turn().expect("begin T1");
    assert!(slot.bind_turn(&conn1, &flags, t1).await.is_some());
    let hit = slot
        .get_alive_for_turn(&flags, t1)
        .await
        .expect("同连接同轮次应命中");
    assert!(Arc::ptr_eq(&hit, &conn1));

    // warm_up 装入 conn2 后，旧轮 t1 仍绑定 conn1 代号，get_alive_for_turn 必须返回 None。
    conn1.release.notify_one();
    let conn2 = SlowConn::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        slot.install_and_notify(Arc::clone(&conn2), &flags, &tx),
    )
    .await
    .expect("安装 conn2 不得超时")
    .expect("安装 conn2");
    assert!(slot.get_alive_for_turn(&flags, t1).await.is_none());
    // 替换活跃连接会先发射 TurnFinished 收尾旧轮次，再发射 ProcessStateChanged { alive: true }。
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::TurnFinished { ok: false, .. })
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ProcessStateChanged { alive: true })
    ));

    // 已关闭的死连接必须在槽锁内被拒装且不得广播 alive: true 或覆写原槽位。
    let dead = SlowConn::new();
    dead.shutdown_called.store(true, Ordering::SeqCst);
    dead.release.notify_one();
    assert!(
        slot.install_and_notify(Arc::clone(&dead), &flags, &tx)
            .await
            .is_err()
    );
    assert!(slot.is_current(&conn2).await);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn was_cancelled_preserves_normal_history_after_stop_and_detects_stdin_timeout_exits() {
    let flags = TurnFlags::default();
    let t1 = flags.try_begin_turn().expect("begin T1");
    assert_eq!(flags.finish_turn(t1), Some(false));
    let t2 = flags.try_begin_turn().expect("begin T2");
    flags.mark_stopped();
    assert!(
        !flags.was_cancelled(t1),
        "stop() 不得把已正常结束的历史轮次覆盖为 cancelled"
    );
    assert!(
        flags.was_cancelled(t2),
        "stop() 命中在途轮次须记录 cancelled"
    );
    assert!(!flags.was_cancelled(0));

    assert!(is_channel_exit_detail("等待子进程输入管道锁超时"));
    assert!(is_channel_exit_detail("写入子进程输入管道超时"));

    // spawn_cancel_grace 在超时时回调，并在正常收尾时零延迟跳过回调。
    let fired = Arc::new(AtomicBool::new(false));
    let state = Arc::new(TurnFlags::default());
    let g1 = state.try_begin_turn().expect("g1");
    let done = Arc::new(Notify::new());
    spawn_cancel_grace(Arc::clone(&state), |s| s, g1, Duration::from_millis(20), {
        let fired = Arc::clone(&fired);
        let done = Arc::clone(&done);
        move |s, turn_gen| async move {
            fired.store(true, Ordering::SeqCst);
            let _ = s.finish_turn(turn_gen);
            done.notify_one();
        }
    });
    tokio::time::timeout(Duration::from_secs(1), done.notified())
        .await
        .expect("看门狗超时应触发回调");
    assert!(fired.load(Ordering::SeqCst));
}

#[tokio::test]
async fn finish_turn_wakes_wait_cancelled_and_install_closes_orphaned_turn() {
    let flags = Arc::new(TurnFlags::default());
    let t1 = flags.try_begin_turn().expect("begin T1");
    let waiter = tokio::spawn({
        let flags = Arc::clone(&flags);
        async move { flags.wait_cancelled(t1).await }
    });
    tokio::task::yield_now().await;
    assert_eq!(flags.finish_turn(t1), Some(false));
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("finish_turn 必须唤醒 wait_cancelled")
        .expect("waiter join");

    // 替换仍绑定活跃轮次的旧连接时，旧轮次必须立刻收尾并发出 TurnFinished，不得锁死新轮次。
    let slot = ConnSlot::default();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let old_conn = SlowConn::new();
    old_conn.release.notify_one();
    slot.install_and_notify(Arc::clone(&old_conn), &flags, &tx)
        .await
        .expect("install old");
    let _ = rx.try_recv();
    let t2 = flags.try_begin_turn().expect("begin T2");
    assert!(slot.bind_turn(&old_conn, &flags, t2).await.is_some());

    let new_conn = SlowConn::new();
    new_conn.release.notify_one();
    slot.install_and_notify(Arc::clone(&new_conn), &flags, &tx)
        .await
        .expect("install new");
    assert!(!flags.is_active(), "旧轮次不得保持 active 锁死会话");
    let mut saw_finished = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, DriverEvent::TurnFinished { ok: false, .. }) {
            saw_finished = true;
        }
    }
    assert!(saw_finished, "替换活跃连接必须发射 TurnFinished");
}

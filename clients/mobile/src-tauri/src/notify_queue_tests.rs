use super::*;
use mesh_connector::notify::{NotifyTarget, NotifyTargetKind, TAP_ACTION_ID};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(2);

fn summary_payload(title: &str) -> NotificationPayload {
    NotificationPayload {
        title: title.into(),
        body: String::new(),
        target: NotifyTarget::hub_summary("h", NotifyTargetKind::Done),
        silent: false,
    }
}

fn plain_payload(title: &str) -> NotificationPayload {
    NotificationPayload {
        title: title.into(),
        body: String::new(),
        target: None,
        silent: false,
    }
}

fn push_plain(queue: &MobileNotifyQueue, title: &str) -> Result<(), String> {
    let (done, _rx) = oneshot::channel();
    queue
        .tx
        .try_send(NotifyOp::Show(ShowTask {
            id: None,
            token: 0,
            payload: plain_payload(title),
            context: "测试",
            done,
        }))
        .map_err(|e| e.to_string())
}

async fn wait_until(label: &str, mut cond: impl FnMut() -> bool) -> Result<(), String> {
    tokio::time::timeout(WAIT, async {
        while !cond() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("等待条件超时: {label}"))
}

#[tokio::test]
async fn queue_executes_fifo_suppresses_canceled_and_shuts_down_cleanly()
-> Result<(), Box<dyn std::error::Error>> {
    let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut first_gate = Some((entered_tx, release_rx));
    let (show_log, remove_log) = (Arc::clone(&log), Arc::clone(&log));
    let (queue, join) = MobileNotifyQueue::start(
        move |id, payload, _| {
            if let Some((entered, release)) = first_gate.take() {
                let _ = entered.send(());
                let _ = release.blocking_recv();
            }
            show_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("show:{id:?}:{}", payload.title));
            true
        },
        move |ids| {
            remove_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("remove:{ids:?}"));
        },
    );

    let engine = Arc::new(NotifyEngine::new());
    let first_task = {
        let (q, e) = (queue.clone(), Arc::clone(&engine));
        tokio::spawn(async move { q.deliver_async(&e, summary_payload("首次"), "测试").await })
    };
    tokio::time::timeout(WAIT, entered_rx).await??;

    let second_task = {
        let (q, e) = (queue.clone(), Arc::clone(&engine));
        tokio::spawn(async move {
            let p = NotificationPayload {
                title: "会被撤回".into(),
                body: String::new(),
                target: NotifyTarget::new("h", Some("s1"), NotifyTargetKind::Done, None, None),
                silent: false,
            };
            q.deliver_async(&e, p, "测试").await
        })
    };
    wait_until("live_tokens == 2", || {
        queue
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .live_tokens
            .len()
            == 2
    })
    .await?;
    let (dismissed, _) = engine.dismiss_session("h", "s1");
    assert_eq!(dismissed.len(), 1);
    let canceled_id = dismissed[0];
    queue.enqueue_refresh(vec![(canceled_id, plain_payload("过期刷新"))]);
    queue.enqueue_remove(vec![canceled_id]);
    let _ = release_tx.send(());
    assert!(tokio::time::timeout(WAIT, first_task).await??);
    assert!(!tokio::time::timeout(WAIT, second_task).await??);
    wait_until("log len == 2", || {
        log.lock().unwrap_or_else(PoisonError::into_inner).len() == 2
    })
    .await?;
    assert_eq!(
        *log.lock().unwrap_or_else(PoisonError::into_inner),
        vec![
            format!("show:Some({FIRST_NOTIFICATION_ID}):首次"),
            format!("remove:[{canceled_id}]"),
        ]
    );
    queue.shutdown();
    tokio::time::timeout(WAIT, join).await??;
    Ok(())
}

#[tokio::test]
async fn show_ack_timeout_recycles_target_and_blocks_late_ghost_popup()
-> Result<(), Box<dyn std::error::Error>> {
    let shown = Arc::new(Mutex::new(Vec::new()));
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut gate = Some((entered_tx, release_rx));
    let shown_log = Arc::clone(&shown);
    let (queue, join) = MobileNotifyQueue::start(
        move |id, payload, _| {
            if payload.title == "阻塞"
                && let Some((entered, release)) = gate.take()
            {
                let _ = entered.send(());
                let _ = release.blocking_recv();
            }
            shown_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((id, payload.title));
            true
        },
        |_| {},
    );

    let engine = Arc::new(NotifyEngine::new());
    let blocker = {
        let (q, e) = (queue.clone(), Arc::clone(&engine));
        tokio::spawn(async move {
            q.deliver_with_timeout(&e, summary_payload("阻塞"), "测试", Duration::from_secs(5))
                .await
        })
    };
    tokio::time::timeout(WAIT, entered_rx).await??;

    let p2 = NotificationPayload {
        title: "迟到幽灵".into(),
        body: String::new(),
        target: NotifyTarget::new("h", Some("s-timeout"), NotifyTargetKind::Done, None, None),
        silent: false,
    };
    assert!(
        !queue
            .deliver_with_timeout(&engine, p2, "测试", Duration::from_millis(30))
            .await
    );
    assert!(
        engine
            .resolve_click(TAP_ACTION_ID, Some(FIRST_NOTIFICATION_ID + 1), |_| true)
            .is_none()
    );
    let _ = release_tx.send(());
    assert!(tokio::time::timeout(WAIT, blocker).await??);
    queue.shutdown();
    tokio::time::timeout(WAIT, join).await??;
    assert_eq!(
        *shown.lock().unwrap_or_else(PoisonError::into_inner),
        vec![(Some(FIRST_NOTIFICATION_ID), "阻塞".into())]
    );
    Ok(())
}

#[tokio::test]
async fn full_bounded_queue_never_drops_remove_active() -> Result<(), Box<dyn std::error::Error>> {
    let removed = Arc::new(Mutex::new(Vec::<i32>::new()));
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut gate = Some((entered_tx, release_rx));
    let removed_log = Arc::clone(&removed);
    let (queue, join) = MobileNotifyQueue::start(
        move |_, _, _| {
            if let Some((entered, release)) = gate.take() {
                let _ = entered.send(());
                let _ = release.blocking_recv();
            }
            true
        },
        move |ids| {
            removed_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(ids);
        },
    );

    push_plain(&queue, "hold")?;
    tokio::time::timeout(WAIT, entered_rx).await??;
    for i in 0..QUEUE_CAP {
        push_plain(&queue, &format!("fill-{i}"))?;
    }
    queue.enqueue_remove(vec![FIRST_NOTIFICATION_ID + 99]);
    let _ = release_tx.send(());
    wait_until("pending remove drained", || {
        !removed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    })
    .await?;
    assert_eq!(
        *removed.lock().unwrap_or_else(PoisonError::into_inner),
        vec![FIRST_NOTIFICATION_ID + 99]
    );
    queue.shutdown();
    tokio::time::timeout(WAIT, join).await??;
    Ok(())
}

#[tokio::test]
async fn inflight_show_timeout_and_reused_slot_failure_retract_orphan_card()
-> Result<(), Box<dyn std::error::Error>> {
    let removed = Arc::new(Mutex::new(Vec::<i32>::new()));
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut gate = Some((entered_tx, release_rx));
    let mut show_count = 0usize;
    let rem_log = Arc::clone(&removed);
    let (queue, join) = MobileNotifyQueue::start(
        move |_, _, _| {
            show_count += 1;
            if show_count == 1
                && let Some((entered, release)) = gate.take()
            {
                let _ = entered.send(());
                let _ = release.blocking_recv();
                return true;
            }
            show_count != 3
        },
        move |ids| {
            rem_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(ids);
        },
    );

    let engine = Arc::new(NotifyEngine::new());
    let first_fut = queue.deliver_with_timeout(
        &engine,
        summary_payload("超时在途"),
        "测试",
        Duration::from_millis(30),
    );
    tokio::pin!(first_fut);
    tokio::select! {
        _ = entered_rx => {}
        _ = &mut first_fut => return Err("首条应先进入 show_fn".into()),
    }
    assert!(!first_fut.await);
    let _ = release_tx.send(());
    wait_until("inflight timeout retract", || {
        !removed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    })
    .await?;
    assert!(
        removed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&FIRST_NOTIFICATION_ID)
    );
    removed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();

    assert!(
        queue
            .deliver_async(&engine, summary_payload("旧1条"), "测试")
            .await
    );
    assert!(
        !queue
            .deliver_async(&engine, summary_payload("新2条失败"), "测试")
            .await
    );
    wait_until("reused failure retract", || {
        !removed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    })
    .await?;
    assert_eq!(
        *removed.lock().unwrap_or_else(PoisonError::into_inner),
        vec![FIRST_NOTIFICATION_ID]
    );
    assert!(
        engine
            .resolve_click(TAP_ACTION_ID, Some(FIRST_NOTIFICATION_ID), |_| true)
            .is_none()
    );
    queue.shutdown();
    tokio::time::timeout(WAIT, join).await??;
    Ok(())
}

#[tokio::test]
async fn full_queue_never_evicts_old_and_stale_refresh_never_overwrites_newer()
-> Result<(), Box<dyn std::error::Error>> {
    let shown = Arc::new(Mutex::new(Vec::<(Option<i32>, String)>::new()));
    let removed = Arc::new(Mutex::new(Vec::<i32>::new()));
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut gate = Some((entered_tx, release_rx));
    let (shown_log, rem_log) = (Arc::clone(&shown), Arc::clone(&removed));
    let (queue, join) = MobileNotifyQueue::start(
        move |id, payload, _| {
            if payload.title == "阻塞"
                && let Some((entered, release)) = gate.take()
            {
                let _ = entered.send(());
                let _ = release.blocking_recv();
            }
            shown_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((id, payload.title));
            true
        },
        move |ids| {
            rem_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(ids);
        },
    );

    let engine = Arc::new(NotifyEngine::new());
    let _ = engine.take_pending();
    assert!(
        queue
            .deliver_async(&engine, summary_payload("初始"), "测试")
            .await
    );
    let sum_id = FIRST_NOTIFICATION_ID;
    push_plain(&queue, "阻塞")?;
    tokio::time::timeout(WAIT, entered_rx).await??;
    queue.enqueue_refresh(vec![(sum_id, plain_payload("有 1 条"))]);
    queue.enqueue_refresh(vec![(sum_id, plain_payload("有 2 条"))]);
    let mut filled = 0usize;
    while push_plain(&queue, &format!("pad-{filled}")).is_ok() {
        filled += 1;
    }
    assert!(filled > 0);
    assert!(
        !queue
            .deliver_async(&engine, summary_payload("溢出应拒"), "测试")
            .await
    );
    assert!(
        removed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
    assert!(
        engine
            .resolve_click(TAP_ACTION_ID, Some(sum_id), |_| true)
            .is_some()
    );
    let _ = release_tx.send(());
    wait_until("newer refresh shown", || {
        shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(_, t)| t == "有 2 条")
    })
    .await?;
    assert!(
        !shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(_, t)| t == "有 1 条")
    );
    queue.shutdown();
    tokio::time::timeout(WAIT, join).await??;
    Ok(())
}

#[tokio::test]
async fn failed_show_blocks_trailing_refresh_and_refresh_shutdown_retracts()
-> Result<(), Box<dyn std::error::Error>> {
    let popped = Arc::new(Mutex::new(Vec::<String>::new()));
    let removed = Arc::new(Mutex::new(Vec::<i32>::new()));
    let (fail_in, fail_rx) = oneshot::channel();
    let (fail_go, fail_go_rx) = oneshot::channel();
    let (ref_in, ref_rx) = oneshot::channel();
    let (ref_go, ref_go_rx) = oneshot::channel();
    let (mut fg, mut rg) = (Some((fail_in, fail_go_rx)), Some((ref_in, ref_go_rx)));
    let (pop_log, rem_log) = (Arc::clone(&popped), Arc::clone(&removed));
    let (queue, join) = MobileNotifyQueue::start(
        move |_, p, _| {
            if p.title == "会失败"
                && let Some((tx, rx)) = fg.take()
            {
                let _ = tx.send(());
                let _ = rx.blocking_recv();
                return false;
            }
            if p.title == "停机竞态刷新"
                && let Some((tx, rx)) = rg.take()
            {
                let _ = tx.send(());
                let _ = rx.blocking_recv();
            }
            pop_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(p.title);
            true
        },
        move |ids| {
            rem_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(ids);
        },
    );

    let engine = Arc::new(NotifyEngine::new());
    let _ = engine.take_pending();
    // 1. Show 失败（reused_live == false）且队列紧随 RefreshSummaries：刷新必须被抑制且补撤。
    let t1 = {
        let (q, e) = (queue.clone(), Arc::clone(&engine));
        tokio::spawn(async move { q.deliver_async(&e, summary_payload("会失败"), "测试").await })
    };
    tokio::time::timeout(WAIT, fail_rx)
        .await
        .map_err(|_| "fail_rx timeout")??;
    queue.enqueue_refresh(vec![(FIRST_NOTIFICATION_ID, plain_payload("抢跑刷新"))]);
    let _ = fail_go.send(());
    assert!(
        !tokio::time::timeout(WAIT, t1)
            .await
            .map_err(|_| "t1 timeout")??
    );
    wait_until("failed show retract", || {
        !removed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    })
    .await?;
    assert!(
        popped
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
    assert!(
        engine
            .resolve_click(TAP_ACTION_ID, Some(FIRST_NOTIFICATION_ID), |_| true)
            .is_none()
    );
    removed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();

    // 2. RefreshSummaries 执行期间 shutdown() 清空令牌，返回 true 后必须补调 remove_active。
    assert!(
        queue
            .deliver_async(&engine, summary_payload("正常"), "测试")
            .await
    );
    let norm_id = *queue
        .gate
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .live_tokens
        .keys()
        .next()
        .ok_or("缺少正常通知 ID")?;
    queue.enqueue_refresh(vec![(norm_id, plain_payload("停机竞态刷新"))]);
    tokio::time::timeout(WAIT, ref_rx)
        .await
        .map_err(|_| format!("ref_rx timeout (norm_id={norm_id})"))??;
    queue.shutdown();
    let _ = ref_go.send(());
    tokio::time::timeout(WAIT, join)
        .await
        .map_err(|_| "join timeout")??;
    assert_eq!(
        *removed.lock().unwrap_or_else(PoisonError::into_inner),
        vec![norm_id]
    );
    Ok(())
}

#[tokio::test]
async fn five_decisions_and_two_done() {
    let tray = Arc::new(Mutex::new(HashSet::new()));
    let show = tray.clone();
    let remove = tray.clone();
    let (q, join) = MobileNotifyQueue::start(
        move |id, _, _| {
            show.lock().unwrap().insert(id.unwrap());
            true
        },
        move |ids| {
            for id in ids {
                remove.lock().unwrap().remove(&id);
            }
        },
    );
    let e = NotifyEngine::new();
    for i in 1..=7 {
        let k = if i <= 5 {
            NotifyTargetKind::Approval
        } else {
            NotifyTargetKind::Done
        };
        let p = NotificationPayload {
            target: NotifyTarget::new("h", Some(&format!("s{i}")), k, Some("t"), Some("req")),
            ..plain_payload("提示")
        };
        assert_eq!(q.deliver_async(&e, p, "验证").await, i <= 5);
    }
    assert_eq!(tray.lock().unwrap().len(), 5);
    assert!(e.dismiss_informational().is_empty());
    q.shutdown();
    tokio::time::timeout(WAIT, join).await.unwrap().unwrap();
}

#[tokio::test]
async fn tap_releases_gate() {
    let (q, join) = MobileNotifyQueue::start(|_, _, _| true, |_| {});
    let e = NotifyEngine::new();
    for i in 0..40 {
        let p = NotificationPayload {
            target: NotifyTarget::new(
                "h",
                Some("s"),
                NotifyTargetKind::Done,
                Some(&format!("t{i}")),
                None,
            ),
            ..plain_payload("提示")
        };
        assert!(q.deliver_async(&e, p, "验证").await);
        let _ = q.consume_click(&e, FIRST_NOTIFICATION_ID + i, |_| true);
        q.enqueue_remove(e.dismiss_informational());
        q.enqueue_remove(e.dismiss_session("h", "s").0);
    }
    assert_eq!(q.gate.lock().unwrap().live_tokens.len(), 0);
    q.shutdown();
    tokio::time::timeout(WAIT, join).await.unwrap().unwrap();
}

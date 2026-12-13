//! 后台任务重启恢复与核实逻辑：
//! - 仅恢复有效未归档会话；归档或不存在会话的残留快照直接删除，绝不复活；
//! - 遗留运行中命令不按旧 PID 停止或重跑，明确标记为重启中断；
//! - 已逾期定时器先将 `Completed` 持久化落盘成功后再提交内存并补发一次带逾期标记的唤醒；
//! - 未到点定时器按剩余时间重新挂起，继续遵守取消/归档/到点互斥约束。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use mesh_protocol::{BgTaskKind, BgTaskStatus};
use tokio::sync::watch;

use crate::workspace::bg_tasks::BackgroundTaskManager;
use crate::workspace::bg_tasks::store::{
    PersistedTask, SNAPSHOT_VERSION, SessionSnapshot, is_valid_session_id,
};
use crate::workspace::bg_tasks::task::{
    MAX_FINISHED_PER_SESSION, MAX_RUNNING_PER_SESSION, ManagedTask, SessionTasks,
    prune_finished_locked, prune_persisted_tasks, retain_recent,
};
use crate::workspace::bg_util::format_elapsed;

pub(super) const INTERRUPTED_LOG_NOTE: &str =
    "[Hub 重启中断] 进程归属无法核实，已标记中断，未自动重新执行。";

pub(super) fn format_timer_wake_message(name: &str, id: &str, prompt: &str) -> String {
    format!("[定时唤醒] 「{name}」（task_id: {id}）已到点：\n{prompt}")
}

pub(super) fn format_overdue_wake_message(
    name: &str,
    id: &str,
    overdue_ms: i64,
    prompt: &str,
) -> String {
    let delay = format_elapsed(overdue_ms);
    format!(
        "[定时唤醒·已逾期] 「{name}」（task_id: {id}）原定时间已过（逾期 {delay}），现补发一次唤醒：\n{prompt}"
    )
}

fn format_overdue_log_note(overdue_ms: i64) -> String {
    let delay = format_elapsed(overdue_ms);
    format!("[已逾期] 原定时间已过（逾期 {delay}），已补发一次唤醒。")
}

struct PreparedTask {
    task: Arc<ManagedTask>,
    future_timer: Option<(watch::Receiver<bool>, Duration)>,
    overdue_wake: Option<String>,
}

pub(super) async fn restore_all(mgr: &Arc<BackgroundTaskManager>, active_session_ids: &[String]) {
    let active: HashSet<&str> = active_session_ids.iter().map(String::as_str).collect();
    let now = Utc::now().timestamp_millis();

    for (session_id, path) in mgr.store.list_session_files().await {
        if !is_valid_session_id(&session_id) || !active.contains(session_id.as_str()) {
            mgr.store.remove_session_file(path).await;
            continue;
        }
        let Some(snapshot) = mgr.store.load_session(session_id.clone(), path).await else {
            continue;
        };
        restore_session(mgr, &session_id, snapshot.tasks, now).await;
    }
}

async fn restore_session(
    mgr: &Arc<BackgroundTaskManager>,
    session_id: &str,
    records: Vec<PersistedTask>,
    now: i64,
) {
    let prepared = reconcile_records(records, now);
    if prepared.is_empty() {
        return;
    }

    let io_lock = mgr.io_locks.get_or_create(session_id);
    let _io_guard = io_lock.lock().await;

    let (prospective, has_new) = {
        let guard = mgr.tasks.lock().await;
        let existing_items = guard
            .get(session_id)
            .map(|b| b.items.as_slice())
            .unwrap_or(&[]);
        let existing_ids: HashSet<&str> = existing_items.iter().map(|t| t.id.as_str()).collect();
        let mut tasks: Vec<PersistedTask> =
            existing_items.iter().map(|t| t.to_persisted()).collect();
        let mut added = false;
        for item in &prepared {
            if !existing_ids.contains(item.task.id.as_str()) {
                tasks.push(item.task.to_persisted());
                added = true;
            }
        }
        prune_persisted_tasks(&mut tasks);
        (
            SessionSnapshot {
                version: SNAPSHOT_VERSION,
                session_id: session_id.to_owned(),
                tasks,
            },
            added,
        )
    };
    if !has_new {
        return;
    }

    // 必须先将核实后的快照（含中断命令与已逾期 Completed）成功落盘，失败则绝不提交内存或补发唤醒。
    if let Err(err) = mgr
        .store
        .write_or_remove(session_id.to_owned(), Some(prospective))
        .await
    {
        tracing::warn!(session_id, error = %err, "后台任务恢复快照落盘失败，跳过本次恢复与逾期唤醒");
        return;
    }

    let mut timers_to_spawn = Vec::new();
    let mut overdue_wakes = Vec::new();
    let (wake_gate, inserted_any) = {
        let mut guard = mgr.tasks.lock().await;
        let bucket = guard
            .entry(session_id.to_owned())
            .or_insert_with(|| SessionTasks::new(mgr.wake_gates.get_or_create(session_id)));
        let existing_ids: HashSet<String> = bucket.items.iter().map(|t| t.id.clone()).collect();
        let mut inserted = 0usize;
        for item in prepared {
            if existing_ids.contains(&item.task.id) {
                continue;
            }
            if let Some((cancel_rx, remaining)) = item.future_timer {
                timers_to_spawn.push((Arc::clone(&item.task), cancel_rx, remaining));
            }
            if let Some(msg) = item.overdue_wake {
                overdue_wakes.push(msg);
            }
            bucket.items.push(item.task);
            inserted += 1;
        }
        let gate = Arc::clone(&bucket.wake_gate);
        if inserted > 0 {
            prune_finished_locked(&mut guard, session_id, None);
        }
        (gate, inserted > 0)
    };
    drop(_io_guard);

    if !inserted_any {
        return;
    }
    mgr.emit_changed(session_id);

    for (task, cancel_rx, remaining) in timers_to_spawn {
        mgr.spawn_timer_driver(
            session_id.to_owned(),
            task,
            Arc::clone(&wake_gate),
            cancel_rx,
            remaining,
        );
    }

    for msg in overdue_wakes {
        let _wake = wake_gate.lock().await;
        let still_active = {
            let guard = mgr.tasks.lock().await;
            guard.contains_key(session_id)
        };
        if !still_active {
            break;
        }
        mgr.fire_wake(session_id, msg);
    }
}

fn reconcile_records(records: Vec<PersistedTask>, now: i64) -> Vec<PreparedTask> {
    let mut seen_ids = HashSet::new();
    let mut stable = Vec::with_capacity(records.len());
    let mut reconciled_now = Vec::new();

    for mut rec in records {
        if rec.id.trim().is_empty() || !seen_ids.insert(rec.id.clone()) {
            continue;
        }
        let mut future_delay = None;
        let mut overdue_wake = None;
        let mut extra_log = None;
        let mut transitioned = false;

        if rec.status == BgTaskStatus::Running {
            match rec.kind {
                BgTaskKind::Command => {
                    // 重启后无法核实旧 PID 归属，既不按旧 PID 终止也不重跑，明确标记为中断。
                    rec.status = BgTaskStatus::Stopped;
                    rec.pid = None;
                    rec.exit_code = None;
                    rec.finished_at = Some(now.max(rec.started_at));
                    extra_log = Some(INTERRUPTED_LOG_NOTE.to_owned());
                    transitioned = true;
                }
                BgTaskKind::Timer => match rec.fire_at {
                    Some(fire_at) if fire_at > now => {
                        let remain_ms = u64::try_from(fire_at - now).unwrap_or(0);
                        future_delay = Some(Duration::from_millis(remain_ms));
                    }
                    fire_at => {
                        let overdue_ms = fire_at.map(|at| now.saturating_sub(at)).unwrap_or(0);
                        rec.status = BgTaskStatus::Completed;
                        rec.exit_code = None;
                        rec.finished_at = Some(now.max(rec.started_at));
                        extra_log = Some(format_overdue_log_note(overdue_ms));
                        overdue_wake = Some(format_overdue_wake_message(
                            &rec.name,
                            &rec.id,
                            overdue_ms,
                            &rec.command,
                        ));
                        transitioned = true;
                    }
                },
            }
        }

        let (task, cancel_rx) = ManagedTask::from_persisted(rec, extra_log.as_deref());
        let prepared = PreparedTask {
            task,
            future_timer: future_delay.map(|d| (cancel_rx, d)),
            overdue_wake,
        };
        if transitioned {
            reconciled_now.push(prepared);
        } else {
            stable.push(prepared);
        }
    }

    // 本次重启核实刚进入终态的记录排在既有历史之后，与真实结束顺序一致。
    stable.extend(reconciled_now);
    bound_prepared(stable)
}

/// 加载阶段按完成时刻与配额约束运行中及已结束数量上限，避免畸形快照绕过单会话配额或裁剪刚逾期记录。
fn bound_prepared(mut items: Vec<PreparedTask>) -> Vec<PreparedTask> {
    retain_recent(
        &mut items,
        Some(MAX_RUNNING_PER_SESSION),
        MAX_FINISHED_PER_SESSION,
        |item| {
            // 尚未投递的逾期唤醒优先于纯历史。系统时钟回拨时也不能在投递前裁掉它。
            if item.overdue_wake.is_some() {
                (false, i64::MAX)
            } else {
                item.task.retention_key()
            }
        },
    );
    items
}

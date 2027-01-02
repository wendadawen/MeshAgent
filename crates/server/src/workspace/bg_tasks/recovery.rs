//! 后台任务重启恢复与核实逻辑：
//! - 仅恢复有效未归档会话；归档或不存在会话的残留快照直接删除，绝不复活；
//! - 遗留运行中命令不按旧 PID 停止或重跑，明确标记为重启中断；
//! - 已逾期定时器先将 `Completed` 持久化落盘成功后再提交内存并补发一次带逾期标记的唤醒；
//! - 未到点定时器按剩余时间重新挂起，继续遵守取消/归档/到点互斥约束。

use std::collections::HashSet;
use std::sync::Arc;

use mesh_protocol::{BgTaskKind, BgTaskStatus};
use tokio::sync::watch;

use crate::workspace::bg_tasks::BackgroundTaskManager;
use crate::workspace::bg_tasks::clock::now_ms;
use crate::workspace::bg_tasks::store::{
    PersistedTask, SNAPSHOT_VERSION, SessionSnapshot, is_valid_session_id,
};
use crate::workspace::bg_tasks::task::{
    MAX_FINISHED_PER_SESSION, MAX_RUNNING_PER_SESSION, ManagedTask, SessionTasks,
    prune_finished_locked, prune_persisted_tasks, retain_recent,
};
use crate::workspace::bg_util::format_elapsed;

pub(super) const SHUTDOWN_LOG_NOTE: &str =
    "[Hub 重启中断] Hub 停止时结束了该命令，未自动重新执行。";
pub(super) const INTERRUPTED_LOG_NOTE: &str =
    "[Hub 重启中断] 进程归属无法核实，已标记中断，未自动重新执行。";
pub(super) const REAPED_LOG_NOTE: &str =
    "[Hub 重启中断] 核实进程启动标识一致，已回收残留进程组，未自动重新执行。";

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
    format!("[已逾期] 原定时间已过（逾期 {delay}），已登记补发唤醒。")
}

struct PreparedTask {
    task: Arc<ManagedTask>,
    future_timer: Option<watch::Receiver<bool>>,
}

pub(super) async fn restore_all(mgr: &Arc<BackgroundTaskManager>, active_session_ids: &[String]) {
    let active: HashSet<&str> = active_session_ids.iter().map(String::as_str).collect();
    let now = now_ms();

    for (session_id, path) in mgr.store.list_session_files().await {
        if !is_valid_session_id(&session_id) {
            mgr.store.remove_session_file(path).await;
            continue;
        }
        if !active.contains(session_id.as_str()) {
            if let Some(snapshot) = mgr
                .store
                .load_session(session_id.clone(), path.clone())
                .await
            {
                let _ = reap_verified_commands(&snapshot.tasks).await;
            }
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
    let reaped = reap_verified_commands(&records).await;
    let prepared = reconcile_records(records, now, &reaped);
    if prepared.is_empty() {
        return;
    }

    let io_lock = mgr.io_locks.get_or_create(session_id);
    let _io_guard = io_lock.lock().await;
    if *mgr.stopping.borrow() || mgr.is_session_closed(session_id) {
        return;
    }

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
        super::retention::compact_timer_wakes_if_oversized(&mut tasks);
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

    // 写盘期间若 Hub 进入停机或会话已关闭，保留已落盘核实结果，不再提交内存或派发唤醒。
    if *mgr.stopping.borrow() || mgr.is_session_closed(session_id) {
        return;
    }

    let mut timers_to_spawn = Vec::new();
    let mut pending = Vec::new();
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
            if let Some(cancel_rx) = item.future_timer {
                item.task.arm_keep_awake();
                timers_to_spawn.push((Arc::clone(&item.task), cancel_rx, mgr.subscribe_shutdown()));
            }
            if item.task.pending().is_some() {
                pending.push(Arc::clone(&item.task));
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

    for (task, cancel_rx, stopping) in timers_to_spawn {
        mgr.spawn_timer_driver(
            session_id.to_owned(),
            task,
            None,
            Arc::clone(&wake_gate),
            cancel_rx,
            stopping,
        );
    }

    // 逾期任务的补发唤醒移交后台协程异步投递，不阻塞 Hub 启动；持有停机订阅确保优雅停机能等待回写落盘。
    for task in pending {
        let mgr = Arc::clone(mgr);
        let sid = session_id.to_owned();
        let gate = Arc::clone(&wake_gate);
        let stop = mgr.subscribe_shutdown();
        tokio::spawn(async move {
            let _stop = stop;
            if *mgr.stopping.borrow() || mgr.is_session_closed(&sid) {
                return;
            }
            let _wake = gate.lock().await;
            if *mgr.stopping.borrow() || mgr.is_session_closed(&sid) {
                return;
            }
            mgr.deliver_pending(&sid, &task, &gate, true).await;
        });
    }
}

/// 对落盘仍为运行中的命令核对 pid 与启动标识：身份一致才回收其残留进程组，
/// 无法核实（旧快照、进程已退出、pid 被复用）时保持不动，避免误杀无关进程。
async fn reap_verified_commands(records: &[PersistedTask]) -> HashSet<String> {
    let mut reaped = HashSet::new();
    for rec in records {
        let (BgTaskKind::Command, BgTaskStatus::Running) = (rec.kind, rec.status) else {
            continue;
        };
        let (Some(pid), Some(start)) = (rec.pid, rec.pid_start.as_deref()) else {
            continue;
        };
        if mesh_execution::is_same_group(pid, start).await
            && mesh_execution::kill_group(pid, mesh_execution::ProcessSignal::Kill).is_ok()
        {
            tracing::info!(pid, task_id = %rec.id, "Hub 重启后回收身份一致的残留后台进程组");
            reaped.insert(rec.id.clone());
        }
    }
    reaped
}

fn reconcile_records(
    records: Vec<PersistedTask>,
    now: i64,
    reaped: &HashSet<String>,
) -> Vec<PreparedTask> {
    let mut seen_ids = HashSet::new();
    let mut stable = Vec::with_capacity(records.len());
    let mut reconciled_now = Vec::new();

    for mut rec in records {
        if rec.id.trim().is_empty() || !seen_ids.insert(rec.id.clone()) {
            continue;
        }
        let mut future_timer = false;
        let mut extra_log = None;
        let mut transitioned = false;

        if rec.status == BgTaskStatus::Running {
            match rec.kind {
                BgTaskKind::Command => {
                    // 仅身份核实一致时才回收旧进程组；无论是否回收都不重跑，明确标记为中断。
                    rec.status = BgTaskStatus::Stopped;
                    rec.pid = None;
                    rec.pid_start = None;
                    rec.exit_code = None;
                    rec.finished_at = Some(now.max(rec.started_at));
                    let note = if reaped.contains(&rec.id) {
                        REAPED_LOG_NOTE
                    } else {
                        INTERRUPTED_LOG_NOTE
                    };
                    extra_log = Some(note.to_owned());
                    transitioned = true;
                }
                BgTaskKind::Timer => {
                    const MAX_TIMER_MS: i64 = 86_400 * 1000;
                    match rec.fire_at {
                        Some(raw_fire_at) => {
                            // 校验时钟回拨（started_at > now）与 24h 上限，防止 i64::MAX 永久滞留 Running（BUG-418）。
                            let effective_fire_at = if rec.started_at > now {
                                let planned = raw_fire_at
                                    .saturating_sub(rec.started_at)
                                    .clamp(0, MAX_TIMER_MS);
                                now.saturating_add(planned)
                            } else {
                                raw_fire_at.min(now.saturating_add(MAX_TIMER_MS))
                            };
                            if effective_fire_at != raw_fire_at {
                                rec.fire_at = Some(effective_fire_at);
                                extra_log = Some(
                                    "[定时器校准] 检测到异常或回拨的到期时间，已限制在 24 小时上限内。"
                                        .to_owned(),
                                );
                            }
                            if effective_fire_at > now {
                                // V50-711: 未到期运行中定时器清空脏 wake_pending，避免提前唤醒并到期重复唤醒。
                                rec.wake_pending = None;
                                future_timer = true;
                            } else {
                                let overdue_ms = now.saturating_sub(effective_fire_at);
                                rec.status = BgTaskStatus::Completed;
                                rec.exit_code = None;
                                rec.finished_at = Some(now.max(rec.started_at));
                                extra_log = Some(format_overdue_log_note(overdue_ms));
                                rec.wake_pending = Some(format_overdue_wake_message(
                                    &rec.name,
                                    &rec.id,
                                    overdue_ms,
                                    &rec.command,
                                ));
                                transitioned = true;
                            }
                        }
                        None => {
                            rec.status = BgTaskStatus::Completed;
                            rec.exit_code = None;
                            rec.finished_at = Some(now.max(rec.started_at));
                            extra_log = Some(format_overdue_log_note(0));
                            rec.wake_pending = Some(format_overdue_wake_message(
                                &rec.name,
                                &rec.id,
                                0,
                                &rec.command,
                            ));
                            transitioned = true;
                        }
                    }
                }
            }
        }

        let (task, cancel_rx) = ManagedTask::from_persisted(rec, extra_log.as_deref());
        let prepared = PreparedTask {
            task,
            future_timer: future_timer.then_some(cancel_rx),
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
        |item| item.task.retention_key(),
    );
    items
}

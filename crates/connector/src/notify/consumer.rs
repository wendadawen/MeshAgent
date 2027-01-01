//! 原生系统通知异步消费者：订阅 `HubPool` 事件流、对账连接状态并执行有界异步待决对账。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use mesh_protocol::{ApprovalRequest, Command, QuestionRequest, Reply};
use tokio::task::JoinSet;

use crate::pool::HubPool;
use crate::traits::{ConnectionState, HubEvent};

use super::state::ConnectedTransition;
use super::{BuiltNotice, NotificationPayload, NotifyEngine};

/// 补齐窗口内事件流持续静默时的收敛超时（防止服务端流过滤跳过尾部目标序号导致 `catchup_pending` 永久滞留）。
const CATCHUP_QUIET_TIMEOUT: Duration = Duration::from_secs(2);

/// 连接态变化对在途待决对账的控制指令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConnectionAction {
    /// 稳态刷新或无跳号连上（`became_connected` 标示是否从非连接态恢复）。
    Connected { became_connected: bool },
    /// 同库正向跳号（无感切链或重连前进），若存在未完成对账需重发 `ListPending`。
    Jumped { became_connected: bool },
    /// 清库重建（序号倒退），须中止在途对账并清除旧待对账标记。
    Reset,
    /// 离开连接态（`Connecting` / `Reconnecting` / `Disconnected`），中止在途对账。
    Disconnected,
}

/// 跟踪已连接集合并同步游标，返回精细控制动作以防正向跳号或瞬断吞掉未完成的 `ListPending`。
pub(super) fn apply_connection_state(
    connected_hubs: &mut HashSet<String>,
    engine: &NotifyEngine,
    hub_id: &str,
    state: &ConnectionState,
) -> ConnectionAction {
    match state {
        ConnectionState::Connected {
            latest_seq,
            conn_gen,
            ..
        } => {
            let became_connected = connected_hubs.insert(hub_id.to_owned());
            match engine.on_connected_state(hub_id, *latest_seq, *conn_gen, !became_connected) {
                ConnectedTransition::Steady => ConnectionAction::Connected { became_connected },
                ConnectedTransition::Jumped => ConnectionAction::Jumped { became_connected },
                ConnectedTransition::Reset => ConnectionAction::Reset,
            }
        }
        ConnectionState::Connecting
        | ConnectionState::Disconnected { .. }
        | ConnectionState::Reconnecting { .. } => {
            connected_hubs.remove(hub_id);
            if !matches!(state, ConnectionState::Reconnecting { .. }) {
                engine.on_disconnected(hub_id);
            }
            ConnectionAction::Disconnected
        }
    }
}

/// 广播 `Lagged` 后仅对真实溢出的 Hub 用最新快照对账 `connected_hubs` 与游标，并返回发生清库重置的 `hub_id` 列表。
pub(super) fn reconcile_connection_states(
    connected_hubs: &mut HashSet<String>,
    engine: &NotifyEngine,
    snapshots: &[(String, ConnectionState)],
    overflowed_hubs: &HashSet<String>,
) -> Vec<String> {
    engine.reset_volatile_sessions(overflowed_hubs);
    let mut reset_hubs = Vec::new();
    for (hub_id, state) in snapshots {
        if !overflowed_hubs.contains(hub_id) {
            continue;
        }
        if let ConnectionState::Connected {
            latest_seq,
            conn_gen,
            ..
        } = state
        {
            let was_connected = connected_hubs.contains(hub_id);
            connected_hubs.insert(hub_id.clone());
            if engine.reconcile_connected(hub_id, *latest_seq, *conn_gen, was_connected)
                == ConnectedTransition::Reset
            {
                reset_hubs.push(hub_id.clone());
            }
        } else {
            connected_hubs.remove(hub_id);
            engine.on_disconnected(hub_id);
        }
    }
    let live_ids: HashSet<&str> = snapshots.iter().map(|(id, _)| id.as_str()).collect();
    for vanished in overflowed_hubs
        .iter()
        .filter(|id| !live_ids.contains(id.as_str()))
    {
        if connected_hubs.remove(vanished) {
            engine.on_disconnected(vanished);
        }
    }
    reset_hubs
}

struct PendingReconcileResult {
    hub_id: String,
    epoch: u64,
    slot_gen: u64,
    snapshot_seq: u64,
    pending: Option<(Vec<ApprovalRequest>, Vec<QuestionRequest>)>,
}
type ReconcileSlot = (u64, tokio::task::AbortHandle);

async fn deliver_notice<F, Fut>(
    engine: &NotifyEngine,
    deliver: &mut F,
    hub_id: &str,
    mut notice: BuiltNotice,
    context: &'static str,
) where
    F: FnMut(NotificationPayload, &'static str) -> Fut + Send,
    Fut: Future<Output = ()> + Send,
{
    let _summary_scope = match notice.summary_keys {
        Some(keys) => {
            let Some(kind) = notice.payload.target.as_ref().map(|t| t.kind) else {
                return;
            };
            let Some((scope, total, merged_kind)) = engine.scope_summary_keys(hub_id, kind, keys)
            else {
                // 汇总关联请求已全部解决或归档，跳过展示与汇总槽登记。
                return;
            };
            notice.payload.body = format!("有 {total} 条待处理的审批或提问");
            if let Some(target) = notice.payload.target.as_mut() {
                target.kind = merged_kind;
            }
            Some(scope)
        }
        None => None,
    };
    notice.payload.silent |= !super::lock_unpoisoned(&engine.prefs).sound;
    deliver(notice.payload, context).await;
}

fn hub_alive(owner: &Weak<HubPool>, hub_id: &str) -> bool {
    owner.upgrade().is_some_and(|pool| pool.has_slot(hub_id))
}

fn event_current(
    owner: &Weak<HubPool>,
    hub_id: &str,
    slot_gen: u64,
    is_disconnected: bool,
) -> bool {
    owner
        .upgrade()
        .is_some_and(|pool| pool.is_event_current(hub_id, slot_gen, is_disconnected))
}

fn cancel_reconcile(gens: &mut HashMap<String, ReconcileSlot>, hub_id: &str) {
    if let Some((_, handle)) = gens.remove(hub_id) {
        handle.abort();
    }
}

fn sync_catchup_deadline(
    engine: &NotifyEngine,
    deadlines: &mut HashMap<String, tokio::time::Instant>,
    hub_id: &str,
) {
    if engine.has_active_catchup(hub_id) {
        deadlines.insert(
            hub_id.to_owned(),
            tokio::time::Instant::now() + CATCHUP_QUIET_TIMEOUT,
        );
    } else {
        deadlines.remove(hub_id);
    }
}

fn next_catchup_deadline(
    deadlines: &HashMap<String, tokio::time::Instant>,
) -> Option<(String, tokio::time::Instant)> {
    deadlines
        .iter()
        .min_by_key(|(_, deadline)| **deadline)
        .map(|(hub_id, deadline)| (hub_id.clone(), *deadline))
}

fn spawn_pending_reconcile(
    tasks: &mut JoinSet<PendingReconcileResult>,
    gens: &mut HashMap<String, ReconcileSlot>,
    next_epoch: &mut u64,
    owner: &Weak<HubPool>,
    engine: &NotifyEngine,
    hub_id: String,
) {
    cancel_reconcile(gens, &hub_id);
    *next_epoch = next_epoch.wrapping_add(1).max(1);
    let epoch = *next_epoch;
    let snapshot_seq = engine.reconcile_watermark(&hub_id);
    let Some(pool) = owner.upgrade() else {
        return;
    };
    let Some(slot_gen) = pool.active_slot_gen(&hub_id) else {
        return;
    };
    let hub_for_task = hub_id.clone();
    let handle = tasks.spawn(async move {
        let fetched = tokio::time::timeout(
            Duration::from_secs(5),
            pool.send_command(&hub_for_task, Command::ListPending),
        )
        .await;
        // 查询完毕立刻释放强引用，避免拖延连接池关闭；verified_seq 严格沿用发起前 snapshot_seq，
        // 严禁用异步完成时刻的全局 latest_seq 豁免归档/回合结束撤回。
        drop(pool);
        let pending = match fetched {
            Ok(Ok(Reply::Pending {
                approvals,
                questions,
            })) => Some((approvals, questions)),
            Ok(Ok(_)) => None,
            Ok(Err(err)) => {
                tracing::debug!(hub = %hub_for_task, "重同步拉取待决对账失败: {err}");
                None
            }
            Err(_) => {
                tracing::debug!(hub = %hub_for_task, "重同步拉取待决对账超时");
                None
            }
        };
        PendingReconcileResult {
            hub_id: hub_for_task,
            epoch,
            slot_gen,
            snapshot_seq,
            pending,
        }
    });
    gens.insert(hub_id, (epoch, handle));
}

/// 独立的原生通知消费者循环：订阅 `HubPool` 并经由 `NotifyEngine` 产出通知载荷与过期撤回 ID 交由平台层处理。
pub async fn run_notify_consumer<F, Fut, D, DFut>(
    pool: Arc<HubPool>,
    engine: Arc<NotifyEngine>,
    mut deliver: F,
    mut dismiss: D,
) where
    F: FnMut(NotificationPayload, &'static str) -> Fut + Send,
    Fut: Future<Output = ()> + Send,
    D: FnMut(Vec<i32>) -> DFut + Send,
    DFut: Future<Output = ()> + Send,
{
    let mut rx = pool.subscribe_stamped();
    let owner = Arc::downgrade(&pool);
    drop(pool);
    let mut connected_hubs: HashSet<String> = HashSet::new();
    let mut needs_reconcile: HashSet<String> = HashSet::new();
    let mut next_epoch: u64 = 0;
    let mut reconcile_gens: HashMap<String, ReconcileSlot> = HashMap::new();
    let mut reconcile_tasks: JoinSet<PendingReconcileResult> = JoinSet::new();
    let mut catchup_deadlines: HashMap<String, tokio::time::Instant> = HashMap::new();
    loop {
        let next_catchup = next_catchup_deadline(&catchup_deadlines);
        let catchup_sleep = async {
            match next_catchup {
                Some((_, deadline)) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        let stamped = tokio::select! {
            biased;
            Some(done) = reconcile_tasks.join_next(), if !reconcile_tasks.is_empty() => {
                if let Ok(PendingReconcileResult {
                    hub_id,
                    epoch,
                    slot_gen,
                    snapshot_seq,
                    pending,
                }) = done
                    && reconcile_gens.get(&hub_id).map(|(e, _)| *e) == Some(epoch)
                {
                    reconcile_gens.remove(&hub_id);
                    if !event_current(&owner, &hub_id, slot_gen, false) {
                        catchup_deadlines.remove(&hub_id);
                        continue;
                    }
                    if let Some((approvals, questions)) = pending {
                        if connected_hubs.contains(&hub_id) {
                            needs_reconcile.remove(&hub_id);
                            let (notice, stale_ids) = engine.reconcile_pending_notice(
                                &hub_id,
                                Some(snapshot_seq),
                                None,
                                &approvals,
                                &questions,
                            );
                            if !stale_ids.is_empty() {
                                dismiss(stale_ids).await;
                            }
                            if let Some(notice) = notice
                                && event_current(&owner, &hub_id, slot_gen, false)
                            {
                                deliver_notice(
                                    &engine,
                                    &mut deliver,
                                    &hub_id,
                                    notice,
                                    "重同步待决对账通知发送失败",
                                )
                                .await;
                            }
                            if event_current(&owner, &hub_id, slot_gen, false) {
                                sync_catchup_deadline(&engine, &mut catchup_deadlines, &hub_id);
                            } else {
                                catchup_deadlines.remove(&hub_id);
                            }
                        }
                    } else {
                        if let Some(fallback) = engine.drain_catchup_for_hub(&hub_id)
                            && event_current(&owner, &hub_id, slot_gen, false)
                        {
                            deliver_notice(
                                &engine,
                                &mut deliver,
                                &hub_id,
                                fallback,
                                "补齐汇总通知发送失败",
                            )
                            .await;
                        }
                        if connected_hubs.contains(&hub_id)
                            && event_current(&owner, &hub_id, slot_gen, false)
                        {
                            sync_catchup_deadline(&engine, &mut catchup_deadlines, &hub_id);
                        } else {
                            catchup_deadlines.remove(&hub_id);
                        }
                    }
                }
                continue;
            }
            _ = catchup_sleep, if next_catchup.is_some() => {
                if let Some((hub_id, _)) = next_catchup {
                    catchup_deadlines.remove(&hub_id);
                    if !hub_alive(&owner, &hub_id)
                        || !connected_hubs.contains(&hub_id)
                        || reconcile_gens.contains_key(&hub_id)
                    {
                        continue;
                    }
                    for summary in engine.finish_catchup_timeout(&hub_id) {
                        if !hub_alive(&owner,&hub_id){break;}
                        deliver_notice(
                            &engine,
                            &mut deliver,
                            &hub_id,
                            summary,
                            "补齐静默收敛汇总通知发送失败",
                        )
                        .await;
                    }
                }
                continue;
            }
            ev = rx.recv() => match ev {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        skipped,
                        "原生通知事件流滞后，先重建订阅边界并按快照对账连接态，再异步对账待决请求"
                    );
                    let Some(pool) = owner.upgrade() else { break };
                    // 仅清理并重对账真实发生溢出的 Hub，绝不给健康 Hub 误开 catchup_until 吞掉通知。
                    let overflowed = rx.clear_overflowed_hubs();
                    if overflowed.is_empty() {
                        continue;
                    }
                    let snapshots = pool.snapshot_states();
                    drop(pool);
                    let prev_connected = connected_hubs.clone();
                    let reset_hubs = reconcile_connection_states(
                        &mut connected_hubs,
                        &engine,
                        &snapshots,
                        &overflowed,
                    );
                    for vanished in prev_connected.difference(&connected_hubs) {
                        cancel_reconcile(&mut reconcile_gens, vanished);
                    }
                    let reset_set: HashSet<String> = reset_hubs.into_iter().collect();
                    for reset_id in &reset_set {
                        cancel_reconcile(&mut reconcile_gens, reset_id);
                        needs_reconcile.remove(reset_id);
                        catchup_deadlines.remove(reset_id);
                        let stale_ids = engine.clear_hub_notifications(reset_id);
                        if !stale_ids.is_empty() {
                            dismiss(stale_ids).await;
                        }
                    }
                    needs_reconcile.retain(|id| hub_alive(&owner, id));
                    // 仅对真实溢出、非 Disconnected 且未清库重置的存活 Hub 置位待对账；
                    // 仅对其中已在线的 Hub 立即发 ListPending，重连中 Hub 恢复在线后自动补拉。
                    for (hub_id, state) in &snapshots {
                        if overflowed.contains(hub_id)
                            && !reset_set.contains(hub_id)
                            && !matches!(state, ConnectionState::Disconnected { .. })
                            && hub_alive(&owner, hub_id)
                        {
                            needs_reconcile.insert(hub_id.clone());
                        }
                    }
                    // 在线待对账的溢出 Hub 跳过前置 drain（留待 ListPending 失败/超时再回退）；健康 Hub 保持原状。
                    for (hub_id, notice) in engine.drain_catchups_for(
                        |id| hub_alive(&owner, id),
                        |id| {
                            !overflowed.contains(id)
                                || (connected_hubs.contains(id) && !reset_set.contains(id))
                        },
                    ) {
                        if hub_alive(&owner, &hub_id) {
                            deliver_notice(
                                &engine,
                                &mut deliver,
                                &hub_id,
                                notice,
                                "补齐汇总通知发送失败",
                            )
                            .await;
                        }
                    }
                    for hub_id in connected_hubs
                        .iter()
                        .filter(|id| overflowed.contains(*id) && !reset_set.contains(*id))
                        .cloned()
                    {
                        spawn_pending_reconcile(
                            &mut reconcile_tasks,
                            &mut reconcile_gens,
                            &mut next_epoch,
                            &owner,
                            &engine,
                            hub_id,
                        );
                    }
                    catchup_deadlines.retain(|id, _| connected_hubs.contains(id));
                    for hub_id in &overflowed {
                        if connected_hubs.contains(hub_id) {
                            sync_catchup_deadline(&engine, &mut catchup_deadlines, hub_id);
                        }
                    }
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
        };
        let slot_gen = stamped.slot_gen;
        match stamped.event {
            HubEvent::StateChanged { hub_id, state } => {
                let is_disconnected = matches!(state, ConnectionState::Disconnected { .. });
                if !event_current(&owner, &hub_id, slot_gen, is_disconnected) {
                    continue;
                }
                match apply_connection_state(&mut connected_hubs, &engine, &hub_id, &state) {
                    ConnectionAction::Connected { became_connected } => {
                        if became_connected {
                            // 重连时若仍有残留异步提问，触发 ListPending 对账清理 Hub 重启后已消失的提问。
                            if engine.has_active_deferred_questions(&hub_id) {
                                needs_reconcile.insert(hub_id.clone());
                            }
                            if needs_reconcile.contains(&hub_id) {
                                spawn_pending_reconcile(
                                    &mut reconcile_tasks,
                                    &mut reconcile_gens,
                                    &mut next_epoch,
                                    &owner,
                                    &engine,
                                    hub_id.clone(),
                                );
                            }
                        }
                        sync_catchup_deadline(&engine, &mut catchup_deadlines, &hub_id);
                    }
                    ConnectionAction::Jumped { became_connected } => {
                        if became_connected && engine.has_active_deferred_questions(&hub_id) {
                            needs_reconcile.insert(hub_id.clone());
                        }
                        if needs_reconcile.contains(&hub_id) {
                            spawn_pending_reconcile(
                                &mut reconcile_tasks,
                                &mut reconcile_gens,
                                &mut next_epoch,
                                &owner,
                                &engine,
                                hub_id.clone(),
                            );
                        } else {
                            cancel_reconcile(&mut reconcile_gens, &hub_id);
                        }
                        sync_catchup_deadline(&engine, &mut catchup_deadlines, &hub_id);
                    }
                    ConnectionAction::Reset => {
                        cancel_reconcile(&mut reconcile_gens, &hub_id);
                        needs_reconcile.remove(&hub_id);
                        catchup_deadlines.remove(&hub_id);
                        let stale_ids = engine.clear_hub_notifications(&hub_id);
                        if !stale_ids.is_empty() {
                            dismiss(stale_ids).await;
                        }
                        sync_catchup_deadline(&engine, &mut catchup_deadlines, &hub_id);
                    }
                    ConnectionAction::Disconnected => {
                        cancel_reconcile(&mut reconcile_gens, &hub_id);
                        catchup_deadlines.remove(&hub_id);
                        if is_disconnected && !hub_alive(&owner, &hub_id) {
                            needs_reconcile.remove(&hub_id);
                        }
                    }
                }
            }
            HubEvent::Envelope { hub_id, envelope } => {
                if envelope.seq == 0 || !event_current(&owner, &hub_id, slot_gen, false) {
                    continue;
                }
                let (notices, stale_ids, applied) =
                    engine.process_envelope_notices_inner(&hub_id, &envelope);
                if !applied {
                    continue;
                }
                sync_catchup_deadline(&engine, &mut catchup_deadlines, &hub_id);
                if !stale_ids.is_empty() {
                    dismiss(stale_ids).await;
                }
                for notice in notices {
                    if !event_current(&owner, &hub_id, slot_gen, false) {
                        break;
                    }
                    deliver_notice(
                        &engine,
                        &mut deliver,
                        &hub_id,
                        notice,
                        "原生系统通知发送失败",
                    )
                    .await;
                }
            }
            HubEvent::StreamLagged { hub_id, latest_seq } => {
                if !event_current(&owner, &hub_id, slot_gen, false) {
                    continue;
                }
                catchup_deadlines.remove(&hub_id);
                if engine.on_stream_resync(&hub_id, latest_seq) {
                    let stale_ids = engine.clear_hub_notifications(&hub_id);
                    if !stale_ids.is_empty() {
                        dismiss(stale_ids).await;
                    }
                }
                needs_reconcile.insert(hub_id.clone());
                spawn_pending_reconcile(
                    &mut reconcile_tasks,
                    &mut reconcile_gens,
                    &mut next_epoch,
                    &owner,
                    &engine,
                    hub_id,
                );
            }
        }
    }
    reconcile_tasks.abort_all();
    reconcile_gens.clear();
}

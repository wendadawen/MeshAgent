//! 客户端聚焦状态与高频流过滤注册表：记录每条连接的当前聚焦会话、前台活跃态、桌面端身份与正文流过滤模式。
//!
//! 职责单一：
//! 1. 判定是否存在另一台处于前台且正在直视同一会话的桌面端，用于抑制移动端重复完成通知；
//! 2. 按连接显式上报的 `StreamFilter` 跳过非关注会话的高频正文/工具流水，节省移动网络与中继带宽。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{Event, EventEnvelope, StreamFilter};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

/// 同一 Link 共享的常规在途请求上限（防止多连接倍增并发）。
pub(super) const LINK_MAX_INFLIGHT_RPCS: usize = 64;
/// 同一 Link 共享的紧急控制指令在途上限。
pub(super) const LINK_MAX_EMERGENCY_INFLIGHT_RPCS: usize = 16;
/// 同一 Link 共享的重型只读指令在途上限，防止多连接放大并发内存峰值。
pub(super) const LINK_MAX_HEAVY_INFLIGHT_RPCS: usize = 4;
/// 同一 Link 允许同时存活（含平滑切链排空中旧连接）的最大连接数上限。
pub(super) const MAX_CONNS_PER_LINK: usize = 4;

struct LinkQuota {
    inflight: Arc<Semaphore>,
    emergency_inflight: Arc<Semaphore>,
    heavy_inflight: Arc<Semaphore>,
    active_conns: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FocusState {
    link_id: Option<String>,
    session_id: Option<String>,
    active: bool,
    desktop: bool,
    stream: StreamFilter,
}

struct ConnMeta {
    link_id: String,
    superseded: bool,
    confirmed_takeover: bool,
    registered_seq: u64,
    evict_tx: watch::Sender<bool>,
}

/// 新认证连接注册成功后的共享并发配额与主动淘汰句柄。
pub(super) struct RegisteredConn {
    pub(super) inflight: Arc<Semaphore>,
    pub(super) emergency_inflight: Arc<Semaphore>,
    pub(super) heavy_inflight: Arc<Semaphore>,
    pub(super) evict_rx: watch::Receiver<bool>,
}

#[derive(Default)]
struct FocusInner {
    conns: HashMap<Uuid, FocusState>,
    stashed_focus: HashMap<Uuid, FocusState>,
    conn_meta: HashMap<Uuid, ConnMeta>,
    link_latest: HashMap<String, Uuid>,
    link_quotas: HashMap<String, LinkQuota>,
    next_seq: u64,
}

impl FocusInner {
    fn next_registered_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn evict_conn(&mut self, victim_id: Uuid) {
        self.conns.remove(&victim_id);
        self.stashed_focus.remove(&victim_id);
        if let Some(meta) = self.conn_meta.remove(&victim_id) {
            let _ = meta.evict_tx.send(true);
            if self
                .link_latest
                .get(&meta.link_id)
                .is_some_and(|latest| *latest == victim_id)
            {
                self.link_latest.remove(&meta.link_id);
            }
            if let Some(quota) = self.link_quotas.get_mut(&meta.link_id) {
                quota.active_conns = quota.active_conns.saturating_sub(1);
            }
        }
    }

    fn drop_stashed_for_link(&mut self, link_id: &str, keep_conn: Uuid) {
        let drop_ids: Vec<Uuid> = self
            .conn_meta
            .iter()
            .filter(|(id, m)| **id != keep_conn && m.link_id == link_id)
            .map(|(id, _)| *id)
            .collect();
        for id in drop_ids {
            self.stashed_focus.remove(&id);
        }
    }

    /// 将 `conn_id` 激活为该 Link 当前最新连接：暂存并清空旧连接焦点归属且标记 `superseded`；
    /// 若该新连接仅为未接管即中止的探活连接，断开时将由 `remove` 还原唯一存活连接状态。
    fn activate_conn(
        &mut self,
        conn_id: Uuid,
        link_id: &str,
        evict_tx: Option<watch::Sender<bool>>,
    ) {
        if let Some(prev_id) = self.link_latest.insert(link_id.to_owned(), conn_id)
            && prev_id != conn_id
        {
            if let Some(prev_state) = self.conns.get_mut(&prev_id) {
                if prev_state.active || prev_state.session_id.is_some() {
                    self.stashed_focus.insert(prev_id, prev_state.clone());
                }
                prev_state.active = false;
                prev_state.session_id = None;
            }
            if let Some(prev_meta) = self.conn_meta.get_mut(&prev_id) {
                prev_meta.superseded = true;
            }
        }
        for (id, state) in &mut self.conns {
            if *id != conn_id && state.link_id.as_deref() == Some(link_id) {
                state.active = false;
                state.session_id = None;
            }
        }
        if let Some(meta) = self.conn_meta.get_mut(&conn_id) {
            meta.superseded = false;
            return;
        }
        let seq = self.next_registered_seq();
        let tx = evict_tx.unwrap_or_else(|| watch::channel(false).0);
        self.conn_meta.insert(
            conn_id,
            ConnMeta {
                link_id: link_id.to_owned(),
                superseded: false,
                confirmed_takeover: false,
                registered_seq: seq,
                evict_tx: tx,
            },
        );
    }
}

#[derive(Default)]
pub(crate) struct FocusRegistry {
    inner: StdMutex<FocusInner>,
}

fn normalize_stream(stream: StreamFilter) -> StreamFilter {
    match stream {
        StreamFilter::Session { session_id } => {
            let trimmed = session_id.trim();
            if trimmed.is_empty() {
                StreamFilter::None
            } else {
                StreamFilter::Session {
                    session_id: trimmed.to_owned(),
                }
            }
        }
        other => other,
    }
}

impl FocusRegistry {
    /// 新认证连接上线时登记其所属 Link：若已满 `MAX_CONNS_PER_LINK` 则主动淘汰最老已取代连接，
    /// 分配共享并发信号量并临时接管焦点。
    pub(super) fn register_conn(&self, conn_id: Uuid, link_id: &str) -> Option<RegisteredConn> {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        let at_cap = inner
            .link_quotas
            .get(link_id)
            .is_some_and(|q| q.active_conns >= MAX_CONNS_PER_LINK);
        if at_cap {
            let victim = inner
                .conn_meta
                .iter()
                .filter(|(id, m)| m.link_id == link_id && **id != conn_id)
                .min_by_key(|(_, m)| (!m.superseded, m.registered_seq))
                .map(|(id, _)| *id);
            if let Some(victim_id) = victim {
                inner.evict_conn(victim_id);
            }
        }
        let quota = inner
            .link_quotas
            .entry(link_id.to_owned())
            .or_insert_with(|| LinkQuota {
                inflight: Arc::new(Semaphore::new(LINK_MAX_INFLIGHT_RPCS)),
                emergency_inflight: Arc::new(Semaphore::new(LINK_MAX_EMERGENCY_INFLIGHT_RPCS)),
                heavy_inflight: Arc::new(Semaphore::new(LINK_MAX_HEAVY_INFLIGHT_RPCS)),
                active_conns: 0,
            });
        if quota.active_conns >= MAX_CONNS_PER_LINK {
            return None;
        }
        quota.active_conns += 1;
        let inflight = Arc::clone(&quota.inflight);
        let emergency_inflight = Arc::clone(&quota.emergency_inflight);
        let heavy_inflight = Arc::clone(&quota.heavy_inflight);
        let (evict_tx, evict_rx) = watch::channel(false);
        inner.activate_conn(conn_id, link_id, Some(evict_tx));
        Some(RegisteredConn {
            inflight,
            emergency_inflight,
            heavy_inflight,
            evict_rx,
        })
    }

    /// 收到该连接发出的任意已鉴权指令时确认其正式接管，彻底封禁旧连接回退复活。
    pub(crate) fn confirm_takeover(&self, conn_id: Uuid, link_id: &str) {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        let is_active = inner
            .conn_meta
            .get(&conn_id)
            .is_some_and(|m| !m.superseded && m.link_id == link_id)
            && inner
                .link_latest
                .get(link_id)
                .is_some_and(|latest| *latest == conn_id);
        if !is_active {
            return;
        }
        if let Some(meta) = inner.conn_meta.get_mut(&conn_id) {
            meta.confirmed_takeover = true;
        }
        inner.drop_stashed_for_link(link_id, conn_id);
    }

    /// 按所属 Link 更新指定连接的聚焦会话、前后台状态与高频流过滤模式；
    /// 返回 `false` 表示该连接已被新连接取代并被拒绝更新。
    pub(crate) fn set_for_link(
        &self,
        conn_id: Uuid,
        link_id: &str,
        session_id: Option<String>,
        active: bool,
        desktop: bool,
        stream: StreamFilter,
    ) -> bool {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        match inner.conn_meta.get(&conn_id) {
            Some(meta) if meta.superseded => return false,
            Some(meta) if meta.link_id == link_id => {
                if inner
                    .link_latest
                    .get(link_id)
                    .is_some_and(|latest| *latest != conn_id)
                {
                    return false;
                }
            }
            // 未注册或已被淘汰/移除的连接严禁强行复活劫持焦点或破坏 `active_conns` 配额计数。
            _ => return false,
        }
        if let Some(meta) = inner.conn_meta.get_mut(&conn_id) {
            meta.confirmed_takeover = true;
        }
        inner.drop_stashed_for_link(link_id, conn_id);
        let cleaned = session_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        inner.conns.insert(
            conn_id,
            FocusState {
                link_id: Some(link_id.to_owned()),
                session_id: cleaned,
                active,
                desktop,
                stream: normalize_stream(stream),
            },
        );
        true
    }

    /// 更新指定连接的聚焦会话、前后台状态与高频流过滤模式（单测无 Link 身份辅助入口）。
    #[cfg(test)]
    pub(crate) fn set(
        &self,
        conn_id: Uuid,
        session_id: Option<String>,
        active: bool,
        desktop: bool,
        stream: StreamFilter,
    ) {
        let cleaned = session_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        crate::util::lock_unpoisoned(&self.inner).conns.insert(
            conn_id,
            FocusState {
                link_id: None,
                session_id: cleaned,
                active,
                desktop,
                stream: normalize_stream(stream),
            },
        );
    }

    /// 连接断开时清理其聚焦状态、连接元数据与共享配额引用计数；
    /// 若断开的是从未接管即被取消的探活连接，则自动恢复同 Link 最新存活连接，杜绝永久毒化。
    pub(crate) fn remove(&self, conn_id: Uuid) {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        inner.conns.remove(&conn_id);
        inner.stashed_focus.remove(&conn_id);
        if let Some(meta) = inner.conn_meta.remove(&conn_id) {
            let was_latest = inner
                .link_latest
                .get(&meta.link_id)
                .is_some_and(|latest| *latest == conn_id);
            if was_latest {
                inner.link_latest.remove(&meta.link_id);
                if !meta.confirmed_takeover {
                    let survivor = inner
                        .conn_meta
                        .iter()
                        .filter(|(_, m)| m.link_id == meta.link_id)
                        .max_by_key(|(_, m)| m.registered_seq)
                        .map(|(id, _)| *id);
                    if let Some(prev_id) = survivor {
                        if let Some(prev_meta) = inner.conn_meta.get_mut(&prev_id) {
                            prev_meta.superseded = false;
                        }
                        inner.link_latest.insert(meta.link_id.clone(), prev_id);
                        if let Some(restored) = inner.stashed_focus.remove(&prev_id) {
                            inner.conns.insert(prev_id, restored);
                        }
                    }
                }
            }
            if let Some(quota) = inner.link_quotas.get_mut(&meta.link_id) {
                quota.active_conns = quota.active_conns.saturating_sub(1);
                if quota.active_conns == 0 {
                    inner.link_quotas.remove(&meta.link_id);
                }
            }
        }
    }

    fn has_other_desktop_viewing_locked(inner: &FocusInner, conn_id: Uuid, sid: &str) -> bool {
        let self_link_id = inner
            .conn_meta
            .get(&conn_id)
            .map(|meta| meta.link_id.as_str())
            .or_else(|| {
                inner
                    .conns
                    .get(&conn_id)
                    .and_then(|state| state.link_id.as_deref())
            });
        inner.conns.iter().any(|(other_id, state)| {
            *other_id != conn_id
                && self_link_id.is_none_or(|lid| state.link_id.as_deref() != Some(lid))
                && state.desktop
                && state.active
                && state.session_id.as_deref() == Some(sid)
        })
    }

    /// 是否存在另一台前台活跃的桌面端正在直视同一会话（用于抑制移动端重复完成通知，同一 Link 的过期连接不计入）。
    #[cfg(test)]
    pub(crate) fn has_other_desktop_viewing(
        &self,
        conn_id: Uuid,
        session_id: Option<&str>,
    ) -> bool {
        let Some(sid) = session_id else {
            return false;
        };
        let inner = crate::util::lock_unpoisoned(&self.inner);
        Self::has_other_desktop_viewing_locked(&inner, conn_id, sid)
    }

    /// 仅在非打断成功回合、接收端非桌面端且存在另一台前台直视同会话的桌面端时置位 `suppress_notify`。
    pub(crate) fn apply_suppress_notify(&self, conn_id: Uuid, envelope: &mut EventEnvelope) {
        let Event::TurnFinished {
            ok: true,
            interrupted: false,
            ref mut suppress_notify,
            ..
        } = envelope.event
        else {
            return;
        };
        let Some(sid) = envelope.session_id.as_deref() else {
            return;
        };
        let inner = crate::util::lock_unpoisoned(&self.inner);
        if inner.conns.get(&conn_id).is_some_and(|state| state.desktop) {
            return;
        }
        if Self::has_other_desktop_viewing_locked(&inner, conn_id, sid) {
            *suppress_notify = true;
        }
    }

    fn is_superseded(inner: &FocusInner, conn_id: Uuid) -> bool {
        inner.conn_meta.get(&conn_id).is_some_and(|meta| {
            meta.superseded
                && inner
                    .link_latest
                    .get(&meta.link_id)
                    .is_some_and(|latest| *latest != conn_id)
        })
    }

    /// 当前连接是否显式订阅了指定会话的实时流（`StreamFilter::Session` 且未被同 Link 新连接取代）。
    /// 用于对用户正在直视的子会话放行完整提问与正文流，同时保持未显式聚焦的子会话后台静音。
    pub(crate) fn is_watching_session(&self, conn_id: Uuid, session_id: Option<&str>) -> bool {
        let Some(sid) = session_id else {
            return false;
        };
        let inner = crate::util::lock_unpoisoned(&self.inner);
        if Self::is_superseded(&inner, conn_id) {
            return false;
        }
        matches!(
            inner.conns.get(&conn_id).map(|s| &s.stream),
            Some(StreamFilter::Session { session_id }) if session_id == sid
        )
    }

    /// 按连接声明的 `StreamFilter` 与取代态判断是否应跳过该会话的高频正文与工具事件。
    pub(crate) fn should_skip_body_stream(&self, conn_id: Uuid, session_id: Option<&str>) -> bool {
        let Some(sid) = session_id else {
            return false;
        };
        let inner = crate::util::lock_unpoisoned(&self.inner);
        // 若同 Link 已有更新的活跃连接，对排空中的旧连接静默正文流，避免重复推送与带宽浪费。
        if Self::is_superseded(&inner, conn_id) {
            return true;
        }
        let Some(state) = inner.conns.get(&conn_id) else {
            return false;
        };
        match &state.stream {
            StreamFilter::All => false,
            StreamFilter::None => true,
            StreamFilter::Session { session_id } => session_id != sid,
        }
    }
}

#[cfg(test)]
#[path = "focus_tests.rs"]
mod tests;

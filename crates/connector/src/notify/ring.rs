//! 有界系统通知槽位表：同会话原地覆盖、汇总槽关联追踪、per-Hub 公平淘汰与精确撤回。

#[path = "history.rs"]
mod history;

use std::collections::{HashMap, HashSet, VecDeque};

use super::BuiltNotice;
use super::reconcile::build_summary_payload;
use super::state::RequestKey;
use super::target::{
    FIRST_NOTIFICATION_ID, MAX_VISIBLE_NOTIFICATIONS, NotifyTarget, NotifyTargetKind,
};

const MAX_SENT_TARGETS: usize = 32;

pub(super) type StaleDecisionSweep = (Vec<i32>, Vec<RequestKey>, Vec<BuiltNotice>);

#[derive(Debug)]
struct SentEntry {
    id: i32,
    target: NotifyTarget,
    /// 当前是否仍在系统通知栏展示；撤回后置 `false` 不再计入 5 条展示上限，同时短暂保留映射防止指尖点中竞态丢失导航。
    visible: bool,
    /// 区分真正的 `hub_summary` 汇总槽与空 `session_id` 单条决策槽，杜绝二者互相覆盖冲突。
    is_summary: bool,
    /// 仅 `hub_summary` 汇总槽使用：跟踪关联的 `(session_id, request_id) -> is_question`，全解后自动撤回汇总卡片。
    summary_keys: HashMap<RequestKey, bool>,
    /// 该通知卡片已被 `ListPending` 权威对账证实存活的最高序号（`0` 表示未经对账，如普通完成/失败通知）。
    verified_seq: u64,
    expires_at: u64,
}

/// 单队列有界 `notification_id -> NotifyTarget` 槽位表：
/// - 同 `(hub_id, session_id)` 复用原通知 ID 原地覆盖，彻底消除同会话堆叠；
/// - 可见提醒严格封顶 [`MAX_VISIBLE_NOTIFICATIONS`] 条，超限时优先淘汰嘈杂 Hub 的普通提醒并保护汇总槽与安静 Hub；
/// - 弥补 Android `PendingIntent` 未序列化 `extra` 的缺陷，冷启动时限时取用私有目录内的已发记录。
#[derive(Debug)]
pub(super) struct SentTargetRing {
    next_id: i32,
    path: Option<std::path::PathBuf>,
    entries: VecDeque<SentEntry>,
}

impl Default for SentTargetRing {
    fn default() -> Self {
        Self {
            next_id: FIRST_NOTIFICATION_ID,
            path: None,
            entries: VecDeque::new(),
        }
    }
}

impl SentTargetRing {
    pub(super) fn has_visible_decisions(&self, hub_id: &str) -> bool {
        self.entries.iter().any(|e| {
            e.visible && e.target.hub_id == hub_id && !Self::is_informational(e.target.kind)
        })
    }
    fn is_informational(kind: NotifyTargetKind) -> bool {
        matches!(kind, NotifyTargetKind::Done | NotifyTargetKind::Failed)
    }

    fn visible_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.visible).count()
    }

    /// 预览与同 Hub 现有 `hub_summary` 槽合并后的总待决数量与聚合类型（不修改状态）。
    pub(super) fn preview_summary_merge(
        &self,
        hub_id: &str,
        incoming: &HashMap<RequestKey, bool>,
        mut keep_existing: impl FnMut(&RequestKey) -> bool,
    ) -> (usize, NotifyTargetKind) {
        let mut merged = incoming.clone();
        if let Some(existing) = self
            .entries
            .iter()
            .find(|e| e.visible && e.is_summary && e.target.hub_id == hub_id)
        {
            for (k, &is_q) in &existing.summary_keys {
                if keep_existing(k) {
                    merged
                        .entry(k.clone())
                        .and_modify(|v| *v = *v && is_q)
                        .or_insert(is_q);
                }
            }
        }
        let all_questions = merged.values().all(|&is_q| is_q);
        let kind = if all_questions {
            NotifyTargetKind::Question
        } else {
            NotifyTargetKind::Approval
        };
        (merged.len(), kind)
    }

    pub(super) fn set_verified_seq(&mut self, id: i32, seq: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            entry.verified_seq = entry.verified_seq.max(seq);
        }
    }

    fn summary_refresh_notice(entry: &mut SentEntry) -> BuiltNotice {
        let all_questions = entry.summary_keys.values().all(|&is_q| is_q);
        entry.target.kind = if all_questions {
            NotifyTargetKind::Question
        } else {
            NotifyTargetKind::Approval
        };
        let mut payload = build_summary_payload(
            &entry.target.hub_id,
            entry.summary_keys.len(),
            all_questions,
            None,
        );
        payload.silent = true;
        BuiltNotice {
            payload,
            summary_keys: Some(entry.summary_keys.clone()),
        }
    }

    fn pick_eviction_victim(&self) -> Option<usize> {
        let mut per_hub: HashMap<&str, usize> = HashMap::new();
        for entry in &self.entries {
            if entry.visible {
                *per_hub.entry(entry.target.hub_id.as_str()).or_insert(0) += 1;
            }
        }
        let pos_where = |pred: &dyn Fn(&SentEntry) -> bool| {
            self.entries
                .iter()
                .position(|entry| entry.visible && pred(entry))
        };
        // 1. 优先淘汰最旧的普通完成/失败提醒（多通知 Hub 优先）。
        pos_where(&|e| {
            Self::is_informational(e.target.kind)
                && per_hub.get(e.target.hub_id.as_str()).copied().unwrap_or(0) > 1
        })
        .or_else(|| pos_where(&|e| Self::is_informational(e.target.kind)))
        // 2. 保护单槽安静 Hub 与汇总卡片：先淘汰嘈杂 Hub 的单条决策通知。
        .or_else(|| {
            pos_where(&|e| {
                !e.is_summary && per_hub.get(e.target.hub_id.as_str()).copied().unwrap_or(0) > 1
            })
        })
        // 3. 退化淘汰最旧的非汇总单条决策通知，最后才考虑汇总卡片（按关联数最少优先）。
        .or_else(|| pos_where(&|e| !e.is_summary))
        .or_else(|| {
            self.entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.visible)
                .min_by_key(|(_, e)| e.summary_keys.len())
                .map(|(i, _)| i)
        })
    }

    /// 登记或原地覆盖一条通知目标，返回 `Some((通知 ID, 超限需撤回旧 ID))`；
    /// 若为 `hub_summary` 且关联 `summary_keys` 为空，返回 `None` 跳过登记。
    pub(super) fn register(
        &mut self,
        mut target: NotifyTarget,
        summary_keys: Option<HashMap<RequestKey, bool>>,
        mut keep_existing_summary_key: impl FnMut(&RequestKey) -> bool,
    ) -> Option<(i32, Vec<i32>)> {
        // 禁止用普通完成/失败提醒（Done/Failed）降级覆写同会话未决决策槽（Approval/Question）。
        let incoming_info = Self::is_informational(target.kind);
        let is_summary = !incoming_info && summary_keys.is_some();
        let incoming_keys = summary_keys.unwrap_or_default();
        if is_summary && incoming_keys.is_empty() {
            return None;
        }
        // `hub_summary` 仅与同 Hub 汇总槽复用，空 `session_id` 单条决策绝不与汇总槽冲突。
        let same_slot = |entry: &SentEntry| {
            entry.visible
                && entry.is_summary == is_summary
                && entry.target.hub_id == target.hub_id
                && (is_summary
                    || (target.session_id.is_some()
                        && entry.target.session_id == target.session_id))
        };
        let reusable = if incoming_info {
            self.entries
                .iter()
                .position(|entry| same_slot(entry) && Self::is_informational(entry.target.kind))
        } else {
            self.entries
                .iter()
                .position(|entry| same_slot(entry) && !Self::is_informational(entry.target.kind))
                .or_else(|| self.entries.iter().position(same_slot))
        };
        if let Some(pos) = reusable
            && let Some(mut existing) = self.entries.remove(pos)
        {
            if is_summary {
                existing
                    .summary_keys
                    .retain(|k, _| keep_existing_summary_key(k));
                for (k, is_q) in incoming_keys {
                    existing
                        .summary_keys
                        .entry(k)
                        .and_modify(|v| *v = *v && is_q)
                        .or_insert(is_q);
                }
                // 汇总槽只要仍包含任意审批，绝不能被后续提问批次降级为 Question。
                target.kind = if existing.summary_keys.values().all(|&is_q| is_q) {
                    NotifyTargetKind::Question
                } else {
                    NotifyTargetKind::Approval
                };
            } else {
                existing.summary_keys.clear();
                existing.verified_seq = 0;
            }
            existing.expires_at = 0;
            existing.target = target;
            existing.visible = true;
            let reused_id = existing.id;
            self.entries.push_back(existing);
            return Some((reused_id, Vec::new()));
        }

        // 先决定是否准入，不能将新卡同时交给宿主展示与撤回。
        if self.visible_count() >= MAX_VISIBLE_NOTIFICATIONS
            && incoming_info
            && !self
                .entries
                .iter()
                .any(|e| e.visible && Self::is_informational(e.target.kind))
        {
            return None;
        }
        let id = self.next_id;
        self.next_id = if id >= i32::MAX - 1 {
            FIRST_NOTIFICATION_ID
        } else {
            id + 1
        };
        self.entries.push_back(SentEntry {
            id,
            target,
            visible: true,
            is_summary,
            summary_keys: if is_summary {
                incoming_keys
            } else {
                HashMap::new()
            },
            verified_seq: 0,
            expires_at: 0,
        });

        let mut evicted = Vec::new();
        while self.visible_count() > MAX_VISIBLE_NOTIFICATIONS {
            let Some(pos) = self.pick_eviction_victim() else {
                break;
            };
            if self.entries[pos].id == id {
                self.entries.remove(pos);
                return None;
            }
            if let Some(entry) = self.entries.get_mut(pos) {
                entry.visible = false;
                evicted.push(entry.id);
            }
        }

        while self.entries.len() > MAX_SENT_TARGETS {
            if let Some(pos) = self.entries.iter().position(|entry| !entry.visible) {
                self.entries.remove(pos);
            } else {
                self.entries.pop_front();
            }
        }
        Some((id, evicted))
    }

    pub(super) fn take(&mut self, id: i32) -> Option<NotifyTarget> {
        let pos = self.entries.iter().position(|entry| entry.id == id)?;
        let entry = self.entries.remove(pos)?;
        self.save();
        if !entry.visible && entry.expires_at > 0 && entry.expires_at <= history::now() {
            return None;
        }
        Some(entry.target)
    }

    pub(super) fn remove(&mut self, id: i32) {
        if let Some(pos) = self.entries.iter().position(|entry| entry.id == id) {
            self.entries.remove(pos);
            self.save();
        }
    }

    /// 移除指定 Hub 的全部点击映射，并返回仍在系统通知栏展示的旧 ID 列表以便同步撤回。
    pub(super) fn remove_hub(&mut self, hub_id: &str) -> Vec<i32> {
        let ids: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| entry.visible && entry.target.hub_id == hub_id)
            .map(|entry| entry.id)
            .collect();
        self.entries.retain(|entry| entry.target.hub_id != hub_id);
        if !ids.is_empty() {
            self.save();
        }
        ids
    }

    /// 撤回指定会话当前展示的通知并返回 `(需取消的 ID, 需原地刷新的 (汇总 ID, 载荷))`（保留短时点击映射防指尖竞态）；
    /// 若某 `hub_summary` 汇总槽关联的请求部分移除则刷新文案，全部移除则自动撤回。
    pub(super) fn dismiss_session(
        &mut self,
        hub_id: &str,
        session_id: &str,
    ) -> (Vec<i32>, Vec<(i32, super::NotificationPayload)>) {
        let (ids, refreshed) = self.dismiss_session_at(hub_id, session_id, u64::MAX);
        (
            ids,
            refreshed
                .into_iter()
                .map(|(id, notice)| (id, notice.payload))
                .collect(),
        )
    }

    pub(super) fn dismiss_session_at(
        &mut self,
        hub_id: &str,
        session_id: &str,
        event_seq: u64,
    ) -> (Vec<i32>, Vec<(i32, BuiltNotice)>) {
        let mut ids = Vec::new();
        let mut refreshed = Vec::new();
        for entry in &mut self.entries {
            if !entry.visible || entry.target.hub_id != hub_id || event_seq <= entry.verified_seq {
                continue;
            }
            if entry.target.session_id.as_deref() == Some(session_id) {
                entry.visible = false;
                ids.push(entry.id);
            } else if entry.is_summary && !entry.summary_keys.is_empty() {
                let before = entry.summary_keys.len();
                entry
                    .summary_keys
                    .retain(|(sid, _), _| sid.as_deref() != Some(session_id));
                if entry.summary_keys.is_empty() {
                    entry.visible = false;
                    ids.push(entry.id);
                } else if entry.summary_keys.len() < before {
                    refreshed.push((entry.id, Self::summary_refresh_notice(entry)));
                }
            }
        }
        if !ids.is_empty() {
            self.save();
        }
        (ids, refreshed)
    }

    /// 撤回已解决审批/提问对应的展示通知并返回其 ID；同时从 `hub_summary` 汇总槽摘除该请求并在全解后自动撤回。
    pub(super) fn dismiss_request(
        &mut self,
        hub_id: &str,
        session_id: Option<&str>,
        request_id: &str,
    ) -> (Vec<i32>, Vec<BuiltNotice>) {
        let clean = request_id.trim();
        if clean.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut ids = Vec::new();
        let mut refreshed = Vec::new();
        for entry in &mut self.entries {
            if !entry.visible
                || entry.target.hub_id != hub_id
                || !matches!(
                    entry.target.kind,
                    NotifyTargetKind::Approval | NotifyTargetKind::Question
                )
            {
                continue;
            }
            if entry.target.request_id.as_deref() == Some(clean)
                && entry.target.session_id.as_deref() == session_id
            {
                entry.visible = false;
                ids.push(entry.id);
            } else if entry.is_summary && !entry.summary_keys.is_empty() {
                let before = entry.summary_keys.len();
                entry
                    .summary_keys
                    .retain(|(sid, id), _| !(id == clean && sid.as_deref() == session_id));
                if entry.summary_keys.is_empty() {
                    entry.visible = false;
                    ids.push(entry.id);
                } else if entry.summary_keys.len() < before {
                    refreshed.push(Self::summary_refresh_notice(entry));
                }
            }
        }
        if !ids.is_empty() {
            self.save();
        }
        (ids, refreshed)
    }

    /// 回合结束或中断时撤回该会话残留的审批/非异步阻塞提问通知（含 `hub_summary` 刷新或自动撤回）。
    pub(super) fn dismiss_session_decisions_at(
        &mut self,
        hub_id: &str,
        session_id: &str,
        event_seq: u64,
        keep_request: impl Fn(&str, bool) -> bool,
    ) -> (Vec<i32>, Vec<RequestKey>, Vec<BuiltNotice>) {
        let mut ids = Vec::new();
        let mut resolved_keys = Vec::new();
        let mut refreshed = Vec::new();
        for entry in &mut self.entries {
            if !entry.visible || entry.target.hub_id != hub_id || event_seq <= entry.verified_seq {
                continue;
            }
            let match_direct = entry.target.session_id.as_deref() == Some(session_id)
                && !Self::is_informational(entry.target.kind)
                && entry.target.request_id.as_deref().is_none_or(|id| {
                    !keep_request(id, entry.target.kind == NotifyTargetKind::Question)
                });
            if match_direct {
                if let Some(rid) = &entry.target.request_id {
                    resolved_keys.push((entry.target.session_id.clone(), rid.clone()));
                }
                entry.visible = false;
                ids.push(entry.id);
            } else if entry.is_summary && !entry.summary_keys.is_empty() {
                let before = entry.summary_keys.len();
                entry.summary_keys.retain(|(sid, id), &mut is_question| {
                    if sid.as_deref() != Some(session_id) {
                        return true;
                    }
                    let keep = keep_request(id, is_question);
                    if !keep {
                        resolved_keys.push((sid.clone(), id.clone()));
                    }
                    keep
                });
                if entry.summary_keys.is_empty() {
                    entry.visible = false;
                    ids.push(entry.id);
                } else if entry.summary_keys.len() < before {
                    refreshed.push(Self::summary_refresh_notice(entry));
                }
            }
        }
        if !ids.is_empty() {
            self.save();
        }
        (ids, resolved_keys, refreshed)
    }

    /// 撤回指定会话当前展示的普通完成/失败提醒（保留该会话尚未处理的审批与提问）。
    pub(super) fn dismiss_session_informational(
        &mut self,
        hub_id: &str,
        session_id: &str,
    ) -> Vec<i32> {
        let mut ids = Vec::new();
        for entry in &mut self.entries {
            if entry.visible
                && Self::is_informational(entry.target.kind)
                && entry.target.hub_id == hub_id
                && entry.target.session_id.as_deref() == Some(session_id)
            {
                entry.visible = false;
                ids.push(entry.id);
            }
        }
        if !ids.is_empty() {
            self.save();
        }
        ids
    }

    /// 撤回指定 Hub 中已从 `ListPending` 快照消失的决策通知（审批/提问与空快照时的汇总槽），
    /// 返回 `(待撤回通知 ID 列表, 消失的 (session_id, request_id) 列表, 需原地刷新的汇总通知)`。
    pub(super) fn dismiss_stale_decisions(
        &mut self,
        hub_id: &str,
        live_keys: &HashSet<RequestKey>,
        reconciled_mark: u64,
    ) -> StaleDecisionSweep {
        let mut ids = Vec::new();
        let mut vanished = Vec::new();
        let mut refreshed = Vec::new();
        for entry in &mut self.entries {
            if !entry.visible
                || entry.target.hub_id != hub_id
                || Self::is_informational(entry.target.kind)
            {
                continue;
            }
            let stale = match entry.target.request_id.as_deref() {
                Some(req_id) => {
                    let still_live = super::state::is_key_live(
                        live_keys,
                        entry.target.session_id.as_deref(),
                        req_id,
                    );
                    if still_live {
                        entry.verified_seq = entry.verified_seq.max(reconciled_mark);
                    } else {
                        vanished.push((entry.target.session_id.clone(), req_id.to_owned()));
                    }
                    !still_live
                }
                None if entry.is_summary => {
                    let before = entry.summary_keys.len();
                    entry.summary_keys.retain(|(sid, id), _| {
                        let still_live = super::state::is_key_live(live_keys, sid.as_deref(), id);
                        if !still_live {
                            vanished.push((sid.clone(), id.clone()));
                        }
                        still_live
                    });
                    if entry.summary_keys.is_empty() {
                        true
                    } else {
                        entry.verified_seq = entry.verified_seq.max(reconciled_mark);
                        if entry.summary_keys.len() < before {
                            refreshed.push(Self::summary_refresh_notice(entry));
                        }
                        false
                    }
                }
                None => live_keys.is_empty(),
            };
            if stale {
                entry.visible = false;
                ids.push(entry.id);
            }
        }
        if !ids.is_empty() {
            self.save();
        }
        (ids, vanished, refreshed)
    }

    /// 应用回到前台时一键撤回全部历史普通完成/失败提醒（保留其他会话尚未处理的审批与提问）。
    pub(super) fn dismiss_informational(&mut self) -> Vec<i32> {
        let mut ids = Vec::new();
        for entry in &mut self.entries {
            if entry.visible && Self::is_informational(entry.target.kind) {
                entry.visible = false;
                ids.push(entry.id);
            }
        }
        if !ids.is_empty() {
            self.save();
        }
        ids
    }
}

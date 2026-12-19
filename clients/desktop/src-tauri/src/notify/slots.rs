//! 每个系统通知 ID 一条串行通道。同会话复用原槽位原地替换，展示总数封顶 5 条；
//! 替换或撤回只发取消信号，已提交给系统的发送必须等回执并清理后才能复用 ID。
use super::NotifyTarget;
use mesh_connector::notify::{MAX_VISIBLE_NOTIFICATIONS, NotifyTargetKind};
use std::sync::Arc;
use tokio::sync::{Mutex, oneshot};

const MAX_ACTIVE_NOTIFICATIONS: usize = MAX_VISIBLE_NOTIFICATIONS;

pub(super) struct Allocation {
    index: usize,
    generation: u64,
    lane: Arc<Mutex<()>>,
    cancelled: oneshot::Receiver<()>,
}

impl Allocation {
    pub(super) fn notification_id(&self) -> String {
        format!("mesh-notify-{}", self.index)
    }

    /// 等待排队/响应时可以立即取消；系统发送和撤销一旦提交，必须在锁内跑完。
    pub(super) async fn deliver<T, R>(
        &mut self,
        authorize: impl Future<Output = bool>,
        send: impl Future<Output = Option<R>>,
        close: impl Future<Output = ()>,
    ) -> Option<T>
    where
        R: Future<Output = T>,
    {
        let _guard = tokio::select! {
            biased;
            _ = &mut self.cancelled => return None,
            guard = self.lane.lock() => guard,
        };
        tokio::select! {
            biased;
            _ = &mut self.cancelled => return None,
            allowed = authorize => if !allowed { return None },
        }
        let response = send.await?;
        tokio::select! {
            biased;
            _ = &mut self.cancelled => {
                close.await;
                None
            }
            result = response => Some(result),
        }
    }
}

struct Entry {
    target: Option<NotifyTarget>,
    generation: u64,
    // 槽位清空或被覆盖时，丢弃发送端即可唤醒相应任务。
    _cancel: oneshot::Sender<()>,
}

impl Entry {
    /// 同 Hub 同会话（或同 Hub 汇总）共用单一槽位，原地替换为最新提醒，避免通知中心堆叠。
    fn matches(&self, target: &NotifyTarget) -> bool {
        self.target.as_ref().is_some_and(|previous| {
            target.hub_id == previous.hub_id && target.session_id == previous.session_id
        })
    }

    fn is_informational(&self) -> bool {
        self.target
            .as_ref()
            .is_none_or(|t| matches!(t.kind, NotifyTargetKind::Done | NotifyTargetKind::Failed))
    }
}

#[derive(Default)]
struct Slot {
    lane: Arc<Mutex<()>>,
    active: Option<Entry>,
}

#[derive(Default)]
pub(super) struct NotificationSlots {
    entries: Vec<Slot>,
    generation: u64,
}

impl NotificationSlots {
    pub(super) fn allocate(&mut self, target: Option<&NotifyTarget>) -> Allocation {
        let index = target
            .and_then(|t| {
                self.entries
                    .iter()
                    .position(|slot| slot.active.as_ref().is_some_and(|entry| entry.matches(t)))
            })
            .or_else(|| self.entries.iter().position(|slot| slot.active.is_none()))
            .unwrap_or_else(|| {
                if self.entries.len() < MAX_ACTIVE_NOTIFICATIONS {
                    self.entries.push(Slot::default());
                    self.entries.len() - 1
                } else {
                    // 优先淘汰最旧的普通完成/失败通知，尽量保留其他会话尚未处理的审批与提问。
                    self.entries
                        .iter()
                        .enumerate()
                        .filter(|(_, slot)| {
                            slot.active.as_ref().is_some_and(Entry::is_informational)
                        })
                        .min_by_key(|(_, slot)| slot.active.as_ref().map(|entry| entry.generation))
                        .or_else(|| {
                            self.entries.iter().enumerate().min_by_key(|(_, slot)| {
                                slot.active.as_ref().map(|entry| entry.generation)
                            })
                        })
                        .map_or(0, |(index, _)| index)
                }
            });
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let (cancel, cancelled) = oneshot::channel();
        let slot = &mut self.entries[index];
        slot.active = Some(Entry {
            target: target.cloned(),
            generation,
            _cancel: cancel,
        });
        Allocation {
            index,
            generation,
            lane: Arc::clone(&slot.lane),
            cancelled,
        }
    }

    pub(super) fn complete(&mut self, allocation: &Allocation) -> bool {
        let slot = &mut self.entries[allocation.index];
        slot.active
            .take_if(|entry| entry.generation == allocation.generation)
            .is_some()
    }

    pub(super) fn clear_hub(&mut self, hub_id: &str) {
        for slot in &mut self.entries {
            slot.active
                .take_if(|entry| entry.target.as_ref().is_some_and(|t| t.hub_id == hub_id));
        }
    }

    pub(super) fn dismiss_session(&mut self, hub_id: &str, session_id: &str) {
        for slot in &mut self.entries {
            slot.active.take_if(|entry| {
                entry.target.as_ref().is_some_and(|t| {
                    t.hub_id == hub_id && t.session_id.as_deref() == Some(session_id)
                })
            });
        }
    }

    pub(super) fn dismiss_request(
        &mut self,
        hub_id: &str,
        session_id: Option<&str>,
        request_id: &str,
    ) {
        let clean = request_id.trim();
        if clean.is_empty() {
            return;
        }
        for slot in &mut self.entries {
            slot.active.take_if(|entry| {
                entry.target.as_ref().is_some_and(|t| {
                    t.hub_id == hub_id
                        && matches!(
                            t.kind,
                            NotifyTargetKind::Approval | NotifyTargetKind::Question
                        )
                        && t.request_id.as_deref() == Some(clean)
                        && session_id.is_none_or(|sid| t.session_id.as_deref() == Some(sid))
                })
            });
        }
    }

    pub(super) fn dismiss_session_decisions(
        &mut self,
        hub_id: &str,
        session_id: &str,
        include_questions: bool,
    ) {
        for slot in &mut self.entries {
            slot.active.take_if(|entry| {
                entry.target.as_ref().is_some_and(|t| {
                    t.hub_id == hub_id
                        && t.session_id.as_deref() == Some(session_id)
                        && (t.kind == NotifyTargetKind::Approval
                            || (include_questions && t.kind == NotifyTargetKind::Question))
                })
            });
        }
    }

    pub(super) fn dismiss_informational(&mut self) {
        for slot in &mut self.entries {
            slot.active.take_if(|entry| entry.is_informational());
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn has_active_id(&self, id: &str) -> bool {
        let Some(index) = id
            .strip_prefix("mesh-notify-")
            .and_then(|s| s.parse::<usize>().ok())
        else {
            return false;
        };
        self.entries
            .get(index)
            .is_some_and(|slot| slot.active.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_connector::notify::NotifyTargetKind;
    use std::time::Duration;
    use tokio::time::timeout;

    fn target(hub: &str, session: &str, request: Option<&str>) -> NotifyTarget {
        NotifyTarget {
            hub_id: hub.into(),
            session_id: Some(session.into()),
            kind: if request.is_some() {
                NotifyTargetKind::Approval
            } else {
                NotifyTargetKind::Done
            },
            turn_id: None,
            request_id: request.map(str::to_owned),
        }
    }

    #[test]
    fn slots_collapse_same_session_and_auto_dismiss_by_request_session_or_focus() {
        let mut slots = NotificationSlots::default();
        let t = target("a:b", "c", None);
        let mut a = slots.allocate(Some(&t));
        let b = slots.allocate(Some(&target("a", "b:c", None)));
        let mut replacement = slots.allocate(Some(&t));
        assert_ne!(a.index, b.index);
        assert_eq!(a.notification_id(), replacement.notification_id());
        assert!(matches!(
            a.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(!slots.complete(&a));

        // 同会话的不同审批请求一律复用同一槽位原地覆盖，绝不堆叠多条。
        let mut r1 = slots.allocate(Some(&target("a:b", "c", Some("req1"))));
        assert_eq!(r1.notification_id(), replacement.notification_id());
        assert!(matches!(
            replacement.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        let mut r2 = slots.allocate(Some(&target("a:b", "c", Some("req2"))));
        assert_eq!(r2.notification_id(), r1.notification_id());
        assert!(matches!(
            r1.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));

        // 审批解决按 request_id 精准撤回对应通知；回到前台一键清理普通完成通知但保留审批。
        slots.dismiss_request("a:b", Some("c"), "req2");
        assert!(matches!(
            r2.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        let mut keep_ap = slots.allocate(Some(&target("a", "s-ap", Some("req-keep"))));
        slots.dismiss_informational();
        assert!(matches!(
            keep_ap.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        slots.dismiss_session("a", "s-ap");
        assert!(matches!(
            keep_ap.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        let mut turn_q = slots.allocate(Some(&NotifyTarget {
            hub_id: "a".into(),
            session_id: Some("s-q".into()),
            kind: NotifyTargetKind::Question,
            turn_id: None,
            request_id: Some("q-1".into()),
        }));
        slots.dismiss_session_decisions("a", "s-q", false);
        assert!(matches!(
            turn_q.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        slots.dismiss_session_decisions("a", "s-q", true);
        assert!(matches!(
            turn_q.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn clear_hub_only_releases_matching_hub_slots() {
        let mut slots = NotificationSlots::default();
        let mut replacement = slots.allocate(Some(&target("a:b", "c", None)));
        let mut b = slots.allocate(Some(&target("a", "b:c", None)));
        let plain = slots.allocate(None);
        slots.clear_hub("a:b");
        assert!(slots.complete(&plain));
        assert!(matches!(
            replacement.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(matches!(
            b.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(slots.complete(&b));
    }

    #[test]
    fn slots_evict_informational_before_approvals_and_bound_ids_strictly() {
        let mut slots = NotificationSlots::default();
        let mut ap = slots.allocate(Some(&target("hub", "s-ap", Some("req-1"))));
        let mut first_done = slots.allocate(Some(&target("hub", "s-done-0", None)));
        for i in 1..(MAX_ACTIVE_NOTIFICATIONS - 1) {
            assert_eq!(
                slots
                    .allocate(Some(&target("hub", &format!("s-done-{i}"), None)))
                    .index,
                i + 1
            );
        }
        // 超出 5 条上限时优先淘汰最旧的普通完成通知，保留待处理审批。
        let overflow = slots.allocate(Some(&target("hub", "s-done-overflow", None)));
        assert_eq!(overflow.index, first_done.index);
        assert!(matches!(
            first_done.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(matches!(
            ap.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn clearing_while_waiting_for_permission_never_submits()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut slots = NotificationSlots::default();
        let mut old = slots.allocate(Some(&target("hub", "session", None)));
        let (query, started) = oneshot::channel();
        let (submit, mut submission) = oneshot::channel();
        let task = tokio::spawn(async move {
            old.deliver(
                async {
                    let _ = query.send(());
                    std::future::pending().await
                },
                async {
                    let _ = submit.send(());
                    Some(std::future::ready(()))
                },
                async {},
            )
            .await
        });
        timeout(Duration::from_secs(2), started).await??;
        slots.clear_hub("hub");
        assert_eq!(timeout(Duration::from_secs(2), task).await??, None);
        assert_eq!(
            submission.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        Ok(())
    }

    #[tokio::test]
    async fn clearing_during_send_waits_for_receipt_then_closes_before_reuse()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut slots = NotificationSlots::default();
        let mut old = slots.allocate(Some(&target("hub", "s", None)));
        let (submitted, started) = oneshot::channel();
        let (accept, accepted) = oneshot::channel();
        let (closed, mut closure) = oneshot::channel();
        let task = tokio::spawn(async move {
            old.deliver(
                std::future::ready(true),
                async {
                    let _ = submitted.send(());
                    accepted.await.ok()?;
                    Some(std::future::pending::<()>())
                },
                async {
                    let _ = closed.send(());
                },
            )
            .await
        });
        timeout(Duration::from_secs(2), async {
            started.await?;
            slots.clear_hub("hub");
            let mut new = slots.allocate(None);
            assert!(new.lane.try_lock().is_err());
            let _ = accept.send(());
            let result = new
                .deliver(
                    std::future::ready(true),
                    async {
                        assert_eq!(closure.try_recv(), Ok(()));
                        Some(std::future::ready(42))
                    },
                    async {},
                )
                .await;
            assert_eq!(result, Some(42));
            assert_eq!(task.await?, None);
            Ok::<_, Box<dyn std::error::Error>>(())
        })
        .await??;
        Ok(())
    }
}

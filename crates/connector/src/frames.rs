//! 画面只保留每个附着流的最新一张。入站 FIFO 只传无载荷的就绪票据，通知广播完全不经过这里。
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use mesh_protocol::{Command, Event, EventEnvelope};
use tokio::sync::Notify;

#[derive(Default)]
pub(crate) struct FrameSlots {
    inner: Mutex<Inner>,
    next: AtomicU64,
    ready: Notify,
}

#[derive(Default)]
struct Inner {
    slots: VecDeque<Slot>,
    /// 每个 Hub 当前已晋升连接的代际号（0 表示无活跃连接）。
    /// 未晋升或已退场排空的旧连接严禁写入、清空或解绑当前连接的帧槽。
    hub_gen: HashMap<String, u64>,
}

struct Slot {
    hub: String,
    tab: String,
    session: String,
    attach_rpc: u64,
    image: Option<EventEnvelope>,
    ticket: Option<u64>,
}

impl Inner {
    fn is_active_gen(&self, hub: &str, conn_gen: u64) -> bool {
        conn_gen != 0 && self.hub_gen.get(hub).copied() == Some(conn_gen)
    }

    fn detach(&mut self, hub: &str, tab: &str) {
        self.slots.retain(|s| s.hub != hub || s.tab != tab);
    }

    fn invalidate(&mut self, hub: &str, owner: &str) {
        for s in self
            .slots
            .iter_mut()
            .filter(|s| s.hub == hub && s.session == owner)
        {
            s.image = None;
            s.ticket = None;
        }
    }

    fn offer(&mut self, hub: &str, envelope: EventEnvelope, next: &AtomicU64) -> Option<u64> {
        let Event::WebScreencastFrame { tab_id, .. } = &envelope.event else {
            return None;
        };
        let slot = self.slots.iter_mut().find(|s| {
            s.hub == hub && s.tab == *tab_id && envelope.session_id.as_deref() == Some(&s.session)
        })?;
        if slot.image.replace(envelope).is_some() {
            return None;
        }
        let ticket = next.fetch_add(1, Ordering::Relaxed);
        slot.ticket = Some(ticket);
        Some(ticket)
    }
}

impl FrameSlots {
    /// 激活指定 Hub 的新连接代际：递增代际号并清空该 Hub 残留的旧帧与旧票据，
    /// 保留已附着槽位，杜绝无感切链后孤儿票据死锁与旧连接并发污染。
    pub fn activate_conn(&self, hub: &str) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.hub_gen.entry(hub.to_owned()).or_insert(0);
        let next = entry.wrapping_add(1).max(1);
        *entry = next;
        for s in inner.slots.iter_mut().filter(|s| s.hub == hub) {
            s.image = None;
            s.ticket = None;
        }
        next
    }

    /// 附着指令发出即建槽（首帧可能早于响应）；解绑、重新附着同步撤销旧票据。
    pub fn command(&self, hub: &str, id: u64, command: &Command) {
        match command {
            Command::WebCdpAttach {
                tab_id, session_id, ..
            } => {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.slots.retain(|s| s.hub != hub || s.tab != *tab_id);
                inner.slots.push_back(Slot {
                    hub: hub.into(),
                    tab: tab_id.clone(),
                    session: session_id.clone(),
                    attach_rpc: id,
                    image: None,
                    ticket: None,
                });
            }
            Command::WebCdpDetach { tab_id } => self.detach(hub, tab_id),
            _ => {}
        }
    }

    pub fn reject(&self, hub: &str, id: u64) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .retain(|s| s.hub != hub || s.attach_rpc != id);
    }

    pub fn detach(&self, hub: &str, tab: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .detach(hub, tab);
    }

    pub fn detach_for_conn(&self, hub: &str, conn_gen: u64, tab: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.is_active_gen(hub, conn_gen) {
            inner.detach(hub, tab);
        }
    }

    pub fn disconnect(&self, hub: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.hub_gen.remove(hub);
        inner.slots.retain(|s| s.hub != hub);
    }

    /// 目标变化是顺序屏障，新帧不能借用旧票据越过它。保留仍挂接的其他页面。
    #[cfg(test)]
    pub fn invalidate(&self, hub: &str, owner: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate(hub, owner);
    }

    pub fn invalidate_for_conn(&self, hub: &str, conn_gen: u64, owner: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.is_active_gen(hub, conn_gen) {
            inner.invalidate(hub, owner);
        }
    }

    #[cfg(test)]
    pub fn offer(&self, hub: &str, envelope: EventEnvelope) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .offer(hub, envelope, &self.next)
    }

    pub fn offer_for_conn(&self, hub: &str, conn_gen: u64, envelope: EventEnvelope) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.is_active_gen(hub, conn_gen) {
            return None;
        }
        inner.offer(hub, envelope, &self.next)
    }

    /// 票据沿原入站序列到达后，才允许桥接线程取帧。旧代际票据自然失效。
    pub fn release(&self, ticket: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = inner.slots.iter_mut().find(|s| s.ticket == Some(ticket)) {
            slot.ticket = None;
            self.ready.notify_one();
        }
    }

    pub(crate) fn take(&self) -> Option<(String, EventEnvelope)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let i = inner
            .slots
            .iter()
            .position(|s| s.ticket.is_none() && s.image.is_some())?;
        let mut slot = inner.slots.remove(i)?;
        let frame = (slot.hub.clone(), slot.image.take()?);
        inner.slots.push_back(slot);
        Some(frame)
    }

    pub async fn recv(&self) -> (String, EventEnvelope) {
        loop {
            if let Some(frame) = self.take() {
                return frame;
            }
            self.ready.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn attach() -> Command {
        Command::WebCdpAttach {
            tab_id: "tab".into(),
            session_id: "s".into(),
            ws_url: String::new(),
            max_width: 100,
            max_height: 100,
            device_scale_factor: None,
            mobile: None,
        }
    }
    fn frame(n: i64) -> EventEnvelope {
        EventEnvelope {
            seq: 0,
            ts: n,
            session_id: Some("s".into()),
            event: Event::WebScreencastFrame {
                tab_id: "tab".into(),
                target_url: String::new(),
                title: String::new(),
                image_base64: n.to_string(),
                width: 100,
                height: 100,
                frame_id: None,
            },
        }
    }
    #[test]
    fn latest_frame_only_and_no_resurrection_after_barriers() {
        let slots = FrameSlots::default();
        slots.command("a", 1, &attach());
        slots.command("b", 1, &attach());
        let ticket = slots.offer("a", frame(1)).unwrap();
        assert!(slots.take().is_none());
        for n in 2..100 {
            assert!(slots.offer("a", frame(n)).is_none());
        }
        slots.release(ticket);
        assert!(slots.offer("a", frame(100)).is_none());
        assert_eq!(slots.take(), Some(("a".into(), frame(100))));
        assert!(slots.take().is_none());
        let old = slots.offer("a", frame(101)).unwrap();
        slots.invalidate("a", "s");
        let new = slots.offer("a", frame(102)).unwrap();
        slots.release(old);
        assert!(slots.take().is_none());
        slots.release(new);
        slots.command(
            "a",
            2,
            &Command::WebCdpDetach {
                tab_id: "tab".into(),
            },
        );
        assert!(slots.take().is_none());
        assert!(slots.offer("a", frame(103)).is_none());
        let b = slots.offer("b", frame(1)).unwrap();
        slots.release(b);
        slots.disconnect("a");
        assert_eq!(slots.take(), Some(("b".into(), frame(1))));
        slots.command("b", 3, &attach());
        slots.reject("b", 1);
        assert!(slots.offer("b", frame(2)).is_some());
        slots.reject("b", 3);
        assert!(slots.offer("b", frame(3)).is_none());
    }

    #[test]
    fn cutover_clears_orphan_tickets_and_blocks_stale_and_unpromoted_conns() {
        let slots = FrameSlots::default();
        slots.command("a", 1, &attach());

        // 未晋升连接（gen = 0）严禁写入或破坏帧槽
        assert!(slots.offer_for_conn("a", 0, frame(1)).is_none());
        slots.detach_for_conn("a", 0, "tab");
        slots.invalidate_for_conn("a", 0, "s");

        // 初代连接激活并产出一张未释放的孤儿票据（模拟切链时旧 incoming 丢弃 Preview）
        let gen1 = slots.activate_conn("a");
        let orphan = slots
            .offer_for_conn("a", gen1, frame(2))
            .expect("gen1 票据");
        assert!(slots.take().is_none());

        // 无感切链激活新代际：清空旧帧与孤儿票据，保留已附着槽位
        let gen2 = slots.activate_conn("a");
        assert_ne!(gen1, gen2);
        // 旧连接在排空期晚到的帧、失败与屏障均被代际隔离拦截
        assert!(slots.offer_for_conn("a", gen1, frame(3)).is_none());
        slots.detach_for_conn("a", gen1, "tab");
        slots.invalidate_for_conn("a", gen1, "s");
        slots.release(orphan);
        assert!(slots.take().is_none());

        // 新连接首帧可正常写入、释放并被消费，绝不冻屏死锁
        let fresh = slots
            .offer_for_conn("a", gen2, frame(4))
            .expect("gen2 票据");
        slots.release(fresh);
        assert_eq!(slots.take(), Some(("a".into(), frame(4))));
    }
}

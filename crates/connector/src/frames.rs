//! 画面只保留每个附着流的最新一张。入站 FIFO 只传无载荷的就绪票据，通知广播完全不经过这里。
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use mesh_protocol::{Command, Event, EventEnvelope};
use tokio::sync::Notify;

#[derive(Default)]
pub(crate) struct FrameSlots {
    slots: Mutex<VecDeque<Slot>>,
    next: AtomicU64,
    ready: Notify,
}

struct Slot {
    hub: String,
    tab: String,
    session: String,
    attach_rpc: u64,
    image: Option<EventEnvelope>,
    ticket: Option<u64>,
}

impl FrameSlots {
    /// 附着指令发出即建槽（首帧可能早于响应）；解绑、重新附着同步撤销旧票据。
    pub fn command(&self, hub: &str, id: u64, command: &Command) {
        match command {
            Command::WebCdpAttach {
                tab_id, session_id, ..
            } => {
                let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                slots.retain(|s| s.hub != hub || s.tab != *tab_id);
                slots.push_back(Slot {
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
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|s| s.hub != hub || s.attach_rpc != id);
    }

    pub fn detach(&self, hub: &str, tab: &str) {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|s| s.hub != hub || s.tab != tab);
    }

    pub fn disconnect(&self, hub: &str) {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|s| s.hub != hub);
    }

    /// 目标变化是顺序屏障，新帧不能借用旧票据越过它。保留仍挂接的其他页面。
    pub fn invalidate(&self, hub: &str, owner: &str) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        for s in slots
            .iter_mut()
            .filter(|s| s.hub == hub && s.session == owner)
        {
            s.image = None;
            s.ticket = None;
        }
    }

    pub fn offer(&self, hub: &str, envelope: EventEnvelope) -> Option<u64> {
        let Event::WebScreencastFrame { tab_id, .. } = &envelope.event else {
            return None;
        };
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots.iter_mut().find(|s| {
            s.hub == hub && s.tab == *tab_id && envelope.session_id.as_deref() == Some(&s.session)
        })?;
        if slot.image.replace(envelope).is_some() {
            return None;
        }
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        slot.ticket = Some(ticket);
        Some(ticket)
    }

    /// 票据沿原入站序列到达后，才允许桥接线程取帧。旧代际票据自然失效。
    pub fn release(&self, ticket: u64) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.iter_mut().find(|s| s.ticket == Some(ticket)) {
            slot.ticket = None;
            self.ready.notify_one();
        }
    }

    pub(crate) fn take(&self) -> Option<(String, EventEnvelope)> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let i = slots
            .iter()
            .position(|s| s.ticket.is_none() && s.image.is_some())?;
        let mut slot = slots.remove(i)?;
        let frame = (slot.hub.clone(), slot.image.take()?);
        slots.push_back(slot);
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
}

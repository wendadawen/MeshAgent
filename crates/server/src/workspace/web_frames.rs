//! 单连接的轮转帧槽和等待出站队列确认的失败通知。
use mesh_protocol::{Event, EventEnvelope};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use tokio::sync::Notify;

/// 每条连接一个收件箱。每次附着用唯一代际占一个槽，旧流退出后不能再写入。轮转取帧避免快标签饿死慢标签。
#[derive(Default)]
pub(crate) struct WebFrames {
    slots: Mutex<VecDeque<(u64, Option<EventEnvelope>)>>,
    ready: Notify,
    failures: Mutex<HashMap<String, EventEnvelope>>,
}

impl WebFrames {
    pub(in crate::workspace) fn attach(&self, generation: u64, tab_id: &str) {
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id);
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back((generation, None));
    }

    pub(in crate::workspace) fn detach(&self, generation: u64) {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(id, _)| *id != generation);
    }

    /// 页面导航或视口重排时，撤回尚未交给网关的上一张画面，但不影响同连接的其他标签。
    pub(super) fn invalidate(&self, generation: u64) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, image)) = slots.iter_mut().find(|(id, _)| *id == generation) {
            *image = None;
        }
    }

    /// 写入当前代际的最新帧；若覆盖了尚未消费的旧帧，返回其 `frame_id` 以便调用方立即注销在途占位。
    pub(super) fn publish(&self, generation: u64, frame: EventEnvelope) -> Option<u64> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let (_, slot) = slots.iter_mut().find(|(id, _)| *id == generation)?;
        let replaced = slot.replace(frame);
        self.ready.notify_one();
        match replaced.map(|ev| ev.event) {
            Some(Event::WebScreencastFrame { frame_id, .. }) => frame_id,
            _ => None,
        }
    }

    pub(super) fn take(&self) -> Option<EventEnvelope> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let pos = slots.iter().position(|(_, slot)| slot.is_some())?;
        let (id, frame) = slots.remove(pos)?;
        slots.push_back((id, None));
        frame
    }

    pub(crate) async fn recv(&self) -> EventEnvelope {
        loop {
            if let Some(frame) = self.take() {
                return frame;
            }
            self.ready.notified().await;
        }
    }

    // 失败通知仍走瞬态控制通道，保留到本连接消费，以便 Lagged 时补发。
    pub(crate) fn remember_failure(&self, tab: String, event: EventEnvelope) {
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tab, event);
    }

    pub(crate) fn failures(&self, tab: Option<&str>) -> Vec<EventEnvelope> {
        let failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        match tab {
            Some(id) => failures.get(id).cloned().into_iter().collect(),
            None => failures.values().cloned().collect(),
        }
    }

    /// 锁内只尝试非阻塞入队；重连已撤销的通知不再发送，满队列时保留原项。
    pub(crate) fn forward_control(
        &self,
        event: &EventEnvelope,
        send: impl FnOnce(EventEnvelope) -> bool,
    ) -> bool {
        let Event::WebPreviewFailed { tab_id, .. } = &event.event else {
            return send(event.clone());
        };
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let Some(current) = failures.get(tab_id) else {
            return true;
        };
        if !send(current.clone()) {
            return false;
        }
        failures.remove(tab_id);
        true
    }
}

#[cfg(test)]
impl WebFrames {
    /// 在内存测试里模拟同一附着代际连续上报 CDP 画面。
    pub(crate) fn publish_test_frame(&self, frame: EventEnvelope) {
        if self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            self.attach(1, "tab");
        }
        self.publish(1, frame);
    }
}

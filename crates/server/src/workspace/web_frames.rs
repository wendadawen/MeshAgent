//! 单连接的轮转帧槽、独立有界网页交互事件队列和等待出站队列确认的失败通知。

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use mesh_protocol::{Event, EventEnvelope};
use tokio::sync::Notify;

/// 单连接网页交互事件队列上限（弹窗、下拉菜单、文件选择器等与帧槽隔离，绝不被高频画面覆盖）。
const MAX_CONTROL_QUEUE: usize = 64;

#[derive(Default)]
struct WebFramesInner {
    slots: VecDeque<(u64, Option<EventEnvelope>)>,
    control_queue: VecDeque<(u64, EventEnvelope)>,
}

/// 每条连接一个收件箱。每次附着用唯一代际占一个槽，旧流退出后不能再写入。
/// 交互控制事件进入独立有界队列并在 `recv()` 中优先弹出；画面帧轮转取槽避免快标签饿死慢标签。
#[derive(Default)]
pub(crate) struct WebFrames {
    inner: Mutex<WebFramesInner>,
    ready: Notify,
    failures: Mutex<HashMap<String, EventEnvelope>>,
}

impl WebFrames {
    pub(in crate::workspace) fn attach(&self, generation: u64, tab_id: &str) {
        crate::util::lock_unpoisoned(&self.failures).remove(tab_id);
        crate::util::lock_unpoisoned(&self.inner)
            .slots
            .push_back((generation, None));
    }

    pub(in crate::workspace) fn detach(&self, generation: u64) {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        inner.slots.retain(|(id, _)| *id != generation);
        inner.control_queue.retain(|(id, _)| *id != generation);
    }

    /// 页面导航或视口重排时，撤回尚未交给网关的上一张画面，但不影响同连接的其他标签与交互事件队列。
    pub(super) fn invalidate(&self, generation: u64) {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        if let Some((_, image)) = inner.slots.iter_mut().find(|(id, _)| *id == generation) {
            *image = None;
        }
    }

    /// 弹窗已关闭或顶层导航完成时，撤回本代际尚未下发的过时 `WebDialogOpening` 通知。
    pub(super) fn clear_dialogs(&self, generation: u64) {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        inner
            .control_queue
            .retain(|(id, ev)| *id != generation || !is_blocking_dialog(ev));
    }

    /// 写入当前代际的最新帧；若覆盖了尚未消费的旧帧，返回其 `frame_id` 以便调用方立即注销在途占位。
    pub(super) fn publish(&self, generation: u64, frame: EventEnvelope) -> Option<u64> {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        let (_, slot) = inner.slots.iter_mut().find(|(id, _)| *id == generation)?;
        let replaced = slot.replace(frame);
        self.ready.notify_one();
        match replaced.map(|ev| ev.event) {
            Some(Event::WebScreencastFrame { frame_id, .. }) => frame_id,
            _ => None,
        }
    }

    /// 向本连接私有控制事件队列投递网页交互事件（弹窗/下拉菜单/文件选择器），独立于帧槽且不广播给其他连接。
    pub(super) fn push_control(&self, generation: u64, event: EventEnvelope) -> bool {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        if !inner.slots.iter().any(|(id, _)| *id == generation) {
            return false;
        }
        while inner.control_queue.len() >= MAX_CONTROL_QUEUE {
            evict_control_entry(&mut inner.control_queue, generation);
        }
        inner.control_queue.push_back((generation, event));
        self.ready.notify_one();
        true
    }

    pub(super) fn take(&self) -> Option<EventEnvelope> {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        if let Some((_, ctrl)) = inner.control_queue.pop_front() {
            return Some(ctrl);
        }
        let pos = inner.slots.iter().position(|(_, slot)| slot.is_some())?;
        let (id, frame) = inner.slots.remove(pos)?;
        inner.slots.push_back((id, None));
        frame
    }

    pub(crate) async fn recv(&self) -> EventEnvelope {
        loop {
            let notified = self.ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(frame) = self.take() {
                return frame;
            }
            notified.await;
        }
    }

    // 失败通知仍走瞬态控制通道，保留到本连接消费，以便 Lagged 时补发。
    pub(crate) fn remember_failure(&self, tab: String, event: EventEnvelope) {
        crate::util::lock_unpoisoned(&self.failures).insert(tab, event);
    }

    pub(crate) fn failures(&self, tab: Option<&str>) -> Vec<EventEnvelope> {
        let failures = crate::util::lock_unpoisoned(&self.failures);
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
        let mut failures = crate::util::lock_unpoisoned(&self.failures);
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

fn is_blocking_dialog(env: &EventEnvelope) -> bool {
    matches!(env.event, Event::WebDialogOpening { .. })
}

/// 队列满时优先淘汰同代际非弹窗、再淘汰同代际最旧项、再淘汰他页非弹窗；
/// 仅当队列全为他页阻塞弹窗时退化为 `pop_front()`，避免标签洪泛把其他标签的阻塞弹窗静默顶掉。
fn evict_control_entry(queue: &mut VecDeque<(u64, EventEnvelope)>, incoming_gen: u64) {
    let victim = queue
        .iter()
        .position(|(g, ev)| *g == incoming_gen && !is_blocking_dialog(ev))
        .or_else(|| queue.iter().position(|(g, _)| *g == incoming_gen))
        .or_else(|| queue.iter().position(|(_, ev)| !is_blocking_dialog(ev)));
    if let Some(idx) = victim {
        queue.remove(idx);
    } else {
        queue.pop_front();
    }
}

#[cfg(test)]
impl WebFrames {
    /// 在内存测试里模拟同一附着代际连续上报 CDP 画面。
    pub(crate) fn publish_test_frame(&self, frame: EventEnvelope) {
        if crate::util::lock_unpoisoned(&self.inner).slots.is_empty() {
            self.attach(1, "tab");
        }
        self.publish(1, frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_protocol::{WebDialogKind, WebFileChooserMode};

    fn frame_env(data: &str) -> EventEnvelope {
        EventEnvelope {
            seq: 0,
            ts: 1,
            session_id: Some("s1".into()),
            event: Event::WebScreencastFrame {
                tab_id: "t1".into(),
                target_url: String::new(),
                title: String::new(),
                image_base64: data.into(),
                width: 800,
                height: 600,
                frame_id: None,
            },
        }
    }

    fn dialog_env(msg: &str) -> EventEnvelope {
        EventEnvelope {
            seq: 0,
            ts: 2,
            session_id: Some("s1".into()),
            event: Event::WebDialogOpening {
                tab_id: "t1".into(),
                dialog_type: WebDialogKind::Alert,
                message: msg.into(),
                default_prompt: None,
                url: "https://example.com".into(),
            },
        }
    }

    #[tokio::test]
    async fn control_queue_prioritizes_over_frames_and_isolates_generations() {
        let conn_a = WebFrames::default();
        let conn_b = WebFrames::default();
        conn_a.attach(1, "t1");
        conn_a.attach(2, "t2");
        conn_b.attach(1, "t1");

        // 画面帧先入槽、交互事件后入队：recv() 优先弹出交互事件，后续高频画面绝不覆盖交互事件。
        conn_a.publish(1, frame_env("frame-1"));
        assert!(conn_a.push_control(1, dialog_env("confirm-delete")));
        assert!(conn_a.push_control(
            2,
            EventEnvelope {
                seq: 0,
                ts: 3,
                session_id: Some("s1".into()),
                event: Event::WebFileChooser {
                    tab_id: "t2".into(),
                    backend_node_id: 7,
                    mode: WebFileChooserMode::Single,
                    accept: vec![".png".into()],
                },
            },
        ));
        conn_a.publish(1, frame_env("frame-2"));
        assert!(
            conn_b.take().is_none(),
            "其他连接收件箱绝不收到跨连接交互事件"
        );

        // 拆离代际 2 仅清除代际 2 的待投递交互事件，不影响代际 1。
        conn_a.detach(2);
        assert!(!conn_a.push_control(2, dialog_env("stale")));

        let first = conn_a.recv().await;
        assert!(matches!(
            first.event,
            Event::WebDialogOpening { ref message, .. } if message == "confirm-delete"
        ));
        let second = conn_a.recv().await;
        assert!(matches!(
            second.event,
            Event::WebScreencastFrame { ref image_base64, .. } if image_base64 == "frame-2"
        ));
        assert!(conn_a.take().is_none());

        // 超过队列上限时按 FIFO 淘汰最旧项，保证内存有界。
        for i in 0..(MAX_CONTROL_QUEUE + 5) {
            assert!(conn_a.push_control(1, dialog_env(&format!("m-{i}"))));
        }
        let oldest = conn_a.recv().await;
        assert!(matches!(
            oldest.event,
            Event::WebDialogOpening { ref message, .. } if message == "m-5"
        ));
    }

    #[tokio::test]
    async fn control_queue_eviction_protects_other_tab_blocking_dialog() {
        let frames = WebFrames::default();
        frames.attach(1, "tab-a");
        frames.attach(2, "tab-b");

        let chooser = |tab: &str, id: u64| EventEnvelope {
            seq: 0,
            ts: id as i64,
            session_id: Some("s1".into()),
            event: Event::WebFileChooser {
                tab_id: tab.into(),
                backend_node_id: id,
                mode: WebFileChooserMode::Single,
                accept: Vec::new(),
            },
        };

        // 标签 A 先收到阻塞弹窗，随后标签 B 洪泛超过 64 条交互事件，绝不能把标签 A 的阻塞弹窗顶掉。
        assert!(frames.push_control(1, dialog_env("blocking-a")));
        for i in 0..(MAX_CONTROL_QUEUE + 12) {
            assert!(frames.push_control(2, chooser("tab-b", i as u64)));
        }
        let first = frames.recv().await;
        assert!(matches!(
            first.event,
            Event::WebDialogOpening { ref message, .. } if message == "blocking-a"
        ));
        while frames.take().is_some() {}

        // 标签 A 先收到 1 个阻塞弹窗 + 63 个文件选择器，标签 B 推入新事件时应优先淘汰非弹窗而非顶掉标签 A 弹窗。
        assert!(frames.push_control(1, dialog_env("keep-a")));
        for i in 0..(MAX_CONTROL_QUEUE - 1) {
            assert!(frames.push_control(1, chooser("tab-a", i as u64)));
        }
        assert!(frames.push_control(2, chooser("tab-b", 999)));
        let kept = frames.recv().await;
        assert!(matches!(
            kept.event,
            Event::WebDialogOpening { ref message, .. } if message == "keep-a"
        ));
    }
}

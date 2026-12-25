//! 只合并同 Hub 连续的数据事件。任何控制、跨 Hub、滞后都留作下一次单独处理。
use super::{BridgeEventDto, HubEvent};
use crate::pool::StampedHubEvent;
use mesh_protocol::{Event, EventEnvelope};
use std::time::Duration;
use tokio::sync::broadcast::{
    Receiver,
    error::{RecvError, TryRecvError},
};
use tokio::time::{Instant, timeout_at};

const MAX_EVENTS: usize = 32;
const MAX_BYTES: usize = 128 * 1024;
const MICRO_WINDOW: Duration = Duration::from_millis(1);

/// 按最坏 JSON 转义和固定字段留量计费，不再为测大小预先序列化。超大单件独立发送。
fn charge(env: &EventEnvelope) -> Option<usize> {
    let len = |v: &Option<String>| v.as_ref().map_or(0, String::len);
    let payload = match &env.event {
        Event::TextDelta { text } | Event::ThinkingDelta { text } => text.len(),
        Event::ContextUpdated { .. } => 0,
        Event::SessionUpdated { session: s } => {
            let models: usize = s
                .agent_models
                .values()
                .map(|p| p.model.len() + len(&p.effort) + len(&p.context_tier))
                .sum();
            // 固定字段含最多五种厂商偏好。
            return Some(
                2048 + 6
                    * (models
                        + s.id.len()
                        + s.title.len()
                        + s.model.len()
                        + len(&s.effort)
                        + len(&s.context_tier)
                        + len(&s.cwd)
                        + len(&s.external_id)
                        + len(&s.parent_id)
                        + len(&env.session_id)),
            );
        }
        _ => return None,
    };
    Some(256 + 6 * (payload + len(&env.session_id)))
}

pub(super) struct BridgeInput {
    rx: Receiver<StampedHubEvent>,
    staged: Option<Result<StampedHubEvent, RecvError>>,
}
impl BridgeInput {
    pub fn new(rx: Receiver<StampedHubEvent>) -> Self {
        Self { rx, staged: None }
    }
    pub async fn recv(&mut self) -> Result<StampedHubEvent, RecvError> {
        if let Some(next) = self.staged.take() {
            return next;
        }
        self.rx.recv().await
    }
    pub async fn batch(
        &mut self,
        hub_id: String,
        slot_gen: u64,
        first: EventEnvelope,
    ) -> BridgeEventDto {
        if first.seq == 0 {
            return BridgeEventDto::Envelope {
                hub_id,
                envelope: first,
            };
        }
        let mut bytes = charge(&first).unwrap_or(MAX_BYTES) + 128 + 6 * hub_id.len();
        let mut envelopes = vec![first];
        let deadline = Instant::now() + MICRO_WINDOW;
        while envelopes.len() < MAX_EVENTS && bytes < MAX_BYTES {
            let next = match self.rx.try_recv() {
                Ok(ev) => Ok(ev),
                Err(TryRecvError::Closed) => Err(RecvError::Closed),
                Err(TryRecvError::Lagged(n)) => Err(RecvError::Lagged(n)),
                // 首件不等定时器。只有确认已在突发流内，才合并紧随其后的微批。
                Err(TryRecvError::Empty) if envelopes.len() > 1 => {
                    match timeout_at(deadline, self.rx.recv()).await {
                        Ok(ev) => ev,
                        Err(_) => break,
                    }
                }
                Err(TryRecvError::Empty) => break,
            };
            if let Ok(StampedHubEvent {
                slot_gen: next_gen,
                event:
                    HubEvent::Envelope {
                        hub_id: id,
                        envelope,
                    },
            }) = &next
                && *next_gen == slot_gen
                && *id == hub_id
                && envelopes.last().is_some_and(|tail| envelope.seq > tail.seq)
                && let Some(cost) = charge(envelope)
                && bytes + cost <= MAX_BYTES
                && let Ok(StampedHubEvent {
                    event: HubEvent::Envelope { envelope, .. },
                    ..
                }) = next
            {
                bytes += cost;
                envelopes.push(envelope);
            } else {
                self.staged = Some(next);
                break;
            }
        }
        BridgeEventDto::EnvelopeBatch { hub_id, envelopes }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::ConnectionState;
    use mesh_protocol::StreamChannel;
    use tokio::sync::broadcast;

    fn env(seq: u64) -> EventEnvelope {
        EventEnvelope {
            seq,
            session_id: Some("s".into()),
            ts: seq as i64,
            event: Event::TextDelta { text: "字".into() },
        }
    }
    fn event(hub: &str, envelope: EventEnvelope) -> StampedHubEvent {
        StampedHubEvent {
            slot_gen: 1,
            event: HubEvent::Envelope {
                hub_id: hub.into(),
                envelope,
            },
        }
    }
    async fn take(input: &mut BridgeInput) -> (String, Vec<EventEnvelope>) {
        let StampedHubEvent {
            slot_gen,
            event: HubEvent::Envelope { hub_id, envelope },
        } = input.recv().await.unwrap()
        else {
            unreachable!()
        };
        let batch = input.batch(hub_id, slot_gen, envelope).await;
        let json = serde_json::to_value(&batch).unwrap();
        assert_eq!(json["kind"], "envelope_batch");
        assert!(json["hubId"].is_string());
        let BridgeEventDto::EnvelopeBatch { hub_id, envelopes } = batch else {
            unreachable!()
        };
        (hub_id, envelopes)
    }
    #[tokio::test]
    async fn burst_preserves_hub_seq_rollback_and_state_barriers() {
        let (tx, rx) = broadcast::channel(64);
        let mut input = BridgeInput::new(rx);
        let rollback = EventEnvelope {
            event: Event::StreamRollback {
                channel: StreamChannel::Text,
                chars: 1,
            },
            ..env(3)
        };
        for e in [env(1), env(2), rollback.clone(), env(4)] {
            tx.send(event("a", e)).unwrap();
        }
        tx.send(event("b", env(1))).unwrap();
        tx.send(StampedHubEvent {
            slot_gen: 1,
            event: HubEvent::StateChanged {
                hub_id: "b".into(),
                state: ConnectionState::Connecting,
            },
        })
        .unwrap();
        assert_eq!(take(&mut input).await, ("a".into(), vec![env(1), env(2)]));
        assert_eq!(take(&mut input).await.1, vec![rollback]);
        assert_eq!(take(&mut input).await.1, vec![env(4)]);
        assert_eq!(take(&mut input).await, ("b".into(), vec![env(1)]));
        assert!(matches!(
            input.recv().await,
            Ok(StampedHubEvent {
                event: HubEvent::StateChanged { .. },
                ..
            })
        ));
    }
    #[tokio::test]
    async fn seq_reset_and_ephemeral_events_are_batch_barriers() {
        let (tx, rx) = broadcast::channel(8);
        let mut input = BridgeInput::new(rx);
        for seq in [7, 9, 9, 2, 0, 3] {
            tx.send(event("a", env(seq))).unwrap();
        }
        assert_eq!(take(&mut input).await.1, vec![env(7), env(9)]);
        assert_eq!(take(&mut input).await.1, vec![env(9)]);
        assert_eq!(take(&mut input).await.1, vec![env(2)]);
        assert!(matches!(
            input.recv().await,
            Ok(StampedHubEvent {
                event: HubEvent::Envelope { envelope, .. },
                ..
            }) if envelope.seq == 0
        ));
        assert_eq!(take(&mut input).await.1, vec![env(3)]);
    }

    #[tokio::test]
    async fn bounded_batches_stage_lag_without_swallowing_the_tail() {
        let (tx, rx) = broadcast::channel(64);
        let mut input = BridgeInput::new(rx);
        for seq in 1..=34 {
            tx.send(event("a", env(seq))).unwrap();
        }
        let big = EventEnvelope {
            event: Event::TextDelta {
                text: "x".repeat(MAX_BYTES),
            },
            ..env(35)
        };
        tx.send(event("a", big.clone())).unwrap();
        assert_eq!(take(&mut input).await.1.len(), MAX_EVENTS);
        assert_eq!(take(&mut input).await.1, vec![env(33), env(34)]);
        assert_eq!(take(&mut input).await.1, vec![big]);
        for seq in 40..=105 {
            tx.send(event("a", env(seq))).unwrap();
        }
        let out = input.batch("a".into(), 1, env(39)).await;
        assert!(matches!(out,BridgeEventDto::EnvelopeBatch {envelopes,..} if envelopes==[env(39)]));
        assert!(matches!(input.recv().await, Err(RecvError::Lagged(2))));
        assert_eq!(take(&mut input).await.1[0].seq, 42);
    }
}

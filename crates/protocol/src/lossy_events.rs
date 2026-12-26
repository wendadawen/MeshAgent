//! 事件列表的向前兼容反序列化：跳过未知未来事件，避免单条新事件击穿整个会话详情。
//!
//! 仅跳过「信封头合法且为未知事件类型（或包含未知未来枚举变体）」的条目；
//! 真正损坏的信封头（如缺失/非法 `seq`）或已知事件的字段类型错误仍按 `Err` 拒绝。

use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

use crate::event::EventEnvelope;

const MAX_RAW_DEPTH: u8 = 64;

/// 已知 `Event` 变体 `type` 标签清单（与 `event.rs` 中 `Event` 严格一一对应）。
const KNOWN_EVENT_TYPES: &[&str] = &[
    "hub_invalidated",
    "session_updated",
    "collab_turn_updated",
    "user_message",
    "queue_updated",
    "turn_started",
    "text_delta",
    "thinking_delta",
    "stream_rollback",
    "tool_started",
    "tool_finished",
    "approval_requested",
    "approval_resolved",
    "question_requested",
    "question_resolved",
    "request_escalated",
    "agent_switched",
    "context_updated",
    "turn_finished",
    "web_screencast_frame",
    "web_agent_pointer",
    "web_dialog_opening",
    "web_select_menu",
    "web_file_chooser",
    "web_preview_failed",
    "web_targets_changed",
    "bg_tasks_changed",
    "user_steered",
];

#[derive(Debug, Clone)]
enum RawValue {
    Null,
    Bool(bool),
    U64(u64),
    I64(i64),
    F64(f64),
    String(String),
    Seq(Vec<RawValue>),
    Map(Vec<(String, RawValue)>),
}

struct RawSeed(u8);

impl<'de> DeserializeSeed<'de> for RawSeed {
    type Value = RawValue;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if self.0 == 0 {
            return Err(de::Error::custom("事件载荷 JSON 嵌套层级超过上限"));
        }
        deserializer.deserialize_any(RawVisitor(self.0))
    }
}

struct RawVisitor(u8);

impl<'de> Visitor<'de> for RawVisitor {
    type Value = RawValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("任意合法 JSON 值")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(RawValue::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(RawValue::I64(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(RawValue::U64(v))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
        Ok(RawValue::F64(v))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(RawValue::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(RawValue::String(v))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(RawValue::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(RawValue::Null)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        RawSeed(self.0.saturating_sub(1)).deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let next_depth = self.0.saturating_sub(1);
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(RawSeed(next_depth))? {
            items.push(elem);
        }
        Ok(RawValue::Seq(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let next_depth = self.0.saturating_sub(1);
        let mut entries = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            let val = map.next_value_seed(RawSeed(next_depth))?;
            entries.push((key, val));
        }
        Ok(RawValue::Map(entries))
    }
}

#[derive(Debug)]
struct ReplayError(String);

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReplayError {}

impl de::Error for ReplayError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

struct RawDeserializer<'a>(&'a RawValue);

impl<'de> Deserializer<'de> for RawDeserializer<'_> {
    type Error = ReplayError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            RawValue::Null => visitor.visit_unit(),
            RawValue::Bool(b) => visitor.visit_bool(*b),
            RawValue::U64(n) => visitor.visit_u64(*n),
            RawValue::I64(n) => visitor.visit_i64(*n),
            RawValue::F64(n) => visitor.visit_f64(*n),
            RawValue::String(s) => visitor.visit_str(s),
            RawValue::Seq(items) => visitor.visit_seq(RawSeqAccess { iter: items.iter() }),
            RawValue::Map(entries) => visitor.visit_map(RawMapAccess {
                iter: entries.iter(),
                value: None,
            }),
        }
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            RawValue::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            RawValue::String(s) => visitor.visit_enum(de::value::StrDeserializer::new(s)),
            RawValue::Map(entries) => visitor.visit_enum(RawMapAccess {
                iter: entries.iter(),
                value: None,
            }),
            _ => self.deserialize_any(visitor),
        }
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier ignored_any
    }
}

struct RawSeqAccess<'a> {
    iter: std::slice::Iter<'a, RawValue>,
}

impl<'de> SeqAccess<'de> for RawSeqAccess<'_> {
    type Error = ReplayError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some(item) => seed.deserialize(RawDeserializer(item)).map(Some),
            None => Ok(None),
        }
    }
}

struct RawMapAccess<'a> {
    iter: std::slice::Iter<'a, (String, RawValue)>,
    value: Option<&'a RawValue>,
}

impl<'de> MapAccess<'de> for RawMapAccess<'_> {
    type Error = ReplayError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some((key, val)) => {
                self.value = Some(val);
                seed.deserialize(de::value::StrDeserializer::new(key))
                    .map(Some)
            }
            None => Ok(None),
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let Some(val) = self.value.take() else {
            return Err(de::Error::custom("内部映射状态缺失"));
        };
        seed.deserialize(RawDeserializer(val))
    }
}

impl<'de> de::EnumAccess<'de> for RawMapAccess<'_> {
    type Error = ReplayError;
    type Variant = Self;

    fn variant_seed<V>(mut self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let Some((key, val)) = self.iter.next() else {
            return Err(de::Error::custom("枚举映射为空"));
        };
        self.value = Some(val);
        let variant = seed.deserialize(de::value::StrDeserializer::new(key))?;
        Ok((variant, self))
    }
}

impl<'de> de::VariantAccess<'de> for RawMapAccess<'_> {
    type Error = ReplayError;

    fn unit_variant(self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn newtype_variant_seed<T>(mut self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        let Some(val) = self.value.take() else {
            return Err(de::Error::custom("枚举载荷缺失"));
        };
        seed.deserialize(RawDeserializer(val))
    }

    fn tuple_variant<V>(self, _len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let Some(val) = self.value else {
            return Err(de::Error::custom("枚举载荷缺失"));
        };
        RawDeserializer(val).deserialize_seq(visitor)
    }

    fn struct_variant<V>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let Some(val) = self.value else {
            return Err(de::Error::custom("枚举载荷缺失"));
        };
        RawDeserializer(val).deserialize_map(visitor)
    }
}

#[derive(Deserialize)]
struct EnvelopeHeader {
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    seq: u64,
    ts: i64,
    session_id: Option<String>,
    event: EventTagOnly,
}

impl EnvelopeHeader {
    fn is_valid_shape(&self) -> bool {
        let _ = (self.seq, self.ts, self.session_id.as_deref());
        !self.event.kind.is_empty()
    }
}

#[derive(Deserialize)]
struct EventTagOnly {
    #[serde(rename = "type")]
    kind: String,
}

struct LossyEventVecVisitor;

impl<'de> Visitor<'de> for LossyEventVecVisitor {
    type Value = Vec<EventEnvelope>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("事件信封数组")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut events = Vec::new();
        while let Some(raw) = seq.next_element_seed(RawSeed(MAX_RAW_DEPTH))? {
            match EventEnvelope::deserialize(RawDeserializer(&raw)) {
                Ok(env) => events.push(env),
                Err(err) => {
                    let header = EnvelopeHeader::deserialize(RawDeserializer(&raw))
                        .map_err(|hdr_err| de::Error::custom(hdr_err.0))?;
                    let is_unknown_event = header.is_valid_shape()
                        && !KNOWN_EVENT_TYPES.contains(&header.event.kind.as_str());
                    let is_unknown_variant = err.0.contains("unknown variant");
                    if is_unknown_event || is_unknown_variant {
                        continue;
                    }
                    return Err(de::Error::custom(err.0));
                }
            }
        }
        Ok(events)
    }
}

/// 反序列化 `Vec<EventEnvelope>`，安全跳过未知未来事件与未知未来枚举变体。
pub(crate) fn deserialize_event_envelopes_lossy<'de, D>(
    deserializer: D,
) -> Result<Vec<EventEnvelope>, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_seq(LossyEventVecVisitor)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{Event, EventEnvelope, Reply};

    #[test]
    fn session_detail_skips_unknown_future_events_and_variants() -> Result<(), serde_json::Error> {
        let payload = json!({
            "type": "session_detail",
            "session": {
                "id": "s1",
                "title": "Demo",
                "provider": "mock",
                "model": "mock-1",
                "permission": "auto",
                "status": "idle",
                "external_id": null,
                "parent_id": null,
                "archived": false,
                "context_used": null,
                "created_at": 1,
                "updated_at": 2
            },
            "events": [
                {
                    "seq": 1,
                    "ts": 100,
                    "session_id": "s1",
                    "event": { "type": "text_delta", "text": "before" }
                },
                {
                    "seq": 2,
                    "ts": 101,
                    "session_id": "s1",
                    "event": { "type": "brand_new_future_event", "payload": { "x": [1, 2, 3] } }
                },
                {
                    "seq": 3,
                    "ts": 102,
                    "session_id": "s1",
                    "event": { "type": "hub_invalidated", "scope": "future_scope" }
                },
                {
                    "seq": 4,
                    "ts": 103,
                    "session_id": "s1",
                    "event": { "type": "text_delta", "text": "after" }
                }
            ],
            "queue": [],
            "pending_approvals": []
        });

        let reply: Reply = serde_json::from_value(payload)?;
        let Reply::SessionDetail { events, .. } = reply else {
            panic!("预期 SessionDetail");
        };
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            EventEnvelope {
                seq: 1,
                ts: 100,
                session_id: Some("s1".into()),
                event: Event::TextDelta {
                    text: "before".into()
                }
            }
        );
        assert_eq!(events[1].seq, 4);
        Ok(())
    }

    #[test]
    fn history_page_and_collab_turn_events_skip_unknown_event() -> Result<(), serde_json::Error> {
        let page: Reply = serde_json::from_value(json!({
            "type": "session_history_page",
            "has_more": true,
            "events": [
                { "seq": 10, "ts": 1, "session_id": "s1", "event": { "type": "future_evt" } },
                { "seq": 11, "ts": 2, "session_id": "s1", "event": { "type": "bg_tasks_changed" } }
            ]
        }))?;
        let Reply::SessionHistoryPage { events, has_more } = page else {
            panic!("预期 SessionHistoryPage");
        };
        assert!(has_more);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 11);

        let collab: Reply = serde_json::from_value(json!({
            "type": "collab_turn_events",
            "events": [
                { "seq": 20, "ts": 1, "session_id": "c1", "event": { "type": "future_evt_2" } }
            ]
        }))?;
        let Reply::CollabTurnEvents { events, has_more } = collab else {
            panic!("预期 CollabTurnEvents");
        };
        assert!(!has_more);
        assert!(events.is_empty());
        Ok(())
    }

    #[test]
    fn lossy_events_still_reject_corrupt_envelope_and_bad_known_event() {
        let bad_seq = json!({
            "type": "session_history_page",
            "has_more": false,
            "events": [
                { "seq": "oops", "ts": 1, "session_id": "s1", "event": { "type": "future_evt" } }
            ]
        });
        assert!(serde_json::from_value::<Reply>(bad_seq).is_err());

        let bad_known_event = json!({
            "type": "session_history_page",
            "has_more": false,
            "events": [
                { "seq": 1, "ts": 1, "session_id": "s1", "event": { "type": "text_delta", "text": 123 } }
            ]
        });
        assert!(serde_json::from_value::<Reply>(bad_known_event).is_err());
    }
}

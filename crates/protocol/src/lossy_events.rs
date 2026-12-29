//! 事件列表的向前兼容反序列化：跳过未知未来事件与枚举变体，避免单条新事件击穿整个会话详情。
//!
//! - 流式解析信封头（`seq` / `ts` / `session_id`），未知未来事件在 `type` 为首键时直接以 `IgnoredAny` 零分配跳过；
//! - 已知事件通过所有权移交（`OwnedRawDeserializer`）反序列化，避免借用 DOM 二次克隆字符串造成 2x 堆峰值；
//! - 仅在信封头合法且满足「未知事件类型」或「含枚举字段的已知事件报出标准 `serde` `unknown variant`」时跳过，
//!   防止静默吞掉已知事件的损坏字段。

use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::event::{Event, EventEnvelope};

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
    "bg_tasks_changed",
    "user_steered",
];

/// 内部包含枚举字段、可能因未来新增变体触发 `serde` `unknown variant` 的已知事件类型清单。
const ENUM_BEARING_EVENT_TYPES: &[&str] = &[
    "hub_invalidated",
    "session_updated",
    "collab_turn_updated",
    "turn_started",
    "stream_rollback",
    "approval_resolved",
    "question_resolved",
    "agent_switched",
    "context_updated",
    "turn_finished",
];

/// 严格识别 `serde::de::Error::unknown_variant` 生成的错误文案格式，避免子串误判吞掉损坏字段。
fn is_serde_unknown_variant_err(msg: &str) -> bool {
    msg.strip_prefix("unknown variant `")
        .and_then(|rest| rest.split_once('`'))
        .is_some_and(|(_, tail)| {
            tail.starts_with(", expected ") || tail == ", there are no variants"
        })
}

#[derive(Debug)]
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
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        RawSeed(self.0.saturating_sub(1)).deserialize(d)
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

/// 按值消费 `RawValue`：通过 `visit_string` 与 `StringDeserializer` 零拷贝移交堆内存，避免二次克隆。
struct OwnedRawDeserializer(RawValue);

impl<'de> Deserializer<'de> for OwnedRawDeserializer {
    type Error = ReplayError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            RawValue::Null => visitor.visit_unit(),
            RawValue::Bool(b) => visitor.visit_bool(b),
            RawValue::U64(n) => visitor.visit_u64(n),
            RawValue::I64(n) => visitor.visit_i64(n),
            RawValue::F64(n) => visitor.visit_f64(n),
            RawValue::String(s) => visitor.visit_string(s),
            RawValue::Seq(items) => visitor.visit_seq(OwnedSeqAccess(items.into_iter())),
            RawValue::Map(entries) => visitor.visit_map(OwnedMapAccess {
                iter: entries.into_iter(),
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
            RawValue::String(s) => visitor.visit_enum(de::value::StringDeserializer::new(s)),
            RawValue::Map(entries) => visitor.visit_enum(OwnedMapAccess {
                iter: entries.into_iter(),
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

struct OwnedSeqAccess(std::vec::IntoIter<RawValue>);

impl<'de> SeqAccess<'de> for OwnedSeqAccess {
    type Error = ReplayError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.0.next() {
            Some(item) => seed.deserialize(OwnedRawDeserializer(item)).map(Some),
            None => Ok(None),
        }
    }
}

struct OwnedMapAccess {
    iter: std::vec::IntoIter<(String, RawValue)>,
    value: Option<RawValue>,
}

impl<'de> MapAccess<'de> for OwnedMapAccess {
    type Error = ReplayError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some((key, val)) => {
                self.value = Some(val);
                seed.deserialize(de::value::StringDeserializer::new(key))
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
        seed.deserialize(OwnedRawDeserializer(val))
    }
}

impl<'de> de::EnumAccess<'de> for OwnedMapAccess {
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
        let variant = seed.deserialize(de::value::StringDeserializer::new(key))?;
        Ok((variant, self))
    }
}

impl<'de> de::VariantAccess<'de> for OwnedMapAccess {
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
        seed.deserialize(OwnedRawDeserializer(val))
    }

    fn tuple_variant<V>(self, _len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let Some(val) = self.value else {
            return Err(de::Error::custom("枚举载荷缺失"));
        };
        OwnedRawDeserializer(val).deserialize_seq(visitor)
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
        OwnedRawDeserializer(val).deserialize_map(visitor)
    }
}

enum EventParse {
    Parsed(Box<Event>),
    Skip,
}

struct IsTypeKeySeed;

impl<'de> DeserializeSeed<'de> for IsTypeKeySeed {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = bool;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("事件字段名")
            }
            fn visit_str<E>(self, v: &str) -> Result<bool, E> {
                Ok(v == "type")
            }
        }
        deserializer.deserialize_identifier(V)
    }
}

struct EventItemSeed;

impl<'de> DeserializeSeed<'de> for EventItemSeed {
    type Value = EventParse;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(EventItemVisitor)
    }
}

struct EventItemVisitor;

impl<'de> Visitor<'de> for EventItemVisitor {
    type Value = EventParse;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("事件对象")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut entries = Vec::new();
        let mut event_kind: Option<String> = None;
        let mut dup_or_bad_type = false;
        let mut first = true;

        while let Some(key) = map.next_key::<String>()? {
            if first && key == "type" {
                let raw_val = map.next_value_seed(RawSeed(MAX_RAW_DEPTH))?;
                if let RawValue::String(kind) = raw_val {
                    if !kind.is_empty() && !KNOWN_EVENT_TYPES.contains(&kind.as_str()) {
                        while let Some(is_type) = map.next_key_seed(IsTypeKeySeed)? {
                            if is_type {
                                return Err(de::Error::duplicate_field("type"));
                            }
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        return Ok(EventParse::Skip);
                    }
                    event_kind = Some(kind.clone());
                    entries.push((key, RawValue::String(kind)));
                } else {
                    dup_or_bad_type = true;
                    entries.push((key, raw_val));
                }
            } else {
                let val = map.next_value_seed(RawSeed(MAX_RAW_DEPTH))?;
                if key == "type" {
                    if event_kind.is_some() {
                        dup_or_bad_type = true;
                    } else if let RawValue::String(ref kind) = val {
                        event_kind = Some(kind.clone());
                    } else {
                        dup_or_bad_type = true;
                    }
                }
                entries.push((key, val));
            }
            first = false;
        }

        match Event::deserialize(OwnedRawDeserializer(RawValue::Map(entries))) {
            Ok(event) => Ok(EventParse::Parsed(Box::new(event))),
            Err(err) => {
                if !dup_or_bad_type && let Some(kind) = event_kind.as_deref() {
                    let is_unknown_event = !kind.is_empty() && !KNOWN_EVENT_TYPES.contains(&kind);
                    let is_enum_unknown_variant = ENUM_BEARING_EVENT_TYPES.contains(&kind)
                        && is_serde_unknown_variant_err(&err.0);
                    if is_unknown_event || is_enum_unknown_variant {
                        return Ok(EventParse::Skip);
                    }
                }
                Err(de::Error::custom(err.0))
            }
        }
    }
}

struct SafeU64Seed;

impl<'de> DeserializeSeed<'de> for SafeU64Seed {
    type Value = u64;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        crate::serde_util::deserialize_safe_u64(deserializer)
    }
}

struct EnvelopeItemSeed;

impl<'de> DeserializeSeed<'de> for EnvelopeItemSeed {
    type Value = Option<EventEnvelope>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(EnvelopeItemVisitor)
    }
}

struct EnvelopeItemVisitor;

impl<'de> Visitor<'de> for EnvelopeItemVisitor {
    type Value = Option<EventEnvelope>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("事件信封对象")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut seq: Option<u64> = None;
        let mut ts: Option<i64> = None;
        let mut session_id: Option<Option<String>> = None;
        let mut event: Option<EventParse> = None;

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "seq" => {
                    if seq.is_some() {
                        return Err(de::Error::duplicate_field("seq"));
                    }
                    seq = Some(map.next_value_seed(SafeU64Seed)?);
                }
                "ts" => {
                    if ts.is_some() {
                        return Err(de::Error::duplicate_field("ts"));
                    }
                    ts = Some(map.next_value()?);
                }
                "session_id" => {
                    if session_id.is_some() {
                        return Err(de::Error::duplicate_field("session_id"));
                    }
                    session_id = Some(map.next_value()?);
                }
                "event" => {
                    if event.is_some() {
                        return Err(de::Error::duplicate_field("event"));
                    }
                    event = Some(map.next_value_seed(EventItemSeed)?);
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        let seq = seq.ok_or_else(|| de::Error::missing_field("seq"))?;
        let ts = ts.ok_or_else(|| de::Error::missing_field("ts"))?;
        let session_id = session_id.ok_or_else(|| de::Error::missing_field("session_id"))?;
        let event = event.ok_or_else(|| de::Error::missing_field("event"))?;

        match event {
            EventParse::Parsed(event) => Ok(Some(EventEnvelope {
                seq,
                ts,
                session_id,
                event: *event,
            })),
            EventParse::Skip => Ok(None),
        }
    }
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
        while let Some(item) = seq.next_element_seed(EnvelopeItemSeed)? {
            if let Some(env) = item {
                events.push(env);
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
#[path = "lossy_events_tests.rs"]
mod tests;

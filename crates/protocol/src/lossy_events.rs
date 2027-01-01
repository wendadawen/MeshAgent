//! 事件列表的向前兼容反序列化：跳过未知未来事件与枚举变体，避免单条新事件击穿整个会话详情。
//!
//! - 信封头（`seq` / `ts` / `session_id` / `event`）采用零分配字段枚举流式解析；
//! - `type` 为首键且属于无枚举字段的常见已知事件时直接流式反序列化为 `Event`，零中间 DOM 缓冲；
//! - `type` 为首键且为未知未来事件时直接以 `IgnoredAny` 零分配跳过；
//! - 含枚举字段事件或 `type` 非首键时回落 `OwnedRawDeserializer` 移交所有权解析，并仅跳过合法未知事件或标准 `serde` `unknown variant`。

#[path = "lossy_events_raw.rs"]
mod raw;

use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use self::raw::{MAX_RAW_DEPTH, OwnedRawDeserializer, RawSeed, RawValue};
use crate::event::{Event, EventEnvelope};
use crate::model::{ApprovalRequest, ImageAttachment, QuestionRequest, QueuedMessage};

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
    "answer_pending",
    "turn_retried",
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

/// 快速路径防重复 `"type"` 哨兵：未再出现 `"type"` 时走 `Default` 零开销，重复出现时立即报 `duplicate_field("type")`。
#[derive(Default)]
struct NoDupType;

impl<'de> Deserialize<'de> for NoDupType {
    fn deserialize<D: Deserializer<'de>>(_deserializer: D) -> Result<Self, D::Error> {
        Err(de::Error::duplicate_field("type"))
    }
}

macro_rules! fast_body {
    ($name:ident { $($(#[$meta:meta])* $field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Deserialize)]
        struct $name {
            #[serde(default, rename = "type")]
            _dup_type: NoDupType,
            $($(#[$meta])* $field: $ty,)*
        }
    };
}

fast_body!(TextBody { text: String });
fast_body!(UserMessageBody {
    text: String,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    images: Vec<ImageAttachment>,
});
fast_body!(QueueUpdatedBody {
    queue: Vec<QueuedMessage>,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    held: bool,
});
fast_body!(ToolStartedBody {
    call_id: String,
    name: String,
    input_summary: String,
});
fast_body!(ToolFinishedBody {
    call_id: String,
    ok: bool,
    output_summary: String,
    #[serde(default)]
    input_summary: Option<String>,
});
fast_body!(ApprovalRequestedBody {
    request: ApprovalRequest
});
fast_body!(QuestionRequestedBody {
    request: QuestionRequest
});
fast_body!(AnswerPendingBody {
    question_id: String,
    pending: bool
});
fast_body!(TurnRetriedBody { turn_id: String });
fast_body!(RequestEscalatedBody { request_id: String });
fast_body!(EmptyBody {});
fast_body!(UserSteeredBody {
    turn_id: String,
    text: String,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    images: Vec<ImageAttachment>,
});

#[derive(Clone, Copy)]
enum FastEventKind {
    UserMessage,
    QueueUpdated,
    TextDelta,
    ThinkingDelta,
    ToolStarted,
    ToolFinished,
    ApprovalRequested,
    QuestionRequested,
    AnswerPending,
    TurnRetried,
    RequestEscalated,
    BgTasksChanged,
    UserSteered,
}

impl FastEventKind {
    fn deserialize_body<'de, A>(self, map: A) -> Result<Event, A::Error>
    where
        A: MapAccess<'de>,
    {
        let de = de::value::MapAccessDeserializer::new(map);
        match self {
            Self::UserMessage => {
                let body = UserMessageBody::deserialize(de)?;
                Ok(Event::UserMessage {
                    text: body.text,
                    images: body.images,
                })
            }
            Self::QueueUpdated => {
                let body = QueueUpdatedBody::deserialize(de)?;
                Ok(Event::QueueUpdated {
                    queue: body.queue,
                    held: body.held,
                })
            }
            Self::TextDelta => {
                let body = TextBody::deserialize(de)?;
                Ok(Event::TextDelta { text: body.text })
            }
            Self::ThinkingDelta => {
                let body = TextBody::deserialize(de)?;
                Ok(Event::ThinkingDelta { text: body.text })
            }
            Self::ToolStarted => {
                let body = ToolStartedBody::deserialize(de)?;
                Ok(Event::ToolStarted {
                    call_id: body.call_id,
                    name: body.name,
                    input_summary: body.input_summary,
                })
            }
            Self::ToolFinished => {
                let body = ToolFinishedBody::deserialize(de)?;
                Ok(Event::ToolFinished {
                    call_id: body.call_id,
                    ok: body.ok,
                    output_summary: body.output_summary,
                    input_summary: body.input_summary,
                })
            }
            Self::ApprovalRequested => {
                let body = ApprovalRequestedBody::deserialize(de)?;
                Ok(Event::ApprovalRequested {
                    request: body.request,
                })
            }
            Self::QuestionRequested => {
                let body = QuestionRequestedBody::deserialize(de)?;
                Ok(Event::QuestionRequested {
                    request: body.request,
                })
            }
            Self::AnswerPending => {
                let body = AnswerPendingBody::deserialize(de)?;
                Ok(Event::AnswerPending {
                    question_id: body.question_id,
                    pending: body.pending,
                })
            }
            Self::TurnRetried => {
                let body = TurnRetriedBody::deserialize(de)?;
                Ok(Event::TurnRetried {
                    turn_id: body.turn_id,
                })
            }
            Self::RequestEscalated => {
                let body = RequestEscalatedBody::deserialize(de)?;
                Ok(Event::RequestEscalated {
                    request_id: body.request_id,
                })
            }
            Self::BgTasksChanged => {
                let _ = EmptyBody::deserialize(de)?;
                Ok(Event::BgTasksChanged)
            }
            Self::UserSteered => {
                let body = UserSteeredBody::deserialize(de)?;
                Ok(Event::UserSteered {
                    turn_id: body.turn_id,
                    text: body.text,
                    images: body.images,
                })
            }
        }
    }
}

enum FirstKey {
    Type,
    Other(String),
}

struct FirstKeySeed;

impl<'de> DeserializeSeed<'de> for FirstKeySeed {
    type Value = FirstKey;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<FirstKey, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = FirstKey;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("事件字段名")
            }
            fn visit_str<E>(self, v: &str) -> Result<FirstKey, E> {
                if v == "type" {
                    Ok(FirstKey::Type)
                } else {
                    Ok(FirstKey::Other(v.to_owned()))
                }
            }
            fn visit_string<E>(self, v: String) -> Result<FirstKey, E> {
                if v == "type" {
                    Ok(FirstKey::Type)
                } else {
                    Ok(FirstKey::Other(v))
                }
            }
        }
        deserializer.deserialize_identifier(V)
    }
}

enum FirstTypeVal {
    Fast(FastEventKind),
    EnumBearing(&'static str),
    UnknownNonEmpty,
    Empty,
}

struct FirstTypeValSeed;

impl<'de> DeserializeSeed<'de> for FirstTypeValSeed {
    type Value = FirstTypeVal;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<FirstTypeVal, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = FirstTypeVal;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("事件类型字符串")
            }
            fn visit_str<E>(self, v: &str) -> Result<FirstTypeVal, E> {
                let kind = match v {
                    "user_message" => FirstTypeVal::Fast(FastEventKind::UserMessage),
                    "queue_updated" => FirstTypeVal::Fast(FastEventKind::QueueUpdated),
                    "text_delta" => FirstTypeVal::Fast(FastEventKind::TextDelta),
                    "thinking_delta" => FirstTypeVal::Fast(FastEventKind::ThinkingDelta),
                    "tool_started" => FirstTypeVal::Fast(FastEventKind::ToolStarted),
                    "tool_finished" => FirstTypeVal::Fast(FastEventKind::ToolFinished),
                    "approval_requested" => FirstTypeVal::Fast(FastEventKind::ApprovalRequested),
                    "question_requested" => FirstTypeVal::Fast(FastEventKind::QuestionRequested),
                    "answer_pending" => FirstTypeVal::Fast(FastEventKind::AnswerPending),
                    "turn_retried" => FirstTypeVal::Fast(FastEventKind::TurnRetried),
                    "request_escalated" => FirstTypeVal::Fast(FastEventKind::RequestEscalated),
                    "bg_tasks_changed" => FirstTypeVal::Fast(FastEventKind::BgTasksChanged),
                    "user_steered" => FirstTypeVal::Fast(FastEventKind::UserSteered),
                    "hub_invalidated" => FirstTypeVal::EnumBearing("hub_invalidated"),
                    "session_updated" => FirstTypeVal::EnumBearing("session_updated"),
                    "collab_turn_updated" => FirstTypeVal::EnumBearing("collab_turn_updated"),
                    "turn_started" => FirstTypeVal::EnumBearing("turn_started"),
                    "stream_rollback" => FirstTypeVal::EnumBearing("stream_rollback"),
                    "approval_resolved" => FirstTypeVal::EnumBearing("approval_resolved"),
                    "question_resolved" => FirstTypeVal::EnumBearing("question_resolved"),
                    "agent_switched" => FirstTypeVal::EnumBearing("agent_switched"),
                    "context_updated" => FirstTypeVal::EnumBearing("context_updated"),
                    "turn_finished" => FirstTypeVal::EnumBearing("turn_finished"),
                    "" => FirstTypeVal::Empty,
                    _ => FirstTypeVal::UnknownNonEmpty,
                };
                Ok(kind)
            }
        }
        deserializer.deserialize_str(V)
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
        let Some(first_key) = map.next_key_seed(FirstKeySeed)? else {
            return Err(de::Error::missing_field("type"));
        };

        let mut entries = Vec::new();
        let mut event_kind: Option<String> = None;
        let mut dup_or_bad_type = false;

        match first_key {
            FirstKey::Type => match map.next_value_seed(FirstTypeValSeed)? {
                FirstTypeVal::Fast(fast_kind) => {
                    let event = fast_kind.deserialize_body(map)?;
                    return Ok(EventParse::Parsed(Box::new(event)));
                }
                FirstTypeVal::UnknownNonEmpty => {
                    while let Some(is_type) = map.next_key_seed(IsTypeKeySeed)? {
                        if is_type {
                            return Err(de::Error::duplicate_field("type"));
                        }
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                    return Ok(EventParse::Skip);
                }
                FirstTypeVal::EnumBearing(tag) => {
                    event_kind = Some(tag.to_owned());
                    entries.push(("type".to_owned(), RawValue::String(tag.to_owned())));
                }
                FirstTypeVal::Empty => {
                    return Err(de::Error::unknown_variant("", KNOWN_EVENT_TYPES));
                }
            },
            FirstKey::Other(key) => {
                let val = map.next_value_seed(RawSeed(MAX_RAW_DEPTH))?;
                entries.push((key, val));
            }
        }

        while let Some(key) = map.next_key::<String>()? {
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

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum EnvelopeField {
    Seq,
    Ts,
    SessionId,
    Event,
    #[serde(other)]
    Ignore,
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

        while let Some(field) = map.next_key::<EnvelopeField>()? {
            match field {
                EnvelopeField::Seq => {
                    if seq.is_some() {
                        return Err(de::Error::duplicate_field("seq"));
                    }
                    seq = Some(map.next_value_seed(SafeU64Seed)?);
                }
                EnvelopeField::Ts => {
                    if ts.is_some() {
                        return Err(de::Error::duplicate_field("ts"));
                    }
                    ts = Some(map.next_value()?);
                }
                EnvelopeField::SessionId => {
                    if session_id.is_some() {
                        return Err(de::Error::duplicate_field("session_id"));
                    }
                    session_id = Some(map.next_value()?);
                }
                EnvelopeField::Event => {
                    if event.is_some() {
                        return Err(de::Error::duplicate_field("event"));
                    }
                    event = Some(map.next_value_seed(EventItemSeed)?);
                }
                EnvelopeField::Ignore => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        let seq = seq.ok_or_else(|| de::Error::missing_field("seq"))?;
        let ts = ts.ok_or_else(|| de::Error::missing_field("ts"))?;
        let session_id = session_id.unwrap_or(None);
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

//! `Event` 手动 `fmt::Debug` 实现。

use std::fmt;

use super::Event;

macro_rules! fmt_event_struct {
    ($f:expr, $name:literal $(, $field:ident)* $(,)?) => {{
        let mut s = $f.debug_struct($name);
        $(s.field(stringify!($field), $field);)*
        s.finish()
    }};
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HubInvalidated { scope } => fmt_event_struct!(f, "HubInvalidated", scope),
            Self::SessionUpdated { session } => fmt_event_struct!(f, "SessionUpdated", session),
            Self::CollabTurnUpdated { turn } => fmt_event_struct!(f, "CollabTurnUpdated", turn),
            Self::UserMessage { text, images } => fmt_event_struct!(f, "UserMessage", text, images),
            Self::QueueUpdated { queue, held } => fmt_event_struct!(f, "QueueUpdated", queue, held),
            Self::TurnStarted { turn_id, kind } => {
                fmt_event_struct!(f, "TurnStarted", turn_id, kind)
            }
            Self::TextDelta { text } => fmt_event_struct!(f, "TextDelta", text),
            Self::ThinkingDelta { text } => fmt_event_struct!(f, "ThinkingDelta", text),
            Self::StreamRollback { channel, chars } => {
                fmt_event_struct!(f, "StreamRollback", channel, chars)
            }
            Self::ToolStarted {
                call_id,
                name,
                input_summary,
            } => fmt_event_struct!(f, "ToolStarted", call_id, name, input_summary),
            Self::ToolFinished {
                call_id,
                ok,
                output_summary,
                input_summary,
            } => fmt_event_struct!(
                f,
                "ToolFinished",
                call_id,
                ok,
                output_summary,
                input_summary
            ),
            Self::ApprovalRequested { request } => {
                fmt_event_struct!(f, "ApprovalRequested", request)
            }
            Self::ApprovalResolved {
                approval_id,
                decision,
            } => fmt_event_struct!(f, "ApprovalResolved", approval_id, decision),
            Self::QuestionRequested { request } => {
                fmt_event_struct!(f, "QuestionRequested", request)
            }
            Self::QuestionResolved {
                question_id,
                answer,
                resolved_by,
            } => fmt_event_struct!(f, "QuestionResolved", question_id, answer, resolved_by),
            Self::RequestEscalated { request_id } => {
                fmt_event_struct!(f, "RequestEscalated", request_id)
            }
            Self::AgentSwitched {
                to_provider,
                to_model,
                resumed,
            } => fmt_event_struct!(f, "AgentSwitched", to_provider, to_model, resumed),
            Self::ContextUpdated {
                used,
                limit,
                measured,
                reset,
            } => fmt_event_struct!(f, "ContextUpdated", used, limit, measured, reset),
            Self::TurnFinished {
                turn_id,
                ok,
                interrupted,
                error,
                duration_ms,
                wait_ms,
                model,
                provider,
                usage,
                suppress_notify,
                git_base_sha,
                git_head_sha,
            } => fmt_event_struct!(
                f,
                "TurnFinished",
                turn_id,
                ok,
                interrupted,
                error,
                duration_ms,
                wait_ms,
                model,
                provider,
                usage,
                suppress_notify,
                git_base_sha,
                git_head_sha
            ),
            Self::BgTasksChanged => f.write_str("BgTasksChanged"),
            Self::UserSteered {
                turn_id,
                text,
                images,
            } => fmt_event_struct!(f, "UserSteered", turn_id, text, images),
        }
    }
}

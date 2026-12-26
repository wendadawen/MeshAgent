//! `Event` 手动脱敏 `fmt::Debug` 实现，避免网页事件 URL 中的凭据、查询参数与片段令牌随日志泄露。

use std::fmt;

use super::Event;
use crate::redact::redact_url_for_debug;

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
            Self::WebScreencastFrame {
                tab_id,
                target_url,
                title,
                image_base64,
                width,
                height,
                frame_id,
            } => {
                let target_url = redact_url_for_debug(target_url);
                let target_url = &target_url;
                fmt_event_struct!(
                    f,
                    "WebScreencastFrame",
                    tab_id,
                    target_url,
                    title,
                    image_base64,
                    width,
                    height,
                    frame_id
                )
            }
            Self::WebAgentPointer {
                tab_id,
                target_id,
                x,
                y,
                action,
            } => fmt_event_struct!(f, "WebAgentPointer", tab_id, target_id, x, y, action),
            Self::WebDialogOpening {
                tab_id,
                dialog_type,
                message,
                default_prompt,
                url,
            } => {
                let url = redact_url_for_debug(url);
                let url = &url;
                fmt_event_struct!(
                    f,
                    "WebDialogOpening",
                    tab_id,
                    dialog_type,
                    message,
                    default_prompt,
                    url
                )
            }
            Self::WebSelectMenu {
                tab_id,
                selector_id,
                x,
                y,
                multiple,
                options,
            } => fmt_event_struct!(
                f,
                "WebSelectMenu",
                tab_id,
                selector_id,
                x,
                y,
                multiple,
                options
            ),
            Self::WebFileChooser {
                tab_id,
                backend_node_id,
                mode,
                accept,
            } => fmt_event_struct!(f, "WebFileChooser", tab_id, backend_node_id, mode, accept),
            Self::WebPreviewFailed { tab_id, detail } => {
                fmt_event_struct!(f, "WebPreviewFailed", tab_id, detail)
            }
            Self::WebTargetsChanged {
                owner_id,
                active_target_id,
            } => fmt_event_struct!(f, "WebTargetsChanged", owner_id, active_target_id),
            Self::BgTasksChanged => f.write_str("BgTasksChanged"),
            Self::UserSteered {
                turn_id,
                text,
                images,
            } => fmt_event_struct!(f, "UserSteered", turn_id, text, images),
        }
    }
}

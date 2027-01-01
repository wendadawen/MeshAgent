//! 会话写指令入参校验：标题边界、图片附件安全校验与子会话派工模型授权门禁。

use mesh_protocol::{ErrorCode, ErrorPayload, ProviderKind, Session};

use crate::gateway::AppState;

#[cfg(test)]
pub(in crate::gateway::router) use crate::sessions::MAX_MESSAGE_IMAGES_BASE64_BYTES;
pub(in crate::gateway::router) use crate::sessions::MAX_MESSAGE_TEXT_BYTES;
use crate::sessions::MAX_SESSION_TITLE_CHARS;
const MAX_SESSION_TITLE_RAW_BYTES: usize = MAX_SESSION_TITLE_CHARS * 4 + 64;

pub(super) fn validate_session_title(title: &str) -> Result<(), ErrorPayload> {
    // 先限制原始字节长度，防止超大空白填充触发全量 trim 扫描。
    if title.len() > MAX_SESSION_TITLE_RAW_BYTES {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("会话标题不能超过 {MAX_SESSION_TITLE_CHARS} 个字符"),
        ));
    }
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "会话标题不能为空",
        ));
    }
    if crate::gateway::auth::has_forbidden_name_char(title) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "会话标题不能包含控制字符、零宽字符或双向文本控制符",
        ));
    }
    if trimmed.chars().count() > MAX_SESSION_TITLE_CHARS {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("会话标题不能超过 {MAX_SESSION_TITLE_CHARS} 个字符"),
        ));
    }
    Ok(())
}

/// 校验子会话切换厂商或模型请求是否处于 `delegated_models` 授权范围内。
pub(super) async fn validate_child_delegated_model(
    state: &AppState,
    session: &Session,
    provider: ProviderKind,
    requested_model: Option<&str>,
) -> Result<(), ErrorPayload> {
    if session.parent_id.is_none() {
        return Ok(());
    }
    if session.archived {
        return Err(ErrorCode::SessionArchived.into());
    }
    let allowed = state.sessions.delegated_models().await?;
    let Some(models) = allowed.get(&provider) else {
        return Err(ErrorPayload::new(
            ErrorCode::Forbidden,
            "子会话仅允许切换到已授权的派工厂商",
        ));
    };
    let target = requested_model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or_else(|| {
            session
                .agent_models
                .get(&provider)
                .map(|p| p.model.as_str())
        })
        .or_else(|| (session.provider == provider).then_some(session.model.as_str()));
    let Some(model_id) = target else {
        return Err(ErrorPayload::new(
            ErrorCode::Forbidden,
            "子会话切换厂商必须显式指定已授权的派工模型",
        ));
    };
    if !models.iter().any(|info| info.id == model_id) {
        return Err(ErrorPayload::new(
            ErrorCode::Forbidden,
            format!("模型 {model_id} 未在派工授权列表中"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::validate_message_images;
    use mesh_protocol::ImageAttachment;

    #[test]
    fn title_raw_length_and_image_forbidden_chars_are_rejected() {
        let padded = format!("{}ok{}", " ".repeat(MAX_SESSION_TITLE_RAW_BYTES), " ");
        assert_eq!(
            validate_session_title(&padded).err().map(|e| e.code),
            Some(ErrorCode::InvalidInput)
        );
        assert!(validate_session_title(" 正常标题 ").is_ok());

        for bad_name in [
            "a\u{200B}b.png".to_owned(),
            "a\u{202E}b.png".to_owned(),
            "a\u{00AD}b.png".to_owned(),
            format!("{}a.png", " ".repeat(1200)),
        ] {
            let mut images = vec![ImageAttachment {
                name: bad_name.clone(),
                mime_type: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
            }];
            assert_eq!(
                validate_message_images(&mut images)
                    .err()
                    .map(|e| ErrorPayload::from(e).code),
                Some(ErrorCode::InvalidInput),
                "必须拦截非法图片名: {bad_name:?}"
            );
        }

        let mut padded_mime = vec![ImageAttachment {
            name: "a.png".into(),
            mime_type: format!("{}image/png", " ".repeat(65)),
            data_base64: "iVBORw0KGgo=".into(),
        }];
        assert_eq!(
            validate_message_images(&mut padded_mime)
                .err()
                .map(|e| ErrorPayload::from(e).code),
            Some(ErrorCode::InvalidInput)
        );
        let mut padded_b64 = vec![ImageAttachment {
            name: "a.png".into(),
            mime_type: "image/png".into(),
            data_base64: format!("{}AAAA", " ".repeat(MAX_MESSAGE_IMAGES_BASE64_BYTES + 64)),
        }];
        assert_eq!(
            validate_message_images(&mut padded_b64)
                .err()
                .map(|e| ErrorPayload::from(e).code),
            Some(ErrorCode::InvalidInput)
        );
    }
}

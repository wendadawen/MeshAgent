//! 会话写指令入参校验：标题边界、图片附件安全校验与子会话派工模型授权门禁。

use base64::Engine as _;
use mesh_protocol::{ErrorCode, ErrorPayload, ImageAttachment, ProviderKind, Session};

use crate::gateway::AppState;

/// 入站单条消息正文、排队总字节、图片数量与 Base64 总上限。
/// 与 `frame_fit::FRAME_BUDGET`（32 MiB - 64 KiB）保持严格余量，确保 JSON 转义与历史分页可完整出站。
pub(in crate::gateway::router) const MAX_MESSAGE_TEXT_BYTES: usize = 512 * 1024;
pub(in crate::gateway::router) const MAX_QUEUE_TOTAL_BYTES: usize = 4 * 1024 * 1024;
pub(in crate::gateway::router) const MAX_MESSAGE_IMAGES_BASE64_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_IMAGES_PER_MESSAGE: usize = 16;

use crate::sessions::MAX_SESSION_TITLE_CHARS;
const MAX_IMAGE_NAME_CHARS: usize = 255;
const ALLOWED_IMAGE_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/gif",
    "image/webp",
];

pub(super) fn validate_session_title(title: &str) -> Result<(), ErrorPayload> {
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

pub(super) fn validate_and_normalize_images(
    images: &mut [ImageAttachment],
) -> Result<(), ErrorPayload> {
    if images.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("单条消息最多附加 {MAX_IMAGES_PER_MESSAGE} 张图片"),
        ));
    }
    let mut total_b64 = 0usize;
    for img in images {
        let mime = img.mime_type.trim().to_ascii_lowercase();
        if mime.bytes().any(|b| b < 0x20 || b == 0x7f)
            || !ALLOWED_IMAGE_MIMES.contains(&mime.as_str())
        {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "不支持的图片 MIME 类型",
            ));
        }
        img.mime_type = mime;

        let name = img.name.trim();
        if name.chars().count() > MAX_IMAGE_NAME_CHARS
            || name.contains('/')
            || name.contains('\\')
            || name == "."
            || name == ".."
            || name.contains("..")
            || name.chars().any(|c| {
                c.is_control()
                    || matches!(
                        c,
                        '\u{061C}'
                            | '\u{200E}'
                            | '\u{200F}'
                            | '\u{202A}'..='\u{202E}'
                            | '\u{2066}'..='\u{2069}'
                    )
            })
        {
            return Err(ErrorPayload::new(ErrorCode::InvalidInput, "图片文件名无效"));
        }
        img.name = name.to_owned();

        let b64 = img.data_base64.trim();
        if b64.is_empty() {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "图片内容不能为空",
            ));
        }
        total_b64 = total_b64.saturating_add(b64.len());
        if total_b64 > MAX_MESSAGE_IMAGES_BASE64_BYTES {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "图片附件总大小超过单条消息传输上限",
            ));
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|_| ErrorPayload::new(ErrorCode::InvalidInput, "图片 Base64 编码无效"))?;
        if decoded.is_empty() {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "图片内容不能为空",
            ));
        }
        img.data_base64 = b64.to_owned();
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

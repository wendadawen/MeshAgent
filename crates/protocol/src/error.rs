//! 统一错误码与结构化错误载荷。
//!
//! 本模块是错误码与用户可见短文案的唯一真源；`ErrorCode::user_message` 供连接层直接复用，
//! 并自动导出至 `clients/ui/src/protocol/generated/errorMessages.ts` 供前端使用。

use std::fmt;

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

/// 稳定错误码。新增错误码须同步补齐 `ErrorCode::ALL` 与 `ErrorCode::user_message`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Link 凭证无效或已被撤销。
    Unauthorized,
    /// 当前操作被 Hub 拒绝。
    Forbidden,
    /// Hub 与 Link 的协议版本不一致。
    ProtocolMismatch,
    /// Hub 不认识该指令（Hub 版本较旧）。
    Unsupported,
    /// 配对码格式错误、不属于该 Hub 或已被使用。
    PairingCodeInvalid,
    /// 配对码已过期。
    PairingCodeExpired,
    /// 待使用的配对码过多。
    PairingCodeLimit,
    /// 会话、审批、提问或 Link 不存在。
    NotFound,
    /// 会话已归档。
    SessionArchived,
    /// 会话正在执行，暂不能进行该操作。
    SessionBusy,
    /// 请求过于频繁或在途并发过多，请稍后重试。
    RateLimited,
    /// 会话当前没有正在执行的轮次。
    SessionIdle,
    /// 目录或文件不存在。
    PathNotFound,
    /// Agent 驱动或 CLI 不可用、启动失败。
    ProviderUnavailable,
    /// 本轮执行失败（CLI 报告的原因见 detail）。
    TurnFailed,
    /// Agent 到模型 API 的连接中断。
    AgentConnection,
    /// Agent 进程在本轮中意外退出。
    AgentExited,
    /// 参数不合法（正常界面操作不会触发）。
    InvalidInput,
    /// Hub 数据读写失败。
    Storage,
    /// Hub 工作区操作失败。
    Workspace,
    /// 工作区文件不符合只读预览授权范围。
    FileAccessDenied,
    /// 宿主机网页实况连接失败。
    BrowserConnection,
    /// 本 Link 没有保存该 Hub（连接层）。
    HubNotFound,
    /// Hub 未连接（连接层）。
    Disconnected,
    /// 请求或握手超时（连接层）。
    Timeout,
    /// 网络连接失败或收到无法识别的数据（连接层）。
    Transport,
    /// Hub 公钥指纹与配对记录不匹配（可能重装或遭遇中间人攻击，需重新配对）。
    HubKeyMismatch,
    /// 本 Link 的 Hub 列表读写失败（原生壳）。
    HubStore,
    /// 同机 Hub 启动失败（原生壳）。
    LocalHubStartFailed,
    /// 本端不认识的错误码（来自更新版本的对端）。
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    /// 全部稳定错误码清单（用于生成前端文案表与完备性单测）。
    pub const ALL: &'static [ErrorCode] = &[
        Self::Unauthorized,
        Self::Forbidden,
        Self::ProtocolMismatch,
        Self::Unsupported,
        Self::PairingCodeInvalid,
        Self::PairingCodeExpired,
        Self::PairingCodeLimit,
        Self::NotFound,
        Self::SessionArchived,
        Self::SessionBusy,
        Self::RateLimited,
        Self::SessionIdle,
        Self::PathNotFound,
        Self::ProviderUnavailable,
        Self::TurnFailed,
        Self::AgentConnection,
        Self::AgentExited,
        Self::InvalidInput,
        Self::Storage,
        Self::Workspace,
        Self::FileAccessDenied,
        Self::BrowserConnection,
        Self::HubNotFound,
        Self::Disconnected,
        Self::Timeout,
        Self::Transport,
        Self::HubKeyMismatch,
        Self::HubStore,
        Self::LocalHubStartFailed,
        Self::Unknown,
    ];

    /// 面向用户的稳定中文提示文案（全端唯一真源）。
    pub const fn user_message(self) -> &'static str {
        match self {
            Self::Unauthorized => "本 Link 的凭证已失效，请重新配对",
            Self::Forbidden => "本 Link 没有权限执行此操作",
            Self::ProtocolMismatch => "Hub 与本 Link 版本不一致，请把两端更新到同一版本",
            Self::Unsupported => "当前 Hub 版本不支持该操作，请更新 Hub",
            Self::PairingCodeInvalid => "配对码无效或已被使用",
            Self::PairingCodeExpired => "配对码已过期，请重新生成",
            Self::PairingCodeLimit => "待使用的配对码太多，请稍后再生成",
            Self::NotFound => "内容不存在或已被删除",
            Self::SessionArchived => "会话已归档",
            Self::SessionBusy => "会话正在生成，请稍后再试",
            Self::RateLimited => "请求过于频繁，请稍后重试",
            Self::SessionIdle => "当前没有正在生成的回答",
            Self::PathNotFound => "目录或文件不存在",
            Self::ProviderUnavailable => "Agent 暂时不可用",
            Self::TurnFailed => "本轮执行失败",
            Self::AgentConnection => "Agent 的 API 连接中断",
            Self::AgentExited => "Agent 进程意外退出",
            Self::InvalidInput => "输入内容无效",
            Self::Storage => "Hub 数据读写失败",
            Self::Workspace => "Hub 工作区操作失败",
            Self::FileAccessDenied => "文件预览受限",
            Self::BrowserConnection => "网页连接失败",
            Self::HubNotFound => "本 Link 没有保存该 Hub",
            Self::Disconnected => "Hub 未连接",
            Self::Timeout => "请求超时",
            Self::Transport => "无法连接 Hub",
            Self::HubKeyMismatch => "Hub 公钥指纹与配对记录不匹配，请确认安全后重新配对",
            Self::HubStore => "Hub 列表读写失败",
            Self::LocalHubStartFailed => "Hub 启动失败",
            Self::Unknown => "操作失败",
        }
    }
}

/// 统一结构化错误载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ErrorPayload {
    pub code: ErrorCode,
    /// 原始技术说明（CLI 输出、IO 错误等），仅供展开排查；错误码已能说清时为空。
    pub detail: String,
}

impl ErrorPayload {
    pub fn new(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl From<ErrorCode> for ErrorPayload {
    fn from(code: ErrorCode) -> Self {
        Self::new(code, "")
    }
}

impl fmt::Display for ErrorPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.detail.is_empty() {
            write!(f, "{:?}", self.code)
        } else {
            write!(f, "{:?}: {}", self.code, self.detail)
        }
    }
}

impl std::error::Error for ErrorPayload {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_code_falls_back() {
        let payload: ErrorPayload =
            serde_json::from_str(r#"{"code":"brand_new_code","detail":"x"}"#).expect("反序列化");
        assert_eq!(payload.code, ErrorCode::Unknown);
        assert_eq!(payload.detail, "x");
    }

    #[test]
    fn code_is_snake_case_on_wire() {
        let json = serde_json::to_string(&ErrorPayload::from(ErrorCode::PairingCodeExpired))
            .expect("序列化");
        assert_eq!(json, r#"{"code":"pairing_code_expired","detail":""}"#);
    }

    #[test]
    fn all_codes_are_unique_and_have_non_empty_messages() {
        let mut seen = std::collections::HashSet::new();
        for &code in ErrorCode::ALL {
            assert!(seen.insert(code), "ErrorCode::ALL 存在重复项: {code:?}");
            assert!(!code.user_message().trim().is_empty());
        }
        assert_eq!(ErrorCode::ALL.len(), 30);
    }
}

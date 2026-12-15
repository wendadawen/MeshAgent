//! 统一错误码与结构化错误载荷。
//!
//! Hub、连接层与原生壳只返回错误码，界面文案全部由前端按错误码编写。

use std::fmt;

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

/// 稳定错误码。新增错误码须同步补齐前端文案表。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
}

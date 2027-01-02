//! 客户端统一更新核心引擎（桌面端与移动端共用）。
//!
//! 默认提供跨端共用的更新源路由、探测状态机、状态容器与配置持久化；
//! 按特性分别启用桌面端安装防循环记录（`desktop`）与 Android 清单验签/安全下载（`android`）。

#[cfg(feature = "android")]
mod android;
#[cfg(feature = "desktop")]
mod desktop;
#[cfg(feature = "http")]
mod download;
#[cfg(feature = "http")]
mod download_part;
#[cfg(feature = "http")]
mod download_race;
#[cfg(feature = "http")]
mod http;
#[cfg(feature = "desktop")]
mod install_record;
mod mirror;
mod state;
#[cfg(feature = "http")]
mod ui_bundle;
mod ui_store;
#[cfg(feature = "http")]
mod ui_tar;
mod util;
#[cfg(feature = "http")]
mod verify;

use serde::{Deserialize, Serialize};

#[cfg(feature = "android")]
pub use android::{
    VerifiedAndroidRelease, check_android_update, cleanup_stale_apks, download_verified_apk,
    verify_cached_apk,
};
#[cfg(feature = "desktop")]
pub use desktop::{
    VerifiedDesktopRelease, check_desktop_update, current_desktop_platform,
    download_verified_desktop_archive, verify_cached_desktop_archive,
};
#[cfg(feature = "desktop")]
pub use install_record::{
    INSTALL_GRACE_MS, InstallRecord, InstallRecordOutcome, MAX_AUTO_INSTALL_ATTEMPTS,
    evaluate_install_record_in_dir, format_suppressed_message, is_version_suppressed,
    load_install_record_in_dir, now_unix_ms, restore_install_record_in_dir,
};
pub use mirror::{
    MirrorMode, ProbeOutcome, UpdaterConfig, apply_mirror_prefix, build_check_attempts,
    build_download_attempts, is_allowed_endpoint_download, probe_check_attempts, system_proxy_url,
};
pub use state::{UpdaterCore, apply_config_in_dir, load_config_in_dir};
#[cfg(feature = "http")]
pub use ui_bundle::{
    UiCheckRequest, UiPlatform, VerifiedUiRelease, check_native_then_ui, check_ui_update,
    download_verified_ui_bundle, install_ui_bundle_from_archive, merge_ui_check_outcome,
    verify_cached_ui_bundle,
};
pub use ui_store::{
    ActiveUiRecord, MAX_UNCONFIRMED_UI_BOOTS, ResolvedUiBundle, UI_BUNDLES_DIR,
    cleanup_stale_ui_bundles, clear_active_ui_bundle, confirm_active_ui_bundle,
    load_active_ui_bundle, serve_ui_bundle_file, serve_ui_bundle_file_in_canon_root,
};
#[cfg(feature = "http")]
pub use util::is_newer_version;
pub use util::{download_progress_pct, is_same_version};

/// 跨端统一的更新包缓存子目录名（桌面端与移动端共用，避免目录名漂移）。
pub const UPDATES_CACHE_DIR: &str = "updates";

/// 官方 Release 更新签名公钥（桌面端与移动端单一真源）。
pub const EMBEDDED_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEVCNTAyRkM3MTNEQjk4MjQKUldRa21Oc1R4eTlRNjB0WDFkbWFnL1VxL2JrUnhSQitiWGdHNytKQzY5bkRHcU8rR3cweFVWR2UK";

/// 默认 GitHub 仓库路径（构建期可通过 `MESHAGENT_GITHUB_REPO` 覆盖，供 fork 自行发版）。
pub fn github_repo() -> &'static str {
    option_env!("MESHAGENT_GITHUB_REPO").unwrap_or("wendadawen/MeshAgent")
}

/// 桌面端默认更新清单地址（与 `github_repo()` 共享单一真源，避免双端仓库配置漂移）。
#[cfg(feature = "desktop")]
pub fn desktop_default_endpoint() -> Result<url::Url, String> {
    url::Url::parse(&format!(
        "https://github.com/{}/releases/latest/download/latest.json",
        github_repo()
    ))
    .map_err(|err| format!("构造默认更新清单地址失败: {err}"))
}

/// 更新包类型：完整原生包（重启/重装宿主）或共享前端界面热更包（免重启/免装 APK）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateKind {
    Native,
    Ui,
}

/// 更新失败原因。前端据此决定提示与重试方式，不解析错误文案。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateErrorReason {
    Check,
    Download,
    Install,
    /// 上次安装后仍在运行旧版本。
    NotApplied,
}

/// 失败时要装的那个版本。
#[derive(Debug, Clone, Serialize)]
pub struct UpdateTarget {
    pub version: String,
    #[serde(rename = "protocolVersion", skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u16>,
    #[serde(rename = "updateKind")]
    pub update_kind: UpdateKind,
}

/// 推给前端的更新状态快照（桌面端与移动端共享同一契约）。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateStateDto {
    Idle {
        current: String,
    },
    Checking {
        current: String,
    },
    UpToDate {
        current: String,
    },
    Available {
        current: String,
        version: String,
        notes: Option<String>,
        #[serde(rename = "protocolVersion", skip_serializing_if = "Option::is_none")]
        protocol_version: Option<u16>,
        #[serde(rename = "updateKind", skip_serializing_if = "Option::is_none")]
        update_kind: Option<UpdateKind>,
    },
    Downloading {
        current: String,
        version: String,
        percent: u64,
        #[serde(rename = "updateKind", skip_serializing_if = "Option::is_none")]
        update_kind: Option<UpdateKind>,
    },
    Ready {
        current: String,
        version: String,
        notes: Option<String>,
        #[serde(rename = "protocolVersion", skip_serializing_if = "Option::is_none")]
        protocol_version: Option<u16>,
        #[serde(rename = "updateKind", skip_serializing_if = "Option::is_none")]
        update_kind: Option<UpdateKind>,
    },
    WaitingIdle {
        current: String,
        version: String,
        #[serde(rename = "activeWork")]
        active_work: usize,
    },
    Installing {
        current: String,
        version: String,
        #[serde(rename = "updateKind", skip_serializing_if = "Option::is_none")]
        update_kind: Option<UpdateKind>,
    },
    Error {
        current: String,
        message: String,
        reason: UpdateErrorReason,
        /// 检查阶段失败时没有目标版本。
        #[serde(flatten)]
        target: Option<UpdateTarget>,
    },
}

/// 前端修改更新配置时的入参。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetUpdateConfigInput {
    pub mode: MirrorMode,
    pub custom_url: String,
    pub auto_check: bool,
}

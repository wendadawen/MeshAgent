//! 客户端统一更新核心引擎（桌面端与移动端共用）。
//!
//! 统一维护内置国内加速镜像、配置持久化、minisign 公钥验签、semver 比较与 Android APK 安全下载，
//! 彻底消除双端更新路由漂移与 Kotlin 手搓校验。

#[cfg(feature = "android")]
mod android;
mod install_record;
mod mirror;
mod state;
mod util;
#[cfg(feature = "android")]
mod verify;

use serde::{Deserialize, Serialize};

#[cfg(feature = "android")]
pub use android::{
    VerifiedAndroidRelease, check_android_update, cleanup_stale_apks, download_verified_apk,
};
pub use install_record::{
    INSTALL_GRACE_MS, InstallRecord, InstallRecordOutcome, MAX_AUTO_INSTALL_ATTEMPTS,
    clear_install_record_in_dir, evaluate_install_record_in_dir, format_suppressed_message,
    is_version_suppressed, load_install_record_in_dir, now_unix_ms, record_install_attempt_in_dir,
    restore_install_record_in_dir,
};
pub use mirror::{
    MirrorMode, UpdaterConfig, UpdaterConfigDto, apply_mirror_prefix, build_check_attempts,
    build_download_attempts, github_repo_from_endpoint, is_allowed_endpoint_download,
    is_allowed_release_asset, load_config, normalize_mirror_prefix, save_config,
    should_probe_next_after_non_newer, system_proxy_url,
};
pub use state::{
    ConfigError, UpdateBridgeEvent, UpdaterCore, apply_config_in_dir, load_config_in_dir,
    read_config_dto,
};
pub use util::{download_progress_pct, is_same_version};

/// 跨端统一的更新包缓存子目录名（桌面端与移动端共用，避免目录名漂移）。
pub const UPDATES_CACHE_DIR: &str = "updates";

/// 官方 Release 更新签名公钥（桌面端与移动端单一真源，与 `clients/desktop/src-tauri/tauri.conf.json` 保持完全一致）。
pub const EMBEDDED_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEVCNTAyRkM3MTNEQjk4MjQKUldRa21Oc1R4eTlRNjB0WDFkbWFnL1VxL2JrUnhSQitiWGdHNytKQzY5bkRHcU8rR3cweFVWR2UK";

/// 默认 GitHub 仓库路径（构建期可通过 `MESHAGENT_GITHUB_REPO` 覆盖，供 fork 自行发版）。
pub fn github_repo() -> &'static str {
    option_env!("MESHAGENT_GITHUB_REPO").unwrap_or("wendadawen/MeshAgent")
}

/// 桌面端默认更新清单地址（与 `github_repo()` 共享单一真源，避免双端仓库配置漂移）。
pub fn desktop_default_endpoint() -> Result<url::Url, String> {
    url::Url::parse(&format!(
        "https://github.com/{}/releases/latest/download/latest.json",
        github_repo()
    ))
    .map_err(|err| format!("构造默认更新清单地址失败: {err}"))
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
    },
    Downloading {
        current: String,
        version: String,
        percent: u64,
    },
    Ready {
        current: String,
        version: String,
        notes: Option<String>,
    },
    Installing {
        current: String,
        version: String,
    },
    Error {
        current: String,
        message: String,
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

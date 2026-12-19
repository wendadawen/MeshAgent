//! 回环 CDP 代理的方法白名单/黑名单、请求 ID 规范与下载目录隔离策略。

use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::workspace::private_fs::ensure_real_dir;

/// 在浏览器级与页面级连接均永久禁止的危险/越权 CDP 方法。
const FORBIDDEN_METHODS: &[&str] = &[
    "Target.exposeDevToolsProtocol",
    "Target.sendMessageToTarget",
    "Target.attachToBrowserTarget",
    "Target.createBrowserContext",
    "Target.disposeBrowserContext",
    "Page.setDownloadBehavior",
    "Network.getAllCookies",
    "Network.getCookies",
    "Network.setCookie",
    "Network.setCookies",
    "Network.deleteCookies",
    "Network.clearBrowserCookies",
    "Network.clearBrowserCache",
    "Browser.close",
    "Browser.crash",
    "Browser.crashGpuProcess",
    "Browser.grantPermissions",
    "Browser.setPermission",
    "Browser.getWindowForTarget",
    "Browser.setWindowBounds",
];

/// `BrowserGlobal` 域默认拒绝白名单：仅放行 `@playwright/mcp` 必需且受代理约束的方法。
const BROWSER_GLOBAL_METHODS: &[&str] = &[
    "Browser.getVersion",
    "Browser.setDownloadBehavior",
    "Target.setAutoAttach",
    "Target.setDiscoverTargets",
    "Target.getTargets",
    "Target.createTarget",
];

/// 浏览器级 WS 上需要携带目标标识并核验归属的 `Target.*` 白名单。
const TARGET_SCOPED_METHODS: &[&str] = &[
    "Target.attachToTarget",
    "Target.detachFromTarget",
    "Target.closeTarget",
    "Target.activateTarget",
    "Target.getTargetInfo",
];

pub(super) fn is_globally_forbidden_method(method: &str) -> bool {
    method.starts_with("Storage.") || FORBIDDEN_METHODS.contains(&method)
}

pub(super) fn is_browser_global_allowed_method(method: &str) -> bool {
    BROWSER_GLOBAL_METHODS.contains(&method)
}

pub(super) fn is_target_scoped_method(method: &str) -> bool {
    TARGET_SCOPED_METHODS.contains(&method)
}

/// 已在代理层按 `owner_id` 隔离的 `BrowserGlobal` 方法：他会话人机锁不应误杀本会话正常握手与开页。
pub(super) fn is_owner_isolated_browser_global_method(method: &str) -> bool {
    matches!(
        method,
        "Target.getTargets"
            | "Target.createTarget"
            | "Target.setDiscoverTargets"
            | "Target.setAutoAttach"
    )
}

/// 以 `(sessionId, id)` 复合键索引请求响应，防止 flattened 模式下页内响应误删根连接 `pending_create_ids`。
pub(super) fn cdp_id_key(val: &Value) -> Option<(String, String)> {
    let id = val.get("id").filter(|v| !v.is_null())?;
    let sid = val.get("sessionId").and_then(Value::as_str).unwrap_or("");
    Some((sid.to_owned(), serde_json::to_string(id).ok()?))
}

pub(super) fn has_top_level_session_id(val: &Value) -> bool {
    val.get("sessionId").is_some_and(|v| !v.is_null())
}

/// 负值 `id` 区间保留给代理内部代发控制帧，禁止客户端使用以防碰撞吞响应。
pub(super) fn is_reserved_client_id(val: &Value) -> bool {
    let Some(id) = val.get("id") else {
        return false;
    };
    id.as_i64().is_some_and(|n| n < 0) || id.as_f64().is_some_and(|n| n < 0.0)
}

/// 为指定 `owner_id` 派生并校验私有下载子目录 `<data_dir>/browser-output/<sha256_prefix_16>`。
pub(super) fn owner_download_subdir(
    data_dir: &Path,
    owner_id: &str,
) -> Result<PathBuf, &'static str> {
    if owner_id.trim().is_empty() {
        return Err("安全限制：缺少会话归属信息，拒绝设置浏览器下载目录");
    }
    ensure_real_dir(data_dir, false).map_err(|_| "安全限制：浏览器数据目录无效")?;
    let output_dir = data_dir.join("browser-output");
    ensure_real_dir(&output_dir, true).map_err(|_| "安全限制：浏览器下载输出目录无效")?;
    let canonical_root =
        std::fs::canonicalize(&output_dir).map_err(|_| "安全限制：无法解析浏览器下载输出目录")?;
    let digest = hex::encode(Sha256::digest(owner_id.as_bytes()));
    let owner_dir = canonical_root.join(&digest[..16]);
    ensure_real_dir(&owner_dir, true).map_err(|_| "安全限制：会话下载子目录无效")?;
    let canonical_owner =
        std::fs::canonicalize(&owner_dir).map_err(|_| "安全限制：无法解析会话下载子目录")?;
    if !canonical_owner.starts_with(&canonical_root) {
        return Err("安全限制：会话下载目录越界");
    }
    Ok(canonical_owner)
}

/// 校验并收口 `Browser.setDownloadBehavior` 参数：
/// - 禁止指定非空 `browserContextId`；
/// - 将 `"default"` 统一改写为 `"deny"` 并移除 `downloadPath`，防止重置回宿主机默认下载目录；
/// - 将 `"allow"`/`"allowAndName"` 的 `downloadPath` 固定收口至按 `owner_id` 派生的私有子目录。
pub(super) fn sanitize_download_behavior(
    data_dir: &Path,
    owner_id: &str,
    val: &mut Value,
) -> Result<(), &'static str> {
    let Some(params) = val.get_mut("params").and_then(Value::as_object_mut) else {
        return Err("安全限制：Browser.setDownloadBehavior 缺少合法参数对象");
    };
    if params.get("browserContextId").is_some_and(|v| !v.is_null()) {
        return Err("安全限制：Browser.setDownloadBehavior 禁止指定 browserContextId");
    }
    params.remove("browserContextId");
    let Some(behavior) = params.get("behavior").and_then(Value::as_str) else {
        return Err("安全限制：Browser.setDownloadBehavior 缺少 behavior 参数");
    };
    match behavior {
        "deny" | "default" => {
            params.insert("behavior".to_owned(), Value::String("deny".to_owned()));
            params.remove("downloadPath");
            Ok(())
        }
        "allow" | "allowAndName" => {
            let safe_path = owner_download_subdir(data_dir, owner_id)?;
            params.insert(
                "downloadPath".to_owned(),
                Value::String(safe_path.to_string_lossy().into_owned()),
            );
            Ok(())
        }
        _ => Err("安全限制：不支持的浏览器下载行为"),
    }
}

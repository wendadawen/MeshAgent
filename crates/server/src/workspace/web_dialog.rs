//! 无头 Chrome 三大交互盲区代理辅助：`alert/confirm/prompt` 弹窗、`<select>` 下拉浮层与文件选择器。

use std::path::{Component, Path, PathBuf};

use mesh_protocol::{Event, WebDialogKind, WebFileChooserMode, WebSelectOption};
use serde_json::{Value, json};

use crate::fs_util::ensure_real_dir;
use crate::workspace::external_files::{
    PathPolicy, expand_tilde_path, is_absolute_path_str, lexical_normalize, path_starts_with_safe,
    strip_verbatim_prefix,
};
use crate::workspace::traits::WorkspaceError;

/// 单次文件选择允许回填的最大文件数量。
const MAX_UPLOAD_FILES: usize = 16;
const MAX_DIALOG_TEXT_CHARS: usize = 4096;
const MAX_DIALOG_URL_CHARS: usize = 2048;
const MAX_FILE_ACCEPT_ITEMS: usize = 64;
const MAX_FILE_ACCEPT_CHARS: usize = 128;
const MAX_SELECT_ID_CHARS: usize = 128;
const MAX_SELECT_OPTIONS: usize = 512;
const MAX_SELECT_TEXT_CHARS: usize = 512;

fn clip_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// 解析 CDP `Page.javascriptDialogOpening` 事件为协议事件。
pub(in crate::workspace) fn parse_js_dialog_opening(tab_id: &str, params: &Value) -> Option<Event> {
    let dialog_type = match params.get("type").and_then(Value::as_str)? {
        "alert" => WebDialogKind::Alert,
        "confirm" => WebDialogKind::Confirm,
        "prompt" => WebDialogKind::Prompt,
        "beforeunload" => WebDialogKind::Beforeunload,
        _ => return None,
    };
    let message = clip_chars(
        params.get("message").and_then(Value::as_str).unwrap_or(""),
        MAX_DIALOG_TEXT_CHARS,
    );
    let default_prompt = params
        .get("defaultPrompt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() || dialog_type == WebDialogKind::Prompt)
        .map(|s| clip_chars(s, MAX_DIALOG_TEXT_CHARS));
    let url = clip_chars(
        params.get("url").and_then(Value::as_str).unwrap_or(""),
        MAX_DIALOG_URL_CHARS,
    );
    Some(Event::WebDialogOpening {
        tab_id: tab_id.to_owned(),
        dialog_type,
        message,
        default_prompt,
        url,
    })
}

/// 构造 CDP `Page.handleJavaScriptDialog` 参数。
pub(in crate::workspace) fn handle_js_dialog_params(
    accept: bool,
    prompt_text: Option<&str>,
) -> Value {
    let mut params = json!({ "accept": accept });
    if let Some(text) = prompt_text {
        params["promptText"] = Value::String(clip_chars(text, MAX_DIALOG_TEXT_CHARS));
    }
    params
}

/// 解析 CDP `Page.fileChooserIntercepted` 事件为协议事件。
pub(in crate::workspace) fn parse_file_chooser_intercepted(
    tab_id: &str,
    params: &Value,
) -> Option<Event> {
    let backend_node_id = params.get("backendNodeId").and_then(Value::as_u64)?;
    let mode = match params.get("mode").and_then(Value::as_str) {
        Some("selectMultiple") => WebFileChooserMode::Multiple,
        _ => WebFileChooserMode::Single,
    };
    let accept = params
        .get("accept")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .take(MAX_FILE_ACCEPT_ITEMS)
                .map(|s| clip_chars(s, MAX_FILE_ACCEPT_CHARS))
                .collect()
        })
        .unwrap_or_default();
    Some(Event::WebFileChooser {
        tab_id: tab_id.to_owned(),
        backend_node_id,
        mode,
        accept,
    })
}

/// 构造 CDP `DOM.setFileInputFiles` 参数。
pub(in crate::workspace) fn set_file_input_files_params(
    backend_node_id: u64,
    files: &[String],
) -> Value {
    json!({
        "backendNodeId": backend_node_id,
        "files": files,
    })
}

/// 构造在指定坐标处探测 `<select>` 并提取全部 `<option>` 项的轻量 JS 表达式。
pub(in crate::workspace) fn build_select_probe_expr(x: i32, y: i32, selector_id: &str) -> String {
    let sid_json = serde_json::to_string(selector_id).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        r#"(() => {{
  const el = document.elementFromPoint({x}, {y});
  const sel = el && el.closest ? el.closest('select') : null;
  if (!sel || sel.disabled) return null;
  const id = {sid_json};
  sel.setAttribute('data-mesh-select-id', id);
  const opts = Array.from(sel.options).map((o, i) => ({{
    label: o.label || o.text || o.value,
    value: o.value,
    index: i,
    selected: Boolean(o.selected),
    disabled: Boolean(o.disabled)
  }}));
  return {{ selector_id: id, multiple: Boolean(sel.multiple), options: opts }};
}})()"#
    )
}

/// 解析 `<select>` 探测表达式返回值为协议事件。
pub(in crate::workspace) fn parse_select_probe_result(
    tab_id: &str,
    x: i32,
    y: i32,
    val: &Value,
) -> Option<Event> {
    let obj = val.pointer("/result/result/value")?.as_object()?;
    let selector_id = clip_chars(obj.get("selector_id")?.as_str()?, MAX_SELECT_ID_CHARS);
    if selector_id.is_empty() {
        return None;
    }
    let multiple = obj
        .get("multiple")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let options: Vec<WebSelectOption> = obj
        .get("options")?
        .as_array()?
        .iter()
        .take(MAX_SELECT_OPTIONS)
        .filter_map(|item| {
            Some(WebSelectOption {
                label: clip_chars(item.get("label")?.as_str()?, MAX_SELECT_TEXT_CHARS),
                value: clip_chars(
                    item.get("value").and_then(Value::as_str).unwrap_or(""),
                    MAX_SELECT_TEXT_CHARS,
                ),
                index: u32::try_from(item.get("index")?.as_u64()?).ok()?,
                selected: item
                    .get("selected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                disabled: item
                    .get("disabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect();
    if options.is_empty() {
        return None;
    }
    Some(Event::WebSelectMenu {
        tab_id: tab_id.to_owned(),
        selector_id,
        x,
        y,
        multiple,
        options,
    })
}

/// 构造将用户所选索引回填到目标 `<select>` 并派发 `input`/`change` 事件的 JS 表达式。
pub(in crate::workspace) fn build_apply_select_expr(selector_id: &str, indices: &[u32]) -> String {
    let sid_clipped = clip_chars(selector_id, MAX_SELECT_ID_CHARS);
    let idx_clipped: Vec<u32> = indices.iter().copied().take(MAX_SELECT_OPTIONS).collect();
    let sid_json = serde_json::to_string(&sid_clipped).unwrap_or_else(|_| "\"\"".to_owned());
    let idx_json = serde_json::to_string(&idx_clipped).unwrap_or_else(|_| "[]".to_owned());
    format!(
        r#"(() => {{
  const id = {sid_json};
  const sel = document.querySelector('select[data-mesh-select-id=' + JSON.stringify(id) + ']');
  if (!sel) return false;
  const chosen = new Set({idx_json});
  let singlePicked = false;
  Array.from(sel.options).forEach((o, i) => {{
    if (sel.multiple) {{
      o.selected = chosen.has(i) && !o.disabled;
    }} else if (!singlePicked && chosen.has(i) && !o.disabled) {{
      o.selected = true;
      singlePicked = true;
    }} else {{
      o.selected = false;
    }}
  }});
  sel.dispatchEvent(new Event('input', {{ bubbles: true }}));
  sel.dispatchEvent(new Event('change', {{ bubbles: true }}));
  return true;
}})()"#
    )
}

/// 逐段解析本地路径：剥离 `\\?\`，对已存在段调用 `canonicalize` 解开符号链接；
/// 遇到悬空符号链接立即拒绝，未存在尾部交由 `external_files::lexical_normalize` 统一归一化。
fn resolve_path_for_policy(path: &Path) -> Result<PathBuf, WorkspaceError> {
    let stripped = strip_verbatim_prefix(&path.to_string_lossy());
    let mut cur = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;
    for comp in Path::new(&stripped).components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => {
                has_root = true;
                cur.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    cur.pop();
                    normal_depth -= 1;
                } else if !has_root {
                    cur.push("..");
                }
            }
            Component::Normal(seg) => {
                cur.push(seg);
                normal_depth += 1;
                match std::fs::canonicalize(&cur) {
                    Ok(canon) => {
                        cur = PathBuf::from(strip_verbatim_prefix(&canon.to_string_lossy()));
                        has_root = cur.has_root();
                        normal_depth = cur
                            .components()
                            .filter(|c| matches!(c, Component::Normal(_)))
                            .count();
                    }
                    Err(_)
                        if std::fs::symlink_metadata(&cur)
                            .is_ok_and(|meta| meta.file_type().is_symlink()) =>
                    {
                        return Err(WorkspaceError::InvalidPath(
                            "安全限制：拒绝解析悬空符号链接路径".into(),
                        ));
                    }
                    Err(_) => {}
                }
            }
        }
    }
    Ok(lexical_normalize(&cur))
}

/// 派生当前 `owner_id` 在 `<data_dir>/browser-output/` 下的 16 位十六进制私有子目录名。
pub(in crate::workspace) fn owner_output_subdir_name(
    owner_id: &str,
) -> Result<String, &'static str> {
    if owner_id.trim().is_empty() {
        return Err("安全限制：缺少会话归属信息，拒绝访问浏览器输出目录");
    }
    let digest = crate::util::sha256_hex(owner_id.as_bytes());
    Ok(digest[..16].to_owned())
}

/// 为指定 `owner_id` 派生、创建并校验私有输出/下载子目录 `<data_dir>/browser-output/<hash16>`（返回已剥离 `\\?\` 的真实路径）。
pub(in crate::workspace) fn owner_download_subdir(
    data_dir: &Path,
    owner_id: &str,
) -> Result<PathBuf, &'static str> {
    let subdir_name = owner_output_subdir_name(owner_id)?;
    ensure_real_dir(data_dir, false).map_err(|_| "安全限制：浏览器数据目录无效")?;
    let output_dir = data_dir.join("browser-output");
    ensure_real_dir(&output_dir, true).map_err(|_| "安全限制：浏览器输出目录无效")?;
    let canonical_root =
        std::fs::canonicalize(&output_dir).map_err(|_| "安全限制：无法解析浏览器输出目录")?;
    let owner_dir = canonical_root.join(&subdir_name);
    ensure_real_dir(&owner_dir, true).map_err(|_| "安全限制：会话输出子目录无效")?;
    let canonical_owner =
        std::fs::canonicalize(&owner_dir).map_err(|_| "安全限制：无法解析会话输出子目录")?;
    if !canonical_owner.starts_with(&canonical_root) {
        return Err("安全限制：会话输出目录越界");
    }
    Ok(PathBuf::from(strip_verbatim_prefix(
        &canonical_owner.to_string_lossy(),
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserOutputScope {
    Outside,
    OwnSubdir,
    ForeignOrRoot,
}

fn classify_browser_output_scope(
    path: &Path,
    data_dir: &Path,
    owner_id: &str,
) -> BrowserOutputScope {
    if data_dir.as_os_str().is_empty() {
        return BrowserOutputScope::Outside;
    }
    let normalized = lexical_normalize(path);
    let mut roots = Vec::with_capacity(3);
    let mut push_root = |p: PathBuf| {
        let candidate = lexical_normalize(&p);
        if !roots.contains(&candidate) {
            roots.push(candidate);
        }
    };
    push_root(data_dir.join("browser-output"));
    if let Ok(canon_data) = std::fs::canonicalize(data_dir) {
        push_root(canon_data.join("browser-output"));
    }
    if let Ok(canon_out) = std::fs::canonicalize(data_dir.join("browser-output")) {
        push_root(canon_out);
    }
    let mut matched_root = false;
    for root in &roots {
        if path_starts_with_safe(&normalized, root) {
            matched_root = true;
            let Ok(subdir_name) = owner_output_subdir_name(owner_id) else {
                return BrowserOutputScope::ForeignOrRoot;
            };
            let owner_root = root.join(subdir_name);
            if !path_starts_with_safe(&normalized, &owner_root) {
                return BrowserOutputScope::ForeignOrRoot;
            }
        }
    }
    if matched_root {
        BrowserOutputScope::OwnSubdir
    } else {
        BrowserOutputScope::Outside
    }
}

fn is_path_blocked_for_owner(
    policy: &PathPolicy,
    path: &Path,
    data_dir: &Path,
    owner_id: Option<&str>,
    block_data_root: bool,
) -> bool {
    if path.to_str().is_none() {
        return true;
    }
    if let Some(owner) = owner_id {
        match classify_browser_output_scope(path, data_dir, owner) {
            BrowserOutputScope::OwnSubdir => return false,
            BrowserOutputScope::ForeignOrRoot => return true,
            BrowserOutputScope::Outside => {}
        }
    }
    policy.is_sensitive(path) || (block_data_root && is_data_dir_root(path, data_dir))
}

fn same_host_path(a: &Path, b: &Path) -> bool {
    path_starts_with_safe(a, b) && path_starts_with_safe(b, a)
}

fn is_data_dir_root(path: &Path, data_dir: &Path) -> bool {
    if data_dir.as_os_str().is_empty() {
        return false;
    }
    same_host_path(path, data_dir)
        || std::fs::canonicalize(data_dir).is_ok_and(|canon| same_host_path(path, &canon))
}

/// 按 `PathPolicy` 与 `browser-output` 会话归属统一校验宿主机本地路径（覆盖尚未落盘目标、符号链接/悬空软链与 `..` 穿越），返回已剥离 `\\?\` 的规范化路径。
pub(in crate::workspace) fn check_path_allowed_for_owner(
    raw_path: &Path,
    data_dir: &Path,
    owner_id: Option<&str>,
    block_data_root: bool,
) -> Result<PathBuf, WorkspaceError> {
    let policy = PathPolicy::new(data_dir);
    let lexical = lexical_normalize(raw_path);
    let resolved = resolve_path_for_policy(raw_path)?;
    if is_path_blocked_for_owner(&policy, raw_path, data_dir, owner_id, false)
        || is_path_blocked_for_owner(&policy, &lexical, data_dir, owner_id, block_data_root)
        || is_path_blocked_for_owner(&policy, &resolved, data_dir, owner_id, block_data_root)
    {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：禁止访问 Hub 内部运行态目录或他会话输出目录".into(),
        ));
    }
    Ok(resolved)
}

fn validate_single_upload_path(
    policy: &PathPolicy,
    data_dir: &Path,
    owner_id: Option<&str>,
    workspace_root: Option<&Path>,
    root_canon: &mut Option<PathBuf>,
    raw: &str,
) -> Result<String, WorkspaceError> {
    if raw.trim().is_empty() || raw.bytes().any(|b| b == 0) {
        return Err(WorkspaceError::InvalidPath("文件路径无效".into()));
    }
    let joined: PathBuf = if is_absolute_path_str(raw) {
        expand_tilde_path(raw)?
    } else {
        let Some(ws_root) = workspace_root else {
            return Err(WorkspaceError::InvalidPath(
                "安全限制：DOM.setFileInputFiles 仅允许绝对路径".into(),
            ));
        };
        let root = match root_canon.as_ref() {
            Some(path) => path,
            None => {
                let canon = ws_root
                    .canonicalize()
                    .map_err(|e| WorkspaceError::InvalidPath(format!("工作区目录无效: {e}")))?;
                root_canon.insert(canon)
            }
        };
        root.join(raw)
    };
    let lexical = lexical_normalize(&joined);
    if is_path_blocked_for_owner(policy, &joined, data_dir, owner_id, false)
        || is_path_blocked_for_owner(policy, &lexical, data_dir, owner_id, false)
    {
        return Err(WorkspaceError::InvalidPath(
            "禁止上传 Hub 内部运行态文件或他会话输出文件".into(),
        ));
    }
    let canon = joined
        .canonicalize()
        .map_err(|_| WorkspaceError::InvalidPath(format!("文件不存在或无法访问: {raw}")))?;
    let Some(canon_str) = canon.to_str() else {
        return Err(WorkspaceError::InvalidPath("拒绝非 UTF-8 文件路径".into()));
    };
    if is_path_blocked_for_owner(policy, &canon, data_dir, owner_id, false) {
        return Err(WorkspaceError::InvalidPath(
            "禁止上传 Hub 内部运行态文件或他会话输出文件".into(),
        ));
    }
    if !canon.is_file() {
        return Err(WorkspaceError::InvalidPath(format!(
            "路径不是普通文件: {raw}"
        )));
    }
    Ok(strip_verbatim_prefix(canon_str))
}

fn validate_paths_with_policy(
    workspace_root: Option<&Path>,
    data_dir: &Path,
    owner_id: Option<&str>,
    raw_paths: &[String],
    allow_empty: bool,
) -> Result<Vec<String>, WorkspaceError> {
    if raw_paths.is_empty() {
        return if allow_empty {
            Ok(Vec::new())
        } else {
            Err(WorkspaceError::InvalidPath("请至少选择一个文件".into()))
        };
    }
    if raw_paths.len() > MAX_UPLOAD_FILES {
        return Err(WorkspaceError::InvalidPath(format!(
            "单次最多上传 {MAX_UPLOAD_FILES} 个文件"
        )));
    }
    let policy = PathPolicy::new(data_dir);
    let mut root_canon: Option<PathBuf> = None;
    raw_paths
        .iter()
        .map(|raw| {
            validate_single_upload_path(
                &policy,
                data_dir,
                owner_id,
                workspace_root,
                &mut root_canon,
                raw,
            )
        })
        .collect()
}

/// 校验经 CDP `DOM.setFileInputFiles` 传入的绝对文件路径（允许空列表清空文件选择，复用 `PathPolicy` 并隔离 `browser-output`）。
pub(in crate::workspace) fn validate_absolute_file_input_paths(
    data_dir: &Path,
    owner_id: &str,
    raw_paths: &[String],
) -> Result<Vec<String>, WorkspaceError> {
    validate_paths_with_policy(None, data_dir, Some(owner_id), raw_paths, true)
}

/// 异步校验待上传文件路径（放开宿主机任意用户文件；传入 `owner_id` 时放行本会话 `browser-output/<hash16>/`，拦截 Hub 内部运行态与他会话输出）。
pub async fn validate_file_input_paths_async(
    workspace_root: PathBuf,
    data_dir: PathBuf,
    raw_paths: Vec<String>,
    owner_id: Option<String>,
) -> Result<Vec<String>, WorkspaceError> {
    tokio::task::spawn_blocking(move || {
        validate_paths_with_policy(
            Some(&workspace_root),
            &data_dir,
            owner_id.as_deref(),
            &raw_paths,
            false,
        )
    })
    .await
    .map_err(|err| WorkspaceError::Io(format!("文件上传路径校验任务异常: {err}")))?
}

#[cfg(test)]
mod bug_tests {
    use super::*;

    #[test]
    fn select_probe_rejects_overflowing_indices_and_apply_bounds_inputs() {
        let raw = json!({
            "result": {
                "result": {
                    "value": {
                        "selector_id": "s1",
                        "multiple": false,
                        "options": [
                            { "label": "wrap-zero", "value": "a", "index": 4294967296u64 },
                            { "label": "wrap-one", "value": "b", "index": 4294967297u64 },
                            { "label": "ok", "value": "c", "index": 2u64 }
                        ]
                    }
                }
            }
        });
        let Some(Event::WebSelectMenu { options, .. }) =
            parse_select_probe_result("t1", 1, 2, &raw)
        else {
            panic!("应解析出有效选项");
        };
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].label, "ok");
        assert_eq!(options[0].index, 2);

        let huge_id = "x".repeat(500);
        let huge_idx: Vec<u32> = (0..1000).collect();
        let expr = build_apply_select_expr(&huge_id, &huge_idx);
        assert!(!expr.contains(&"x".repeat(129)));
        assert!(!expr.contains("512"));
    }
}

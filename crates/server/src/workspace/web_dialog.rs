//! 无头 Chrome 三大交互盲区代理辅助：`alert/confirm/prompt` 弹窗、`<select>` 下拉浮层与文件选择器。

use std::path::{Path, PathBuf};

use mesh_protocol::{Event, WebDialogKind, WebFileChooserMode, WebSelectOption};
use serde_json::{Value, json};

use crate::workspace::traits::WorkspaceError;

/// 单次文件选择允许回填的最大文件数量。
const MAX_UPLOAD_FILES: usize = 16;

/// 解析 CDP `Page.javascriptDialogOpening` 事件为协议事件。
pub fn parse_js_dialog_opening(tab_id: &str, params: &Value) -> Option<Event> {
    let dialog_type = match params.get("type").and_then(Value::as_str)? {
        "alert" => WebDialogKind::Alert,
        "confirm" => WebDialogKind::Confirm,
        "prompt" => WebDialogKind::Prompt,
        "beforeunload" => WebDialogKind::Beforeunload,
        _ => return None,
    };
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let default_prompt = params
        .get("defaultPrompt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() || dialog_type == WebDialogKind::Prompt)
        .map(str::to_owned);
    let url = params
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some(Event::WebDialogOpening {
        tab_id: tab_id.to_owned(),
        dialog_type,
        message,
        default_prompt,
        url,
    })
}

/// 构造 CDP `Page.handleJavaScriptDialog` 参数。
pub fn handle_js_dialog_params(accept: bool, prompt_text: Option<&str>) -> Value {
    let mut params = json!({ "accept": accept });
    if let Some(text) = prompt_text {
        params["promptText"] = Value::String(text.to_owned());
    }
    params
}

/// 解析 CDP `Page.fileChooserIntercepted` 事件为协议事件。
pub fn parse_file_chooser_intercepted(tab_id: &str, params: &Value) -> Option<Event> {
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
                .map(str::to_owned)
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
pub fn set_file_input_files_params(backend_node_id: u64, files: &[String]) -> Value {
    json!({
        "backendNodeId": backend_node_id,
        "files": files,
    })
}

/// 构造在指定坐标处探测 `<select>` 并提取全部 `<option>` 项的轻量 JS 表达式。
pub fn build_select_probe_expr(x: i32, y: i32, selector_id: &str) -> String {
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
pub fn parse_select_probe_result(tab_id: &str, x: i32, y: i32, val: &Value) -> Option<Event> {
    let obj = val.pointer("/result/result/value")?.as_object()?;
    let selector_id = obj.get("selector_id")?.as_str()?.to_owned();
    let multiple = obj
        .get("multiple")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let options: Vec<WebSelectOption> = obj
        .get("options")?
        .as_array()?
        .iter()
        .filter_map(|item| {
            Some(WebSelectOption {
                label: item.get("label")?.as_str()?.to_owned(),
                value: item
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                index: item.get("index")?.as_u64()? as u32,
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
pub fn build_apply_select_expr(selector_id: &str, indices: &[u32]) -> String {
    let sid_json = serde_json::to_string(selector_id).unwrap_or_else(|_| "\"\"".to_owned());
    let idx_json = serde_json::to_string(indices).unwrap_or_else(|_| "[]".to_owned());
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

/// 严格校验待上传文件路径：必须在会话工作区根目录内，禁止穿越与越权符号链接。
pub fn validate_file_input_paths(
    workspace_root: &Path,
    raw_paths: &[String],
) -> Result<Vec<String>, WorkspaceError> {
    if raw_paths.is_empty() {
        return Err(WorkspaceError::InvalidPath("请至少选择一个文件".into()));
    }
    if raw_paths.len() > MAX_UPLOAD_FILES {
        return Err(WorkspaceError::InvalidPath(format!(
            "单次最多上传 {MAX_UPLOAD_FILES} 个文件"
        )));
    }
    let root_canon = workspace_root
        .canonicalize()
        .map_err(|e| WorkspaceError::InvalidPath(format!("工作区目录无效: {e}")))?;
    let mut resolved = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b == 0) {
            return Err(WorkspaceError::InvalidPath("文件路径无效".into()));
        }
        let candidate = Path::new(trimmed);
        let joined: PathBuf = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            root_canon.join(candidate)
        };
        let canon = joined
            .canonicalize()
            .map_err(|_| WorkspaceError::InvalidPath(format!("文件不存在或无法访问: {trimmed}")))?;
        if !canon.starts_with(&root_canon) {
            return Err(WorkspaceError::InvalidPath(
                "安全限制：仅允许上传工作区目录内的文件".into(),
            ));
        }
        if !canon.is_file() {
            return Err(WorkspaceError::InvalidPath(format!(
                "路径不是普通文件: {trimmed}"
            )));
        }
        resolved.push(canon.to_string_lossy().into_owned());
    }
    Ok(resolved)
}

//! CDP 视口参数、键鼠映射与目标列表解析辅助（纯函数，便于单测）。

use mesh_protocol::{CdpTargetInfo, WebCdpInputEvent};
use serde_json::{Value, json};

use crate::workspace::web_http::normalize_loopback_ws_url;

/// 实时运动推流 JPEG 质量（平衡跟手流畅度与带宽，比 95 质量小 4~6 倍）。
#[cfg(test)]
pub(super) const CDP_STREAM_JPEG_QUALITY: u8 = 64;
/// 静止高分补帧 WebP 质量（保持 Retina 锐度同时比无损 PNG 小 5~8 倍、编解码快数倍）。
pub(super) const CDP_REFINE_WEBP_QUALITY: u8 = 86;
/// 超大图降级 JPEG 质量。
pub(super) const CDP_FALLBACK_JPEG_QUALITY: u8 = 80;
/// 高分 WebP 补帧 Base64 上限（约 410 KB 原始图；超限自动回退 JPEG 防大图拥塞 WebView）。
pub(super) const MAX_HI_RES_WEBP_B64_BYTES: usize = 550_000;
/// 实时运动推流物理像素上限（控制单帧编码与跨桥体量，静止后由 WebP 补帧恢复清晰度）。
const MAX_STREAM_WIDTH: u32 = 1280;
const MAX_STREAM_HEIGHT: u32 = 960;

/// 客户端请求的浏览器逻辑视口（CSS 尺寸、设备像素比与移动端布局开关）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CdpViewport {
    pub width: u32,
    pub height: u32,
    pub dpr: u8,
    pub mobile: bool,
}

impl CdpViewport {
    pub fn from_request(
        width: u32,
        height: u32,
        device_scale_factor: Option<u8>,
        mobile: Option<bool>,
    ) -> Self {
        let w = width.clamp(320, 1920);
        let h = height.clamp(320, 1600);
        let dpr = device_scale_factor.unwrap_or(2).clamp(1, 2);
        let is_mobile = mobile.unwrap_or(w < 640);
        Self {
            width: w,
            height: h,
            dpr,
            mobile: is_mobile,
        }
    }

    /// 实时推流物理像素上限（控制单帧编码与传输体积，静止后由 WebP 补帧恢复完整视网膜锐度）。
    pub fn screencast_pixels(self) -> (u32, u32) {
        let scale = u32::from(self.dpr);
        let pw = self
            .width
            .saturating_mul(scale)
            .clamp(320, MAX_STREAM_WIDTH);
        let ph = self
            .height
            .saturating_mul(scale)
            .clamp(320, MAX_STREAM_HEIGHT);
        (pw, ph)
    }
}

/// 构造 `Emulation.setDeviceMetricsOverride` 参数（让宿主机 Chrome 按客户端真实宽高自适应重排）。
pub(super) fn device_metrics_params(vp: CdpViewport) -> Value {
    json!({
        "width": vp.width,
        "height": vp.height,
        "deviceScaleFactor": vp.dpr,
        "mobile": vp.mobile,
    })
}

/// 构造 `Page.startScreencast` 参数（轻量高帧率 JPEG 推流，支持按链路 RTT 动态调整质量）。
pub(super) fn screencast_params_with_quality(vp: CdpViewport, quality: u8) -> Value {
    let (max_w, max_h) = vp.screencast_pixels();
    json!({
        "format": "jpeg",
        "quality": quality.clamp(30, 90),
        "maxWidth": max_w,
        "maxHeight": max_h,
        "everyNthFrame": 2,
    })
}

/// 构造 `Page.startScreencast` 参数（默认质量）。
#[cfg(test)]
pub(super) fn screencast_params(vp: CdpViewport) -> Value {
    screencast_params_with_quality(vp, CDP_STREAM_JPEG_QUALITY)
}

pub(super) fn capture_screenshot_hi_res_params() -> Value {
    json!({
        "format": "webp",
        "quality": CDP_REFINE_WEBP_QUALITY,
    })
}

pub(super) fn capture_screenshot_jpeg_params() -> Value {
    json!({
        "format": "jpeg",
        "quality": CDP_FALLBACK_JPEG_QUALITY,
    })
}

fn normalize_mouse_button(button: &str) -> &'static str {
    match button {
        "right" => "right",
        "middle" => "middle",
        _ => "left",
    }
}

fn mouse_button_mask(button: &str) -> u8 {
    match button {
        "right" => 2,
        "middle" => 4,
        _ => 1,
    }
}

/// 只合并相邻且同类的连续输入，按键、按下、释放等离散事件都是顺序边界。
pub(super) fn merge_input(current: &mut WebCdpInputEvent, next: &WebCdpInputEvent) -> bool {
    use WebCdpInputEvent::{MouseMove, Wheel};
    match (current, next) {
        (
            Wheel {
                x,
                y,
                delta_x,
                delta_y,
            },
            Wheel {
                x: nx,
                y: ny,
                delta_x: dx,
                delta_y: dy,
            },
        ) => {
            (*x, *y) = (*nx, *ny);
            *delta_x = delta_x.saturating_add(*dx);
            *delta_y = delta_y.saturating_add(*dy);
        }
        (
            MouseMove { x, y, buttons },
            MouseMove {
                x: nx,
                y: ny,
                buttons: b,
            },
        ) if buttons == b => {
            (*x, *y) = (*nx, *ny);
        }
        _ => return false,
    }
    true
}

pub(super) fn cdp_input_messages(ev: WebCdpInputEvent) -> Vec<(&'static str, Value)> {
    match ev {
        WebCdpInputEvent::Click { x, y, button } => {
            let btn = normalize_mouse_button(&button);
            let mask = mouse_button_mask(btn);
            vec![
                (
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none", "buttons": 0 }),
                ),
                (
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mousePressed", "x": x, "y": y, "button": btn, "buttons": mask, "clickCount": 1 }),
                ),
                (
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseReleased", "x": x, "y": y, "button": btn, "buttons": 0, "clickCount": 1 }),
                ),
            ]
        }
        WebCdpInputEvent::MouseDown {
            x,
            y,
            button,
            click_count,
        } => {
            let btn = normalize_mouse_button(&button);
            let mask = mouse_button_mask(btn);
            let count = click_count.clamp(1, 3);
            vec![(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": x,
                    "y": y,
                    "button": btn,
                    "buttons": mask,
                    "clickCount": count,
                }),
            )]
        }
        WebCdpInputEvent::MouseMove { x, y, buttons } => {
            // Chrome 拖拽选区要求 mouseMoved 同时携带 button 与 buttons 位掩码。
            let btn = if buttons & 1 != 0 {
                "left"
            } else if buttons & 2 != 0 {
                "right"
            } else if buttons & 4 != 0 {
                "middle"
            } else {
                "none"
            };
            vec![(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": x,
                    "y": y,
                    "button": btn,
                    "buttons": buttons,
                }),
            )]
        }
        WebCdpInputEvent::MouseUp {
            x,
            y,
            button,
            click_count,
        } => {
            let btn = normalize_mouse_button(&button);
            let count = click_count.clamp(1, 3);
            vec![(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": x,
                    "y": y,
                    "button": btn,
                    "buttons": 0,
                    "clickCount": count,
                }),
            )]
        }
        WebCdpInputEvent::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => vec![(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": delta_x, "deltaY": delta_y }),
        )],
        WebCdpInputEvent::Key { key } => {
            let (code, vk, text, modifiers) = map_cdp_key(&key);
            let mut down = json!({
                "type": "keyDown",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            });
            if modifiers != 0 {
                down["modifiers"] = json!(modifiers);
            }
            if let Some(t) = text {
                down["text"] = Value::String(t.clone());
                down["unmodifiedText"] = Value::String(t);
            }
            let mut up = json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            });
            if modifiers != 0 {
                up["modifiers"] = json!(modifiers);
            }
            vec![
                ("Input.dispatchKeyEvent", down),
                ("Input.dispatchKeyEvent", up),
            ]
        }
        WebCdpInputEvent::Shortcut { key, modifiers } => {
            let (code, vk, commands) = map_cdp_shortcut(&key, modifiers);
            let mut down = json!({
                "type": "keyDown",
                "key": key,
                "code": code,
                "modifiers": modifiers,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            });
            if !commands.is_empty() {
                down["commands"] = json!(commands);
            }
            vec![
                ("Input.dispatchKeyEvent", down),
                (
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "keyUp",
                        "key": key,
                        "code": code,
                        "modifiers": modifiers,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk,
                    }),
                ),
            ]
        }
        WebCdpInputEvent::Text { text } => {
            const MAX_INSERT_TEXT_CHARS: usize = 16_384;
            let bounded: String = text.chars().take(MAX_INSERT_TEXT_CHARS).collect();
            vec![("Input.insertText", json!({ "text": bounded }))]
        }
    }
}

/// 生成页面当前选区提取脚本（经 `Runtime.evaluate` 以 `returnByValue: true` 安全读取选中文本）。
pub(super) const EXTRACT_SELECTION_EXPR: &str = r#"(() => {
  const readEl = (el) => {
    if (!el) return '';
    if (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA') {
      const s = el.selectionStart, e = el.selectionEnd;
      if (typeof s === 'number' && typeof e === 'number' && e > s) {
        return String(el.value || '').slice(s, e);
      }
    }
    if (el.tagName === 'IFRAME') {
      try {
        const cw = el.contentWindow;
        const inner = cw && cw.document ? readEl(cw.document.activeElement) : '';
        if (inner) return inner;
        const isel = cw && cw.getSelection ? cw.getSelection() : null;
        if (isel) return String(isel.toString() || '');
      } catch (_) {}
    }
    return '';
  };
  const fromEl = readEl(document.activeElement);
  if (fromEl) return fromEl;
  const sel = window.getSelection ? window.getSelection() : null;
  return sel ? String(sel.toString() || '') : '';
})()"#;

fn map_cdp_shortcut(key: &str, modifiers: u8) -> (String, u32, Vec<&'static str>) {
    let lower = key.to_ascii_lowercase();
    let has_primary = (modifiers & (2 | 4)) != 0;
    let has_shift = (modifiers & 8) != 0;
    let commands = if has_primary {
        match lower.as_str() {
            "a" => vec!["selectAll"],
            "c" => vec!["copy"],
            "x" => vec!["cut"],
            "v" => vec!["paste"],
            "z" if has_shift => vec!["redo"],
            "z" => vec!["undo"],
            "y" => vec!["redo"],
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    if lower.len() == 1
        && let Some(ch) = lower.chars().next()
    {
        if ch.is_ascii_alphabetic() {
            let upper = ch.to_ascii_uppercase();
            return (format!("Key{upper}"), u32::from(upper as u8), commands);
        }
        if ch.is_ascii_digit() {
            return (format!("Digit{ch}"), u32::from(ch as u8), commands);
        }
    }
    let (code, vk, _, _) = map_cdp_key(key);
    (code, vk, commands)
}

fn map_cdp_key(key: &str) -> (String, u32, Option<String>, u8) {
    let special = match key {
        "Enter" => Some(("Enter", 13, Some("\r"))),
        "Backspace" => Some(("Backspace", 8, None)),
        "Tab" => Some(("Tab", 9, Some("\t"))),
        "Escape" => Some(("Escape", 27, None)),
        " " => Some(("Space", 32, Some(" "))),
        "PageUp" => Some(("PageUp", 33, None)),
        "PageDown" => Some(("PageDown", 34, None)),
        "End" => Some(("End", 35, None)),
        "Home" => Some(("Home", 36, None)),
        "ArrowLeft" => Some(("ArrowLeft", 37, None)),
        "ArrowUp" => Some(("ArrowUp", 38, None)),
        "ArrowRight" => Some(("ArrowRight", 39, None)),
        "ArrowDown" => Some(("ArrowDown", 40, None)),
        "Delete" => Some(("Delete", 46, None)),
        _ => None,
    };
    if let Some((code, vk, text)) = special {
        return (code.to_owned(), vk, text.map(str::to_owned), 0);
    }
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next())
        && ch.is_ascii_graphic()
    {
        if ch.is_ascii_lowercase() {
            let up = ch.to_ascii_uppercase();
            return (
                format!("Key{up}"),
                u32::from(up as u8),
                Some(key.to_owned()),
                0,
            );
        }
        if ch.is_ascii_uppercase() {
            return (
                format!("Key{ch}"),
                u32::from(ch as u8),
                Some(key.to_owned()),
                8,
            );
        }
        if ch.is_ascii_digit() {
            return (
                format!("Digit{ch}"),
                u32::from(ch as u8),
                Some(key.to_owned()),
                0,
            );
        }
        if let Some((code, vk, shift)) = map_ascii_symbol(ch) {
            return (
                code.to_owned(),
                vk,
                Some(key.to_owned()),
                if shift { 8 } else { 0 },
            );
        }
        return (String::new(), u32::from(ch as u8), Some(key.to_owned()), 0);
    }
    (key.to_owned(), 0, None, 0)
}

fn map_ascii_symbol(ch: char) -> Option<(&'static str, u32, bool)> {
    Some(match ch {
        '!' => ("Digit1", 49, true),
        '@' => ("Digit2", 50, true),
        '#' => ("Digit3", 51, true),
        '$' => ("Digit4", 52, true),
        '%' => ("Digit5", 53, true),
        '^' => ("Digit6", 54, true),
        '&' => ("Digit7", 55, true),
        '*' => ("Digit8", 56, true),
        '(' => ("Digit9", 57, true),
        ')' => ("Digit0", 48, true),
        '-' => ("Minus", 189, false),
        '_' => ("Minus", 189, true),
        '=' => ("Equal", 187, false),
        '+' => ("Equal", 187, true),
        '[' => ("BracketLeft", 219, false),
        '{' => ("BracketLeft", 219, true),
        ']' => ("BracketRight", 221, false),
        '}' => ("BracketRight", 221, true),
        '\\' => ("Backslash", 220, false),
        '|' => ("Backslash", 220, true),
        ';' => ("Semicolon", 186, false),
        ':' => ("Semicolon", 186, true),
        '\'' => ("Quote", 222, false),
        '"' => ("Quote", 222, true),
        '`' => ("Backquote", 192, false),
        '~' => ("Backquote", 192, true),
        ',' => ("Comma", 188, false),
        '<' => ("Comma", 188, true),
        '.' => ("Period", 190, false),
        '>' => ("Period", 190, true),
        '/' => ("Slash", 191, false),
        '?' => ("Slash", 191, true),
        _ => return None,
    })
}

pub(super) fn parse_cdp_target(item: &Value) -> Option<CdpTargetInfo> {
    if item.get("type").and_then(Value::as_str).unwrap_or("") != "page" {
        return None;
    }
    let id = item.get("id").and_then(Value::as_str)?;
    let raw_ws = item.get("webSocketDebuggerUrl").and_then(Value::as_str)?;
    let ws_url = normalize_loopback_ws_url(raw_ws).ok()?;
    Some(CdpTargetInfo {
        id: id.to_owned(),
        title: item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("新标签页")
            .to_owned(),
        url: item
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("about:blank")
            .to_owned(),
        ws_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portrait_phone_viewport_caps_2x_dpr_and_enables_mobile_emulation() {
        let vp = CdpViewport::from_request(390, 760, Some(3), None);
        assert_eq!(vp.width, 390);
        assert_eq!(vp.height, 760);
        assert_eq!(vp.dpr, 2);
        assert!(vp.mobile);
        assert_eq!(vp.screencast_pixels(), (780, 960));
        let sc = screencast_params(vp);
        assert_eq!(sc["quality"], CDP_STREAM_JPEG_QUALITY);
        assert_eq!(sc["maxWidth"], 780);
        assert_eq!(sc["maxHeight"], 960);
        assert_eq!(sc["everyNthFrame"], 2);
    }

    #[test]
    fn desktop_viewport_disables_mobile_and_bounds_motion_stream_pixels() {
        let vp = CdpViewport::from_request(1280, 900, Some(2), Some(false));
        assert!(!vp.mobile);
        assert_eq!(vp.screencast_pixels(), (1280, 960));
        let wide = CdpViewport::from_request(1920, 1600, Some(2), Some(false));
        assert_eq!(wide.screencast_pixels(), (1280, 960));
    }

    #[test]
    fn drag_and_shortcut_messages_include_required_cdp_fields() {
        let move_drag = cdp_input_messages(WebCdpInputEvent::MouseMove {
            x: 120,
            y: 54,
            buttons: 1,
        });
        assert_eq!(move_drag.len(), 1);
        assert_eq!(move_drag[0].1["button"], "left");
        assert_eq!(move_drag[0].1["buttons"], 1);

        let hover = cdp_input_messages(WebCdpInputEvent::MouseMove {
            x: 80,
            y: 40,
            buttons: 0,
        });
        assert_eq!(hover[0].1["button"], "none");
        assert_eq!(hover[0].1["buttons"], 0);

        let select_all = cdp_input_messages(WebCdpInputEvent::Shortcut {
            key: "a".into(),
            modifiers: 4,
        });
        assert_eq!(select_all.len(), 2);
        assert_eq!(select_all[0].1["code"], "KeyA");
        assert_eq!(select_all[0].1["modifiers"], 4);
        assert_eq!(select_all[0].1["commands"], json!(["selectAll"]));

        let redo = cdp_input_messages(WebCdpInputEvent::Shortcut {
            key: "z".into(),
            modifiers: 4 | 8,
        });
        assert_eq!(redo[0].1["commands"], json!(["redo"]));
    }

    #[test]
    fn printable_ascii_keys_emit_real_key_down_and_up_with_shift_and_vk() {
        let lower = cdp_input_messages(WebCdpInputEvent::Key { key: "a".into() });
        assert_eq!(lower.len(), 2);
        assert_eq!(lower[0].1["code"], "KeyA");
        assert_eq!(lower[0].1["windowsVirtualKeyCode"], 65);
        assert_eq!(lower[0].1["text"], "a");
        assert_eq!(lower[0].1["unmodifiedText"], "a");
        assert!(lower[0].1.get("modifiers").is_none());

        let upper = cdp_input_messages(WebCdpInputEvent::Key { key: "A".into() });
        assert_eq!(upper[0].1["code"], "KeyA");
        assert_eq!(upper[0].1["modifiers"], 8);
        assert_eq!(upper[0].1["text"], "A");
        assert_eq!(upper[1].1["modifiers"], 8);

        let at = cdp_input_messages(WebCdpInputEvent::Key { key: "@".into() });
        assert_eq!(at[0].1["code"], "Digit2");
        assert_eq!(at[0].1["windowsVirtualKeyCode"], 50);
        assert_eq!(at[0].1["modifiers"], 8);
        assert_eq!(at[0].1["text"], "@");

        let digit = cdp_input_messages(WebCdpInputEvent::Key { key: "7".into() });
        assert_eq!(digit[0].1["code"], "Digit7");
        assert_eq!(digit[0].1["windowsVirtualKeyCode"], 55);
        assert_eq!(digit[0].1["text"], "7");
    }
}

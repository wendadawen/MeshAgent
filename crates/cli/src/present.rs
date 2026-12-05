//! 终端输出：人类可读文本与 `--json`。

use std::io::{Write, stdout};

use mesh_protocol::{DeviceLevel, Event, EventEnvelope, ProviderInfo, Reply, ServerInfo, Session};

/// 打印节点与厂商探测结果。
pub(crate) fn status(
    info: &ServerInfo,
    providers: &[ProviderInfo],
    json: bool,
) -> Result<(), String> {
    if json {
        let value = serde_json::json!({
            "server": info,
            "providers": providers,
        });
        return print_json_value(&value);
    }
    println!("节点 {} ({})", info.name, info.node_id);
    println!("版本 {} · {}", info.version, info.platform);
    if providers.is_empty() {
        println!("暂无已注册厂商");
        return Ok(());
    }
    println!("厂商:");
    for provider in providers {
        let availability = if provider.available {
            "可用"
        } else {
            "不可用"
        };
        match provider.version.as_deref() {
            Some(version) => println!("- {} [{}] {version}", provider.label, availability),
            None => println!("- {} [{}]", provider.label, availability),
        }
        if let Some(default_model) = &provider.default_model {
            println!("  默认模型: {default_model}");
        }
        if !provider.models.is_empty() {
            if provider.models.len() <= 8 {
                let models = provider
                    .models
                    .iter()
                    .map(|model| format!("{} ({})", model.id, model.label))
                    .collect::<Vec<_>>()
                    .join("，");
                println!("  模型: {models}");
            } else {
                println!(
                    "  模型: 共 {} 个（完整列表请加 --json）",
                    provider.models.len()
                );
            }
        }
    }
    Ok(())
}

/// 打印一条 RPC 响应。人类模式下尽量只输出用户要看的那一行。
pub(crate) fn reply(reply: &Reply, json: bool) -> Result<(), String> {
    if json {
        let text =
            serde_json::to_string_pretty(reply).map_err(|err| format!("JSON 序列化失败: {err}"))?;
        println!("{text}");
        return Ok(());
    }
    match reply {
        Reply::Ok => println!("完成"),
        Reply::PairingCode { code, expires_at } => {
            println!("{code}");
            println!("过期时间（Unix 秒）: {expires_at}");
        }
        Reply::Devices { devices } if devices.is_empty() => println!("暂无已配对设备"),
        Reply::Devices { devices } => {
            for device in devices {
                println!(
                    "{}\t{}\t{}",
                    device.id,
                    device.name,
                    level_label(device.level)
                );
            }
        }
        Reply::Sessions { sessions } if sessions.is_empty() => println!("暂无会话"),
        Reply::Sessions { sessions } => {
            for session in sessions {
                println!("{}", session_line(session));
            }
        }
        Reply::Session(session) => println!("{}", session.id),
        other => {
            let text = serde_json::to_string_pretty(other)
                .map_err(|err| format!("JSON 序列化失败: {err}"))?;
            println!("{text}");
        }
    }
    Ok(())
}

/// 终端流式输出状态，避免逐 token 重复打印 `[思考]` 前缀。
#[derive(Default)]
pub(crate) struct StreamState {
    in_thinking: bool,
    wrote_text: bool,
}

/// 打印一条实时事件。返回是否已到达本会话的 `TurnFinished`。
pub(crate) fn event(
    envelope: &EventEnvelope,
    json: bool,
    state: &mut StreamState,
) -> Result<Option<bool>, String> {
    if json {
        let line =
            serde_json::to_string(envelope).map_err(|err| format!("JSON 序列化失败: {err}"))?;
        println!("{line}");
    } else {
        render_human(&envelope.event, state)?;
    }
    match &envelope.event {
        Event::TurnFinished { ok, .. } => Ok(Some(*ok)),
        _ => Ok(None),
    }
}

fn render_human(event: &Event, state: &mut StreamState) -> Result<(), String> {
    match event {
        Event::ThinkingDelta { text } => {
            if !state.in_thinking {
                if state.wrote_text {
                    println!();
                    state.wrote_text = false;
                }
                write_stdout("[思考] ")?;
                state.in_thinking = true;
            }
            write_stdout(text)?;
        }
        Event::TextDelta { text } => {
            if state.in_thinking {
                println!();
                state.in_thinking = false;
            }
            write_stdout(text)?;
            state.wrote_text = true;
        }
        Event::ToolStarted {
            name,
            input_summary,
            ..
        } => {
            end_inline(state);
            println!("[工具开始] {name} {input_summary}");
        }
        Event::ToolFinished {
            ok, output_summary, ..
        } => {
            end_inline(state);
            let label = if *ok { "成功" } else { "失败" };
            println!("[工具结束] {label} {output_summary}");
        }
        Event::ApprovalRequested { request } => {
            end_inline(state);
            println!("[待审批] {} {}", request.tool_name, request.summary);
        }
        Event::QuestionRequested { request } => {
            end_inline(state);
            println!("[待回答] {}", request.prompt);
        }
        Event::TurnFinished { ok, error, .. } => {
            end_inline(state);
            if *ok {
                println!("[完成]");
            } else {
                let reason = error
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .unwrap_or("已中断或失败");
                println!("[失败] {reason}");
            }
        }
        Event::Notice { title, body, .. } => {
            end_inline(state);
            println!("[通知] {title}: {body}");
        }
        _ => {}
    }
    Ok(())
}

fn end_inline(state: &mut StreamState) {
    if state.in_thinking || state.wrote_text {
        println!();
        state.in_thinking = false;
        state.wrote_text = false;
    }
}

fn session_line(session: &Session) -> String {
    let state = if session.archived {
        "已归档"
    } else {
        "活跃"
    };
    format!(
        "{}\t{}\t{}\t{}\t{state}",
        session.id,
        session.title,
        session.provider.as_str(),
        session.model
    )
}

fn level_label(level: DeviceLevel) -> &'static str {
    match level {
        DeviceLevel::Write => "读写",
        DeviceLevel::Admin => "管理",
    }
}

fn print_json_value(value: &serde_json::Value) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(value).map_err(|err| format!("JSON 序列化失败: {err}"))?;
    println!("{text}");
    Ok(())
}

fn write_stdout(text: &str) -> Result<(), String> {
    let mut out = stdout();
    write!(out, "{text}").map_err(|err| format!("写出终端失败: {err}"))?;
    out.flush().map_err(|err| format!("刷新终端失败: {err}"))?;
    Ok(())
}

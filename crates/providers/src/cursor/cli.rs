//! Cursor 可执行文件探测、参数拼装与短命令执行。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mesh_protocol::{ProviderInfo, ProviderKind};
use std::process::Stdio;
use tokio::io::AsyncRead;
use tokio::process::{Child, Command};

use super::parse::{parse_chat_id, parse_models_output, pick_default_model};

pub(crate) use super::parse::strip_noise;
use crate::traits::ProviderError;

pub(crate) use super::parse::{build_turn_args, shell_quote};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const CAPTURE_LIMIT: usize = 256 * 1024;

pub(crate) struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) fn resolve_cursor_bin() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("MESH_CURSOR_BIN")
        && !raw.is_empty()
    {
        return Some(PathBuf::from(raw));
    }
    let names = ["agent", "cursor-agent"];
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if let Some(found) = first_file(&dir, &names) {
                return Some(found);
            }
        }
    }
    let home = std::env::var_os("HOME")?;
    first_file(&PathBuf::from(home).join(".local").join("bin"), &names)
}

pub(crate) fn configure_cmd(cmd: &mut Command, extra: &[(String, String)]) {
    for (key, value) in extra {
        cmd.env(key, value);
    }
    if let Some(path) = augmented_path(extra) {
        cmd.env("PATH", path);
    }
}

pub(crate) fn utf8_path(path: &Path) -> Result<String, ProviderError> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| ProviderError::InvalidInput("工作目录不是有效的 UTF-8 路径".into()))
}

pub(crate) async fn probe_cursor() -> ProviderInfo {
    let Some(bin) = resolve_cursor_bin() else {
        return unavailable();
    };
    let version_out = match run_command(&bin, &["--version"], None, &[], COMMAND_TIMEOUT).await {
        Ok(output) if output.success => output,
        _ => return unavailable(),
    };
    let version = first_line(&version_out.stdout).or_else(|| first_line(&version_out.stderr));
    let models = match run_command(&bin, &["models"], None, &[], COMMAND_TIMEOUT).await {
        Ok(output) if output.success => {
            let parsed = parse_models_output(&output.stdout);
            if parsed.is_empty() {
                parse_models_output(&output.stderr)
            } else {
                parsed
            }
        }
        _ => Vec::new(),
    };
    ProviderInfo {
        kind: ProviderKind::Cursor,
        label: "Cursor".into(),
        available: true,
        version,
        default_model: pick_default_model(&models).or_else(|| Some("grok-4.7-medium".into())),
        models,
    }
}

pub(crate) async fn create_chat(
    bin: &Path,
    cwd: &Path,
    env: &[(String, String)],
) -> Result<String, ProviderError> {
    let cwd_text = utf8_path(cwd)?;
    let output = run_command(
        bin,
        &["create-chat", "--workspace", &cwd_text],
        Some(cwd),
        env,
        COMMAND_TIMEOUT,
    )
    .await?;
    if !output.success {
        return Err(ProviderError::Process(format!(
            "create-chat 失败: {}",
            prefer_text(&output.stderr, &output.stdout)
        )));
    }
    parse_chat_id(&output.stdout)
        .or_else(|| parse_chat_id(&output.stderr))
        .ok_or_else(|| ProviderError::Process("create-chat 未返回 chatId".into()))
}

pub(crate) async fn run_command(
    bin: &Path,
    args: &[&str],
    cwd: Option<&Path>,
    extra_env: &[(String, String)],
    time_limit: Duration,
) -> Result<CommandOutput, ProviderError> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    configure_cmd(&mut cmd, extra_env);
    let mut child = cmd
        .spawn()
        .map_err(|err| ProviderError::Process(format!("启动 {} 失败: {err}", bin.display())))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_task = tokio::spawn(read_optional(stdout, CAPTURE_LIMIT));
    let err_task = tokio::spawn(read_optional(stderr, CAPTURE_LIMIT));
    let status = match tokio::time::timeout(time_limit, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            kill_child(&mut child).await;
            out_task.abort();
            err_task.abort();
            return Err(ProviderError::Process(format!(
                "等待 {} 失败: {err}",
                bin.display()
            )));
        }
        Err(_) => {
            kill_child(&mut child).await;
            out_task.abort();
            err_task.abort();
            return Err(ProviderError::Process(format!(
                "{} 执行超时",
                bin.display()
            )));
        }
    };
    Ok(CommandOutput {
        success: status.success(),
        stdout: join_text(out_task).await,
        stderr: join_text(err_task).await,
    })
}

pub(crate) async fn read_limited(mut reader: impl AsyncRead + Unpin, cap: usize) -> String {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        match reader.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(size) => {
                buf.extend_from_slice(&tmp[..size]);
                if buf.len() > cap {
                    let drop_count = buf.len() - cap;
                    buf.drain(0..drop_count);
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).trim().to_string()
}

fn unavailable() -> ProviderInfo {
    ProviderInfo {
        kind: ProviderKind::Cursor,
        label: "Cursor".into(),
        available: false,
        version: None,
        models: Vec::new(),
        default_model: Some("grok-4.7-medium".into()),
    }
}

fn first_file(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    for name in names {
        let candidate = dir.join(name);
        if is_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_file(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file(),
        Err(_) => false,
    }
}

fn augmented_path(extra: &[(String, String)]) -> Option<OsString> {
    let home = std::env::var_os("HOME")?;
    let local_bin = PathBuf::from(home).join(".local").join("bin");
    let base = extra
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var("PATH").ok());
    let mut parts = Vec::new();
    if let Some(base) = base.as_deref() {
        parts.extend(std::env::split_paths(base));
    }
    if !parts.iter().any(|part| part == &local_bin) {
        parts.insert(0, local_bin);
    }
    std::env::join_paths(parts).ok()
}

fn prefer_text(primary: &str, fallback: &str) -> String {
    let primary = primary.trim();
    if !primary.is_empty() {
        return truncate_chars(primary, 500);
    }
    let fallback = fallback.trim();
    if fallback.is_empty() {
        "无输出".into()
    } else {
        truncate_chars(fallback, 500)
    }
}

fn first_line(raw: &str) -> Option<String> {
    let cleaned = strip_noise(raw);
    let line = cleaned
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let text = truncate_chars(line, 120);
    if text.is_empty() { None } else { Some(text) }
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

async fn read_optional(pipe: Option<impl AsyncRead + Unpin>, cap: usize) -> String {
    match pipe {
        Some(reader) => read_limited(reader, cap).await,
        None => String::new(),
    }
}

async fn join_text(task: tokio::task::JoinHandle<String>) -> String {
    task.await.unwrap_or_default()
}

async fn kill_child(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

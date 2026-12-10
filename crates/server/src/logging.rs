//! 后台服务日志落盘与自动轮转（单文件上限 4MB，保留 1 份备份，并同步镜像到 stderr）。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

struct FileSink {
    path: PathBuf,
    backup: PathBuf,
    file: Option<File>,
    written: u64,
}

impl FileSink {
    fn open(dir: &Path) -> Self {
        let _ = crate::storage::secrets::ensure_private_dir(dir);
        let path = dir.join("server.log");
        let backup = dir.join("server.log.1");
        let (file, written) = open_append(&path);
        Self {
            path,
            backup,
            file,
            written,
        }
    }

    fn write_bytes(&mut self, buf: &[u8]) {
        if self.file.is_none() {
            let (file, written) = open_append(&self.path);
            self.file = file;
            self.written = written;
        }
        if self.written.saturating_add(buf.len() as u64) > MAX_LOG_BYTES {
            self.rotate();
        }
        if let Some(file) = self.file.as_mut() {
            if file.write_all(buf).is_ok() {
                self.written = self.written.saturating_add(buf.len() as u64);
            } else {
                self.file = None;
            }
        }
    }

    fn flush(&mut self) {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
    }

    fn rotate(&mut self) {
        self.file = None;
        let _ = fs::remove_file(&self.backup);
        let _ = fs::rename(&self.path, &self.backup);
        let (file, written) = open_append(&self.path);
        self.file = file;
        self.written = written;
    }
}

fn open_append(path: &Path) -> (Option<File>, u64) {
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => {
            let size = file.metadata().map(|m| m.len()).unwrap_or(0);
            (Some(file), size)
        }
        Err(_) => (None, 0),
    }
}

/// 同时写入轮转日志文件与标准错误流的 `MakeWriter`。
#[derive(Clone)]
struct RotatingLogMakeWriter {
    sink: Arc<Mutex<FileSink>>,
}

struct RotatingLogGuard {
    sink: Arc<Mutex<FileSink>>,
}

impl RotatingLogMakeWriter {
    fn new(data_dir: &Path) -> Self {
        Self {
            sink: Arc::new(Mutex::new(FileSink::open(data_dir))),
        }
    }
}

impl<'a> MakeWriter<'a> for RotatingLogMakeWriter {
    type Writer = RotatingLogGuard;

    fn make_writer(&'a self) -> Self::Writer {
        RotatingLogGuard {
            sink: Arc::clone(&self.sink),
        }
    }
}

impl Write for RotatingLogGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Ok(mut sink) = self.sink.lock() {
            sink.write_bytes(buf);
        }
        let _ = io::stderr().write_all(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Ok(mut sink) = self.sink.lock() {
            sink.flush();
        }
        let _ = io::stderr().flush();
        Ok(())
    }
}

/// 初始化全局结构化日志（落盘至 `<data_dir>/server.log` 并输出到 stderr）。
pub fn init_server_logging(data_dir: &Path) {
    let writer = RotatingLogMakeWriter::new(data_dir);
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_writer(writer)
        .try_init();
}

const MAX_LOG_TAIL_BYTES: u64 = 256 * 1024;

/// 只读读取 `<data_dir>/server.log` 末尾若干行（有界字节上限，供桌面与手机端直接排障）。
pub fn read_server_log_tail(
    data_dir: &Path,
    tail_lines: u32,
) -> Result<(String, String, bool, u64), String> {
    use std::io::{Read, Seek, SeekFrom};

    let path = data_dir.join("server.log");
    let path_str = path.display().to_string();
    let Ok(mut file) = fs::File::open(&path) else {
        return Ok((path_str, String::new(), false, 0));
    };
    let size_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut truncated = false;
    if size_bytes > MAX_LOG_TAIL_BYTES {
        truncated = true;
        let _ = file.seek(SeekFrom::End(-(MAX_LOG_TAIL_BYTES as i64)));
    }
    let mut buf = Vec::with_capacity(size_bytes.min(MAX_LOG_TAIL_BYTES) as usize);
    file.read_to_end(&mut buf)
        .map_err(|err| format!("读取日志文件失败: {err}"))?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated && let Some(pos) = text.find('\n') {
        // 跳过字节截断后残缺的首行，保证每行日志完整可读。
        text = text[pos + 1..].to_owned();
    }
    let max_lines = tail_lines.clamp(20, 2000) as usize;
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > max_lines {
        truncated = true;
        text = lines[lines.len() - max_lines..].join("\n");
    }
    Ok((path_str, text, truncated, size_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_log_file_when_exceeding_limit() -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("mesh-log-test-{}", uuid::Uuid::new_v4()));
        let mut sink = FileSink::open(&dir);
        sink.written = MAX_LOG_BYTES;
        sink.write_bytes(b"first line\n");
        sink.flush();
        assert!(dir.join("server.log").exists());
        assert!(dir.join("server.log.1").exists());
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}

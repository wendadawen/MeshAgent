//! 后台服务日志落盘与自动轮转（单文件上限 4MB，保留 1 份备份，并同步镜像到 stderr）。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

use crate::fs_util::{
    apply_no_follow_nonblock, ensure_private_dir, open_regular_readonly, same_file_identity,
    tighten_open_file, verify_single_hardlink, verify_single_link_regular_or_missing,
};

const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
const WRITE_ERROR_COOLDOWN: Duration = Duration::from_secs(5);
const WRITE_WARN_INTERVAL: Duration = Duration::from_secs(30);

static LOG_SINK: OnceLock<Arc<Mutex<Option<FileSink>>>> = OnceLock::new();

struct FileSink {
    dir: PathBuf,
    path: PathBuf,
    backup: PathBuf,
    file: Option<File>,
    written: u64,
    retry_after: Option<Instant>,
    last_warn_at: Option<Instant>,
}

impl FileSink {
    fn open(dir: &Path) -> Self {
        let path = dir.join("server.log");
        let backup = dir.join("server.log.1");
        let now = Instant::now();
        let (file, written, retry_after, last_warn_at) =
            match ensure_private_dir(dir).and_then(|()| open_append(&path)) {
                Ok((file, written)) => (file, written, None, None),
                Err(err) => {
                    let _ = writeln!(
                        io::stderr(),
                        "mesh-server 警告：无法打开日志文件 {}（后续日志仅输出到 stderr）: {err}",
                        path.display()
                    );
                    (None, 0, Some(now + WRITE_ERROR_COOLDOWN), Some(now))
                }
            };
        Self {
            dir: dir.to_path_buf(),
            path,
            backup,
            file,
            written,
            retry_after,
            last_warn_at,
        }
    }

    fn note_error(&mut self, err: io::Error) -> io::Error {
        self.retry_after = Some(Instant::now() + WRITE_ERROR_COOLDOWN);
        err
    }

    fn warn_write_error_rate_limited(&mut self, err: &io::Error) {
        if err.kind() == io::ErrorKind::WouldBlock {
            return;
        }
        let now = Instant::now();
        if self
            .last_warn_at
            .is_none_or(|prev| now.duration_since(prev) >= WRITE_WARN_INTERVAL)
        {
            self.last_warn_at = Some(now);
            let _ = writeln!(
                io::stderr(),
                "mesh-server 警告：写入日志文件 {} 失败（将在 {} 秒后重试）: {err}",
                self.path.display(),
                WRITE_ERROR_COOLDOWN.as_secs()
            );
        }
    }

    fn write_bytes(&mut self, buf: &[u8]) -> io::Result<()> {
        const MARK: &[u8] = b"...[truncated]\n";
        let oversized = buf.len() as u64 > MAX_LOG_BYTES;
        let (body, suffix) = if oversized {
            let mut end = MAX_LOG_BYTES as usize - MARK.len();
            // 不在 UTF-8 延续字节中间裁切。
            while end > 0 && (buf[end] & 0xc0) == 0x80 {
                end -= 1;
            }
            (&buf[..end], MARK)
        } else {
            (buf, &[][..])
        };
        let len = (body.len() + suffix.len()) as u64;
        if self.file.is_none() {
            if self.retry_after.is_some_and(|at| Instant::now() < at) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "日志写入处于退避冷却期",
                ));
            }
            ensure_private_dir(&self.dir).map_err(|e| self.note_error(e))?;
            (self.file, self.written) = open_append(&self.path).map_err(|e| self.note_error(e))?;
        }
        if self.written.saturating_add(len) > MAX_LOG_BYTES {
            self.rotate().map_err(|e| self.note_error(e))?;
        }
        if let Some(file) = self.file.as_mut() {
            if let Err(err) = file.write_all(body).and_then(|()| file.write_all(suffix)) {
                self.file = None;
                return Err(self.note_error(err));
            }
            self.written += len;
            self.retry_after = None;
        }
        Ok(())
    }

    fn flush(&mut self) {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        ensure_private_dir(&self.dir)?;
        // 先同时校验备份与当前文件均非软链/目录/多硬链，再直接原子 rename 替换，绝不先删旧备份。
        verify_single_link_regular_or_missing(&self.backup)?;
        if verify_single_link_regular_or_missing(&self.path)? {
            fs::rename(&self.path, &self.backup)?;
        }
        (self.file, self.written) = open_append(&self.path)?;
        self.retry_after = None;
        Ok(())
    }
}

fn open_append(path: &Path) -> io::Result<(Option<File>, u64)> {
    let before = match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("路径为符号链接或非普通文件: {}", path.display()),
                ));
            }
            verify_single_hardlink(&meta, path)?;
            Some(meta)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    apply_no_follow_nonblock(&mut options);
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "日志路径不是普通文件",
        ));
    }
    verify_single_hardlink(&meta, path)?;
    if let Some(prev) = before.as_ref()
        && !same_file_identity(prev, &meta)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "打开期间日志文件身份发生变化",
        ));
    }
    tighten_open_file(&file)?;
    Ok((Some(file), meta.len()))
}

/// 同时写入轮转日志文件（可选挂载）与标准错误流的 `MakeWriter`。
#[derive(Clone)]
struct RotatingLogMakeWriter {
    sink: Arc<Mutex<Option<FileSink>>>,
}

struct RotatingLogGuard {
    sink: Arc<Mutex<Option<FileSink>>>,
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
        let mut guard = crate::util::lock_unpoisoned(&self.sink);
        if let Some(sink) = guard.as_mut()
            && let Err(err) = sink.write_bytes(buf)
        {
            sink.warn_write_error_rate_limited(&err);
        }
        drop(guard);
        let _ = io::stderr().write_all(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = crate::util::lock_unpoisoned(&self.sink);
        if let Some(sink) = guard.as_mut() {
            sink.flush();
        }
        drop(guard);
        let _ = io::stderr().flush();
        Ok(())
    }
}

/// 仅初始化 stderr 结构化日志，待获取数据目录独占锁后再调用 [`attach_log_file`] 挂载落盘文件。
pub fn init_stderr_logging() {
    let sink = Arc::clone(LOG_SINK.get_or_init(|| Arc::new(Mutex::new(None))));
    let writer = RotatingLogMakeWriter { sink };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_writer(writer)
        .try_init();
}

/// 将 `<data_dir>/server.log` 挂载到已初始化的全局日志写入器（未调用 `init_stderr_logging` 时为空操作）。
pub fn attach_log_file(data_dir: &Path) {
    if let Some(sink) = LOG_SINK.get() {
        *crate::util::lock_unpoisoned(sink) = Some(FileSink::open(data_dir));
    }
}

fn detach_sink_if_matching(slot: &Mutex<Option<FileSink>>, expected_dir: &Path) -> bool {
    let mut guard = crate::util::lock_unpoisoned(slot);
    if guard
        .as_ref()
        .is_some_and(|file_sink| file_sink.dir == expected_dir)
        && let Some(mut file_sink) = guard.take()
    {
        file_sink.flush();
        return true;
    }
    false
}

/// 停机或启动回滚释放数据目录独占锁前，仅在当前挂接目录匹配 `expected_dir` 时冲刷并摘除日志文件句柄。
pub(crate) fn detach_log_file(expected_dir: &Path) {
    if let Some(sink) = LOG_SINK.get() {
        detach_sink_if_matching(sink, expected_dir);
    }
}

#[cfg(test)]
pub(crate) fn is_log_attached_for(expected_dir: &Path) -> bool {
    LOG_SINK.get().is_some_and(|sink| {
        crate::util::lock_unpoisoned(sink)
            .as_ref()
            .is_some_and(|s| s.dir == expected_dir)
    })
}

const MAX_LOG_TAIL_BYTES: u64 = 256 * 1024;

/// 读取单个日志文件末尾至多 `budget` 字节；返回 `(文本, 是否发生字节截断, 文件总大小)`。
fn read_tail_chunk(path: &Path, budget: u64) -> Result<(String, bool, u64), String> {
    use std::io::{Read, Seek, SeekFrom};

    let read_err = |err: io::Error| format!("读取日志文件失败: {err}");
    let mut file = match open_regular_readonly(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok((String::new(), false, 0));
        }
        Err(err) => return Err(read_err(err)),
    };
    let size_bytes = file.metadata().map_err(read_err)?.len();
    if budget == 0 || size_bytes == 0 {
        return Ok((String::new(), size_bytes > 0, size_bytes));
    }
    let truncated = size_bytes > budget;
    let seek_back = if truncated {
        (budget + 1).min(size_bytes)
    } else {
        size_bytes
    };
    if truncated {
        file.seek(SeekFrom::End(-(seek_back as i64)))
            .map_err(read_err)?;
    }
    let mut buf = Vec::with_capacity(seek_back as usize);
    file.take(seek_back)
        .read_to_end(&mut buf)
        .map_err(read_err)?;
    let slice = if truncated {
        // 多读 1 字节判断边界：若恰好位于换行后，则首行完整不得丢弃。
        let started_after_nl = buf.first() == Some(&b'\n');
        let body = if buf.len() > 1 { &buf[1..] } else { &buf[..] };
        if started_after_nl {
            align_utf8_tail_start(body)
        } else if let Some(pos) = body.iter().position(|&b| b == b'\n')
            && pos + 1 < body.len()
        {
            align_utf8_tail_start(&body[pos + 1..])
        } else {
            // 超长单行（含尾部 `\n`）保留末尾 UTF-8 对齐片段，避免返回空串。
            align_utf8_tail_start(body)
        }
    } else {
        &buf[..]
    };
    Ok((
        String::from_utf8_lossy(slice).into_owned(),
        truncated,
        size_bytes,
    ))
}

fn align_utf8_tail_start(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
        start += 1;
    }
    &bytes[start..]
}

/// 只读读取 `<data_dir>/server.log`（不足时衔接 `server.log.1`）末尾若干行。
pub fn read_server_log_tail(
    data_dir: &Path,
    tail_lines: u32,
) -> Result<(String, String, bool, u64), String> {
    let path = data_dir.join("server.log");
    let backup = data_dir.join("server.log.1");
    let path_str = path.display().to_string();
    let read_err = |err: io::Error| format!("读取日志文件失败: {err}");
    match fs::symlink_metadata(data_dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) => return Err("日志目录为符号链接或非目录".into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok((path_str, String::new(), false, 0));
        }
        Err(err) => return Err(read_err(err)),
    }
    if tail_lines == 0 {
        let size_bytes = match open_regular_readonly(&path) {
            Ok(file) => file.metadata().map_err(read_err)?.len(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => 0,
            Err(err) => return Err(read_err(err)),
        };
        return Ok((path_str, String::new(), size_bytes > 0, size_bytes));
    }
    let max_lines = tail_lines.clamp(1, 2000) as usize;
    let (current_text, mut truncated, current_size) = read_tail_chunk(&path, MAX_LOG_TAIL_BYTES)?;
    let mut current_lines: Vec<&str> = current_text.lines().collect();
    // `read_tail_chunk` 已将 `NotFound` 归为空结果，其余错误均为真实 IO 或安全异常，必须显式上抛。
    let (backup_text, backup_size) = if !truncated && current_lines.len() < max_lines {
        let remaining_budget = MAX_LOG_TAIL_BYTES.saturating_sub(current_text.len() as u64);
        let (text, backup_trunc, size) = read_tail_chunk(&backup, remaining_budget)?;
        truncated |= backup_trunc;
        (text, size)
    } else {
        (String::new(), 0)
    };
    let size_bytes = current_size.saturating_add(backup_size);
    if !backup_text.is_empty() {
        let mut combined: Vec<&str> = backup_text.lines().collect();
        combined.append(&mut current_lines);
        if combined.len() > max_lines {
            truncated = true;
            let text = combined[combined.len() - max_lines..].join("\n");
            return Ok((path_str, text, truncated, size_bytes));
        }
        return Ok((path_str, combined.join("\n"), truncated, size_bytes));
    }
    let text = if current_lines.len() > max_lines {
        truncated = true;
        current_lines[current_lines.len() - max_lines..].join("\n")
    } else {
        current_text
    };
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
        sink.write_bytes(b"first line\n").unwrap();
        sink.flush();
        assert!(dir.join("server.log").exists());
        assert!(dir.join("server.log.1").exists());
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn missing_log_is_empty_but_non_file_is_an_error() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        assert!(read_server_log_tail(&dir, 20).unwrap().1.is_empty());
        fs::create_dir_all(dir.join("server.log")).unwrap();
        assert!(read_server_log_tail(&dir, 20).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_utf8_is_bounded_and_failed_rotation_never_appends() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut sink = FileSink::open(&dir);
        sink.write_bytes("测".repeat(MAX_LOG_BYTES as usize / 3 + 1).as_bytes())
            .unwrap();
        let text = fs::read_to_string(&sink.path).unwrap();
        assert!(text.len() as u64 <= MAX_LOG_BYTES);
        assert!(text.ends_with("[truncated]\n"));
        fs::create_dir(&sink.backup).unwrap();
        for _ in 0..2 {
            assert!(sink.write_bytes(b"must not append").is_err());
        }
        assert_eq!(fs::metadata(&sink.path).unwrap().len(), text.len() as u64);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn enforces_0600_and_rejects_symlinks_across_read_append_and_rotate() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = std::env::temp_dir().join(format!("mesh-log-sec-{}", uuid::Uuid::new_v4()));
        let mut sink = FileSink::open(&dir);
        sink.write_bytes(b"hello\n").unwrap();
        let mode = fs::symlink_metadata(&sink.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        // 备份为软链时拒绝轮转删除。
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"secret").unwrap();
        symlink(&victim, &sink.backup).unwrap();
        sink.written = MAX_LOG_BYTES;
        assert!(sink.write_bytes(b"trigger rotate\n").is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"secret");
        fs::remove_file(&sink.backup).unwrap();

        // 日志本身为软链时拒绝读尾、追加与轮转。
        fs::remove_file(&sink.path).unwrap();
        symlink(&victim, &sink.path).unwrap();
        assert!(read_server_log_tail(&dir, 20).is_err());
        assert!(open_append(&sink.path).is_err());
        assert!(sink.rotate().is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"secret");

        // 数据目录本身为软链时拒绝读取日志。
        let dir_link =
            std::env::temp_dir().join(format!("mesh-log-dirlink-{}", uuid::Uuid::new_v4()));
        symlink(&dir, &dir_link).unwrap();
        assert!(read_server_log_tail(&dir_link, 20).is_err());
        let _ = fs::remove_file(&dir_link);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detach_only_removes_matching_data_dir_sink() {
        let dir_a = std::env::temp_dir().join(format!("mesh-log-a-{}", uuid::Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("mesh-log-b-{}", uuid::Uuid::new_v4()));
        let slot = Mutex::new(Some(FileSink::open(&dir_a)));

        assert!(!detach_sink_if_matching(&slot, &dir_b));
        assert!(slot.lock().unwrap().is_some());

        assert!(detach_sink_if_matching(&slot, &dir_a));
        assert!(slot.lock().unwrap().is_none());

        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_hardlinked_server_log_without_reading_chmod_or_appending() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("mesh-log-hl-{}", uuid::Uuid::new_v4()));
        ensure_private_dir(&dir).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"sensitive-victim-data\n").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();

        let log_path = dir.join("server.log");
        fs::hard_link(&victim, &log_path).unwrap();

        assert!(read_server_log_tail(&dir, 20).is_err());
        assert!(open_append(&log_path).is_err());

        let mut sink = FileSink::open(&dir);
        assert!(sink.file.is_none());
        assert!(sink.write_bytes(b"polluted log line\n").is_err());
        assert!(sink.rotate().is_err());

        assert_eq!(fs::read(&victim).unwrap(), b"sensitive-victim-data\n");
        let mode = fs::symlink_metadata(&victim).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_server_log_tail_handles_small_count_oversized_line_utf8_and_backup() {
        let dir = std::env::temp_dir().join(format!("mesh-log-tail-{}", uuid::Uuid::new_v4()));
        ensure_private_dir(&dir).unwrap();

        // 1. 请求 5 行不得被钳制放大为 20 行（V50-574）。
        let mut backup = String::new();
        for i in 1..=10 {
            backup.push_str(&format!("old-{i}\n"));
        }
        fs::write(dir.join("server.log.1"), backup).unwrap();
        fs::write(dir.join("server.log"), "new-1\nnew-2\n").unwrap();
        let (_, text, _, _) = read_server_log_tail(&dir, 5).unwrap();
        let got: Vec<&str> = text.lines().collect();
        assert_eq!(got, vec!["old-8", "old-9", "old-10", "new-1", "new-2"]);

        // 2. >256KB 单行带尾 `\n` 不得返回空串且无 U+FFFD 乱码（V50-570）。
        let mut single = "汉".repeat((MAX_LOG_TAIL_BYTES as usize / 3) + 100);
        single.push('\n');
        fs::write(dir.join("server.log"), single).unwrap();
        let (_, tail, truncated, _) = read_server_log_tail(&dir, 10).unwrap();
        assert!(truncated);
        assert!(!tail.is_empty());
        assert!(!tail.contains('\u{FFFD}'));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rotate_preserves_backup_on_bad_path_cooldowns_errors_and_tail_counts_backup() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("mesh-log-hard-{}", uuid::Uuid::new_v4()));
        ensure_private_dir(&dir).unwrap();
        let backup = dir.join("server.log.1");
        fs::write(&backup, b"old-backup\n").unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"secret\n").unwrap();
        symlink(&victim, dir.join("server.log")).unwrap();

        let mut sink = FileSink::open(&dir);
        assert!(sink.retry_after.is_some());
        assert_eq!(
            sink.write_bytes(b"cooldown\n").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // 当前日志为软链时，轮转不得先删旧备份。
        assert!(sink.rotate().is_err());
        assert_eq!(fs::read(&backup).unwrap(), b"old-backup\n");
        // 读取日志尾遇软链备份（非 NotFound）必须显式报错。
        fs::remove_file(dir.join("server.log")).unwrap();
        fs::write(dir.join("server.log"), b"cur\n").unwrap();
        let (_, _, _, total) = read_server_log_tail(&dir, 10).unwrap();
        assert_eq!(total, 4 + 11);
        fs::remove_file(&backup).unwrap();
        symlink(&victim, &backup).unwrap();
        assert!(read_server_log_tail(&dir, 10).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}

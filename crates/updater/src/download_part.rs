//! 断点续传分片：同一个 `.part` 跨下载源累积写入，换源只补缺失字节，收齐后整包校验再交付。

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::util::sync_parent_dir;
use reqwest::header::CONTENT_RANGE;
use reqwest::{Response, StatusCode};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::download_race::{LowSpeedPolicy, LowSpeedWatch};
use crate::http::DOWNLOAD_READ_TIMEOUT;
use crate::util::download_progress_pct;
use crate::verify::verify_file_sha256;

/// 连接失败或中断时的界面文案（底层原因只写日志，避免暴露镜像域名与英文报错）。
pub(crate) const INTERRUPTED_MSG: &str = "下载连接中断，请检查网络后重试";

/// 临时 `.part` 分片文件 RAII 清理守卫：下载 Future 被取消或异常退出时自动删除残片。
pub(crate) struct PartFileGuard {
    path: PathBuf,
    armed: bool,
}

impl PartFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 整包校验方式（SHA-256 或 minisign 预哈希签名）。
#[derive(Clone, Copy)]
pub(crate) enum DownloadVerifier<'a> {
    Sha256(&'a str),
    #[cfg(feature = "desktop")]
    Minisign {
        pubkey_base64: &'a str,
        signature_raw: &'a str,
    },
}

/// 单个安装包下载的安全边界配置。
#[derive(Clone, Copy)]
pub(crate) struct StreamPartSpec {
    pub(crate) expected_size: Option<u64>,
    pub(crate) max_bytes: u64,
    /// 整次下载（含全部换源与续传）的总时长上限。
    pub(crate) max_duration: Duration,
}

/// 续传位置：已落盘字节数与已知的整包大小。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ResumePoint {
    pub(crate) offset: u64,
    pub(crate) total: Option<u64>,
}

/// 分片写入失败分类，决定保留已下字节续传、丢弃重下还是直接终止。
#[derive(Debug)]
pub(crate) enum PartError {
    /// 连接中断：已写入字节有效，可换源续传。
    Interrupted(String),
    /// 持续低速：已写入字节有效，应重新测速选源。
    Slow(String),
    /// 内容与清单不符：已写入字节不可信。
    Corrupt(String),
    /// 本机磁盘错误或总时长耗尽：换源无意义。
    Fatal(String),
}

/// 竞速胜出并已打开的下载流：携带竞速期已收字节与原 HTTP 连接。
pub(crate) struct OpenDownload {
    pub(crate) idx: usize,
    pub(crate) head: ResponseHead,
    pub(crate) buffered: Vec<u8>,
    pub(crate) remaining: Option<Response>,
}

/// 仅清单大小具有权威性。每次重新取整包时按新响应估算长度。
pub(crate) struct ResponseHead {
    pub(crate) start: u64,
    pub(crate) total: Option<u64>,
    pub(crate) end: Option<u64>,
}

fn parse_content_range(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let (range, total) = raw.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let total = match total {
        "*" => None,
        n => Some(n.parse().ok()?),
    };
    let end = end.parse::<u64>().ok()?.checked_add(1)?;
    Some((start.parse().ok()?, end, total))
}

pub(crate) fn validate_response_head(
    resp: &Response,
    spec: StreamPartSpec,
    resume: ResumePoint,
) -> Result<ResponseHead, String> {
    let (start, end, declared) = match resp.status() {
        StatusCode::OK => (0, None, resp.content_length()),
        StatusCode::PARTIAL_CONTENT if resume.offset > 0 => {
            let (start, end, declared) = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .ok_or("下载源返回的续传范围无效")?;
            if start != resume.offset
                || end <= start
                || resp.content_length().is_some_and(|len| len != end - start)
            {
                return Err("下载源返回的续传范围与实际长度不一致".into());
            }
            (start, Some(end), declared)
        }
        status => return Err(format!("下载源返回 HTTP {}", status.as_u16())),
    };
    if declared == Some(0) {
        return Err("下载的安装包内容为空".into());
    }
    if let (Some(expected), Some(len)) = (spec.expected_size, declared)
        && len != expected
    {
        return Err(format!(
            "安装包大小与签名清单不匹配（预期 {expected} 字节，响应 {len} 字节）"
        ));
    }
    let total = spec
        .expected_size
        .or(declared)
        .or_else(|| if start > 0 { resume.total } else { None });
    if total.is_some_and(|t| t > spec.max_bytes) {
        return Err("安装包超出安全大小上限".into());
    }
    if end.is_some_and(|n| n > total.unwrap_or(spec.max_bytes)) {
        return Err("续传范围超出安装包大小".into());
    }
    Ok(ResponseHead {
        start,
        total,
        end: end.or(total),
    })
}

/// 跨下载源复用的分片写入器。
pub(crate) struct PartWriter {
    file: tokio::fs::File,
    guard: PartFileGuard,
    spec: StreamPartSpec,
    resume: ResumePoint,
}

impl PartWriter {
    pub(crate) async fn create(path: &Path, spec: StreamPartSpec) -> Result<Self, String> {
        let path = path.to_owned();
        // 独占创建和取得清理权在同一任务完成，等待者取消也会析构返回值。
        tokio::task::spawn_blocking(move || {
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let file = opts
                .open(&path)
                .map_err(|err| format!("创建临时安装包失败: {err}"))?;
            Ok(Self {
                file: tokio::fs::File::from_std(file),
                guard: PartFileGuard::new(path),
                spec,
                resume: ResumePoint {
                    offset: 0,
                    total: spec.expected_size,
                },
            })
        })
        .await
        .map_err(|err| format!("创建临时安装包异常: {err}"))?
    }

    pub(crate) async fn commit(self, path: &Path) -> Result<(), String> {
        drop(self.file);
        let mut guard = self.guard;
        let dest = path.to_owned();
        tokio::task::spawn_blocking(move || {
            std::fs::rename(&guard.path, dest)?;
            guard.disarm();
            Ok::<_, std::io::Error>(())
        })
        .await
        .map_err(|e| format!("提交安装包异常: {e}"))?
        .map_err(|e| format!("落盘安装包失败: {e}"))?;
        sync_parent_dir(path).await;
        Ok(())
    }

    pub(crate) fn resume_point(&self) -> ResumePoint {
        self.resume
    }

    /// 丢弃不可信内容，从零重新下载。
    pub(crate) async fn reset(&mut self) -> Result<(), String> {
        let res = async {
            self.file.flush().await?;
            self.file.set_len(0).await?;
            self.file.rewind().await
        }
        .await;
        res.map_err(|err| format!("重置临时安装包失败: {err}"))?;
        self.resume = ResumePoint {
            offset: 0,
            total: self.spec.expected_size,
        };
        Ok(())
    }

    fn is_complete(&self) -> bool {
        self.resume.total == Some(self.resume.offset)
    }

    async fn write(
        &mut self,
        bytes: &[u8],
        on_progress: &mut impl FnMut(u64),
    ) -> Result<(), PartError> {
        let next = self.resume.offset.saturating_add(bytes.len() as u64);
        if next > self.resume.total.unwrap_or(self.spec.max_bytes) {
            return Err(PartError::Corrupt("安装包大小超出签名清单预期".into()));
        }
        self.file
            .write_all(bytes)
            .await
            .map_err(|err| PartError::Fatal(format!("写入临时安装包失败: {err}")))?;
        self.resume.offset = next;
        // 传输阶段进度上限锁在 99%，留待校验与原子落盘完成后再上报 100%。
        if let Some(pct) = download_progress_pct(next, self.resume.total.unwrap_or(0))
            && pct > 0
        {
            on_progress(pct.min(99));
        }
        Ok(())
    }

    /// 接收一条已打开的下载流直至收齐；中断或低速时保留已写入字节供续传。
    pub(crate) async fn append(
        &mut self,
        open: OpenDownload,
        low_speed: Option<LowSpeedPolicy>,
        on_progress: &mut impl FnMut(u64),
    ) -> Result<(), PartError> {
        let head = open.head;
        // 200 的旧前缀在胜出后流式跳过，持续收包时不占用响应头等待时间。
        let mut skip = self.resume.offset - head.start;
        self.resume.total = head.total;
        let mut watch = None;
        let mut stream = open.remaining;
        let mut first = Some(open.buffered);
        loop {
            let chunk;
            let buffered;
            let bytes: &[u8] = if let Some(buf) = first.take() {
                buffered = buf;
                &buffered
            } else {
                let Some(resp) = stream.as_mut() else { break };
                let step = watch
                    .as_ref()
                    .map_or(DOWNLOAD_READ_TIMEOUT, |w: &LowSpeedWatch| {
                        DOWNLOAD_READ_TIMEOUT.min(w.stall_timeout())
                    });
                let Some(data) = tokio::time::timeout(step, resp.chunk())
                    .await
                    .map_err(|_| PartError::Interrupted("读取安装包分块超时".into()))?
                    .map_err(|err| {
                        tracing::debug!(error = %err, "更新下载流中断");
                        PartError::Interrupted(INTERRUPTED_MSG.into())
                    })?
                else {
                    break;
                };
                chunk = data;
                &chunk
            };
            let drop_len = skip.min(bytes.len() as u64);
            skip -= drop_len;
            let bytes = &bytes[usize::try_from(drop_len).unwrap_or(bytes.len())..];
            if bytes.is_empty() {
                continue;
            }
            if head
                .end
                .is_some_and(|end| self.resume.offset + bytes.len() as u64 > end)
            {
                return Err(PartError::Corrupt("续传内容超出声明范围".into()));
            }
            self.write(bytes, on_progress).await?;
            if self.is_complete() {
                return Ok(());
            }
            if head.end == Some(self.resume.offset) {
                break;
            }
            if let Some(watch) = watch.as_mut() {
                watch.record(bytes.len() as u64).map_err(PartError::Slow)?;
            } else {
                watch = low_speed.map(LowSpeedWatch::new);
            }
        }
        if skip != 0 || head.end.is_some_and(|end| self.resume.offset != end) {
            return Err(PartError::Interrupted("安装包下载不完整".into()));
        }
        match self.resume {
            ResumePoint { offset: 0, .. } => {
                Err(PartError::Interrupted("下载的安装包内容为空".into()))
            }
            ResumePoint {
                offset,
                total: Some(total),
            } if offset != total => Err(PartError::Interrupted(format!(
                "安装包下载不完整（预期 {total} 字节，实际 {offset} 字节）"
            ))),
            _ => Ok(()),
        }
    }

    /// 刷盘后对同一文件句柄做整包校验。
    pub(crate) async fn verify(&mut self, verifier: DownloadVerifier<'_>) -> Result<(), PartError> {
        let synced = async {
            self.file.flush().await?;
            self.file.sync_all().await?;
            self.file.rewind().await
        }
        .await;
        synced.map_err(|err| PartError::Fatal(format!("同步临时安装包失败: {err}")))?;
        match verifier {
            DownloadVerifier::Sha256(expected) => {
                if verify_file_sha256(&mut self.file, expected).await {
                    Ok(())
                } else {
                    Err(PartError::Corrupt(
                        "安装包完整性校验失败（SHA-256 不匹配）".into(),
                    ))
                }
            }
            #[cfg(feature = "desktop")]
            DownloadVerifier::Minisign {
                pubkey_base64,
                signature_raw,
            } => crate::verify::verify_file_minisign(&mut self.file, pubkey_base64, signature_raw)
                .await
                .map_err(PartError::Corrupt),
        }
    }
}

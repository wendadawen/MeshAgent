//! 待核销配对码队列与首次永久配对码代次隔离（防止并发写库失败回滚复活已作废的 `i64::MAX` 配对码）。

use std::collections::VecDeque;
use std::io::Read as _;
use std::path::Path;

use mesh_transport::NoiseKeypair;

use crate::ServerError;
use crate::fs_util::{
    ensure_private_dir, open_regular_readonly, tighten_open_file, write_private_atomic_mkdir,
};

pub(super) const PAIRING_LIMIT: usize = 16;
#[cfg(test)]
pub(super) const NOISE_KEY_REL_PATH: &str = "secrets/noise.key";
#[cfg(not(test))]
const NOISE_KEY_REL_PATH: &str = "secrets/noise.key";
const MAX_NOISE_KEY_BYTES: u64 = 4096;

pub(super) struct PendingCode {
    pub(super) secret: String,
    pub(super) expires_at: i64,
    /// 一次性配对码使用单调时钟作为 Hub 侧权威过期判据（仅首次永久码为 `None`），免疫系统墙钟回拨。
    pub(super) monotonic_deadline: Option<tokio::time::Instant>,
    pub(super) first_code_epoch: u64,
}

impl PendingCode {
    /// 一次性配对码同时校验单调时钟与墙钟（防回拨与睡眠停钟双兜底），仅首次永久码为 `None`。
    pub(super) fn is_expired(&self, now_wall: i64, now_mono: tokio::time::Instant) -> bool {
        match self.monotonic_deadline {
            Some(deadline) => now_mono >= deadline || self.expires_at <= now_wall,
            None => self.expires_at <= now_wall,
        }
    }
}

#[derive(Default)]
pub(super) struct PendingCodes {
    pub(super) queue: VecDeque<PendingCode>,
    pub(super) first_code_epoch: u64,
}

impl PendingCodes {
    pub(super) fn void_first_codes(&mut self) {
        self.first_code_epoch = self.first_code_epoch.wrapping_add(1);
        self.queue.retain(|item| item.expires_at != i64::MAX);
    }

    pub(super) fn rollback(
        &mut self,
        consumed: PendingCode,
        now_wall: i64,
        now_mono: tokio::time::Instant,
        has_links: bool,
    ) -> bool {
        if consumed.is_expired(now_wall, now_mono) || self.queue.len() >= PAIRING_LIMIT {
            return false;
        }
        if consumed.expires_at == i64::MAX
            && (has_links || self.first_code_epoch != consumed.first_code_epoch)
        {
            return false;
        }
        self.queue.push_front(consumed);
        true
    }
}

pub(crate) fn has_forbidden_name_char(name: &str) -> bool {
    name.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '\u{00AD}'
                    | '\u{061C}'
                    | '\u{115F}'
                    | '\u{1160}'
                    | '\u{17B4}'
                    | '\u{17B5}'
                    | '\u{180E}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{3164}'
                    | '\u{FEFF}'
                    | '\u{FFA0}'
            )
    })
}

pub(super) fn fs_err(err: std::io::Error) -> ServerError {
    ServerError::Storage(format!("私有文件读写失败: {err}"))
}

/// 从 `secrets/noise.key` (`0o600`) 读取或首次生成静态 Noise 私钥。
pub(super) fn load_or_create_keypair(data_dir: &Path) -> Result<NoiseKeypair, ServerError> {
    let key_path = data_dir.join(NOISE_KEY_REL_PATH);
    if let Some(parent) = key_path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent).map_err(fs_err)?;
    }
    match open_regular_readonly(&key_path) {
        Ok(file) => {
            let meta = file.metadata().map_err(fs_err)?;
            if meta.len() > MAX_NOISE_KEY_BYTES {
                return Err(ServerError::Runtime(
                    "Hub Noise 私钥文件超出大小上限".into(),
                ));
            }
            tighten_open_file(&file).map_err(fs_err)?;
            let mut raw = String::new();
            file.take(MAX_NOISE_KEY_BYTES + 1)
                .read_to_string(&mut raw)
                .map_err(fs_err)?;
            if raw.len() as u64 > MAX_NOISE_KEY_BYTES {
                return Err(ServerError::Runtime(
                    "Hub Noise 私钥文件超出大小上限".into(),
                ));
            }
            if raw.trim().is_empty() {
                return Err(ServerError::Runtime("Hub Noise 私钥文件为空".into()));
            }
            NoiseKeypair::from_private_base64(&raw)
                .map_err(|err| ServerError::Runtime(err.to_string()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let kp = NoiseKeypair::generate().map_err(|e| ServerError::Runtime(e.to_string()))?;
            write_private_atomic_mkdir(&key_path, kp.private_base64().as_bytes())
                .map_err(fs_err)?;
            Ok(kp)
        }
        Err(err) => Err(ServerError::Runtime(format!(
            "读取 Hub Noise 私钥失败: {err}"
        ))),
    }
}

/// 安静清理首次配对码文件（不存在时视为成功）。
pub(super) fn remove_quietly(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("清理首次配对码文件失败: {err}");
    }
}

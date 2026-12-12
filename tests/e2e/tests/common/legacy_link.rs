#![allow(dead_code)]

//! E2E 复用辅助：在临时 Hub SQLite 库中构造历史遗留 `Write` Link 凭证，不改动任何生产鉴权边界。

use std::fmt::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use mesh_connector::{HubEvent, HubPool};
use mesh_protocol::{LinkInfo, LinkLevel};
use mesh_server::storage::{SqliteStore, Store, StoredLink};
use tokio::sync::broadcast;

use super::connect;

/// 向临时测试 Hub 数据目录写入一条历史遗留 `Write` Link 凭证并返回 `(LinkInfo, 明文 token)`。
pub async fn seed_legacy_write_link(
    data_dir: &Path,
    link_name: &str,
) -> Result<(LinkInfo, String), String> {
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| format!("读取测试时钟失败: {err}"))?
        .as_millis() as i64;
    let info = LinkInfo {
        id: uuid::Uuid::new_v4().to_string(),
        name: link_name.to_owned(),
        level: LinkLevel::Write,
        paired_at: now_ms,
        last_seen_at: now_ms,
    };
    let store = SqliteStore::open(data_dir)
        .await
        .map_err(|err| format!("打开临时 Hub 数据库失败: {err}"))?;
    store
        .save_link(&StoredLink {
            info: info.clone(),
            token_hash: sha256_hex(token.as_bytes()),
        })
        .await
        .map_err(|err| format!("写入历史 Write Link 失败: {err}"))?;
    Ok((info, token))
}

/// 在临时测试 Hub 库中注入历史 `Write` Link 并以该凭证建立连接。
pub async fn connect_legacy_write_link(
    data_dir: &Path,
    ws_url: &str,
    pub_key: &str,
    hub_id: &str,
    link_name: &str,
) -> Result<(LinkInfo, String, HubPool, broadcast::Receiver<HubEvent>), String> {
    let (info, token) = seed_legacy_write_link(data_dir, link_name).await?;
    let (pool, events) = connect(ws_url, pub_key, Some(&token), hub_id).await?;
    Ok((info, token, pool, events))
}

/// 最小纯 Rust FIPS 180-4 SHA-256 十六进制摘要（仅测试辅助使用，避免引入额外 dev 依赖）。
fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = input.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let delta = [a, b, c, d, e, f, g, h];
        for (slot, add) in state.iter_mut().zip(delta) {
            *slot = slot.wrapping_add(add);
        }
    }

    let mut out = String::with_capacity(64);
    for word in state {
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

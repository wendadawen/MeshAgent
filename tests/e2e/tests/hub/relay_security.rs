//! 端到端回归：中继 URL 劫持拦截与浏览器伪造 `Origin` 拒绝。
//!
//! 覆盖：
//! - 经真实 `mesh-server` 网关 `UpdateHubSettings`、`HubClient::update_hub_network` 与
//!   `HubPool::pair` 三条路径拒绝非回环明文 `ws://`、`userinfo@`、重复/混淆 `?token=`、
//!   片段/CRLF/非法 UTF-8 等恶意中继地址，且原有合法配置不被篡改；
//! - 经真实 `mesh-wss-relay`（鉴权与匿名双模式）及真实 `mesh-server` LAN 监听器拒绝带
//!   浏览器 `Origin` 头的 `/hub`、`/bridge`、`/link` 与 `/ws` 升级请求，以及绝对路径目标、
//!   重复 `Authorization` 头与错误口令，且服务健康状态完好。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mesh_connector::{ConnectorError, FileHubStore, HubClient, HubNetworkPatch, HubPool};
use mesh_protocol::{Command, ErrorCode, Reply};
use mesh_transport::{MeshDialer, PAIRING_PREFIX};
use mesh_wss_relay::{RelayConfig, serve as serve_relay};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use crate::common::*;

const BAD_RELAY_URLS: &[&str] = &[
    "ws://example.com",
    "ws://192.168.1.10:8080",
    "ws://[::ffff:192.168.1.10]:8080",
    "wss://user:pass@relay.example.com",
    "ws://user:pass@127.0.0.1:8080",
    "wss://token@relay.example.com",
    "wss://relay.example.com?token=a&token=b",
    "wss://relay.example.com?token=a&TOKEN=b",
    "wss://relay.example.com?token=a&%74oken=b",
    "wss://relay.example.com?token=a&%2574oken=b",
    "wss://relay.example.com#frag",
    "wss://relay.example.com?token=a%0d%0aX:1",
    "wss://relay.example.com?extra=%FF%FE",
    "wss://relay.example.com?extra=a\x01b",
    "https://relay.example.com",
];

fn update_relay_cmd(relay_url: &str) -> Command {
    Command::UpdateHubSettings {
        name: None,
        idle_minutes: None,
        hidden_models: None,
        pinned_models: None,
        delegated_models: None,
        max_running_children: None,
        relay_url: Some(relay_url.to_owned()),
        auto_compact: None,
        claude_cache_ttl: None,
        browser_mcp_enabled: None,
    }
}

fn crafted_pairing_code(
    node_id: &str,
    hub_pub_key: &str,
    relay_url: &str,
) -> Result<String, String> {
    let raw = serde_json::json!({
        "version": 1,
        "node_id": node_id,
        "name": "evil-hub",
        "lan_addrs": [],
        "relay_url": relay_url,
        "hub_pub_key": hub_pub_key,
        "secret": "one-time-secret",
        "expires_at": 4_102_444_800i64,
    });
    let encoded = serde_json::to_vec(&raw).map_err(|e| e.to_string())?;
    Ok(format!(
        "{PAIRING_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(encoded)
    ))
}

#[tokio::test]
async fn gateway_and_connector_reject_hijacked_relay_urls() -> Result<(), String> {
    let data = temp_dir()?;
    let store_dir = temp_dir()?;
    let mut running = Running::boot(data.path()).await?;
    let hub_id = "e2e-relay-url-sec";
    let (pool, _) = running.connect(hub_id).await?;

    // 1. 网关 UpdateHubSettings 初始无中继时逐个拒绝非法 URL 且不脏写。
    for bad in BAD_RELAY_URLS {
        pairing::assert_remote_code(
            &pool,
            hub_id,
            update_relay_cmd(bad),
            ErrorCode::InvalidInput,
        )
        .await
        .map_err(|e| format!("UpdateHubSettings 未拒绝 {bad:?}: {e}"))?;
    }
    let initial = rpc_expect!(
        &pool,
        hub_id,
        Command::GetHubSettings,
        Reply::HubSettings(s) => s
    );
    assert_eq!(initial.relay_url, None, "非法中继地址不得落库");

    // 写入合法动态回环占位中继（保持绑定防止无关进程收到测试口令），再验证非法覆盖不会篡改原值且口令已脱敏。
    let relay_stub = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定占位中继端口失败: {e}"))?;
    let relay_port = relay_stub
        .local_addr()
        .map_err(|e| format!("获取占位中继端口失败: {e}"))?
        .port();
    let valid_clean = format!("ws://127.0.0.1:{relay_port}");
    let valid_raw = format!("{valid_clean}?token=keep-me");
    let valid_padded = format!("  {valid_raw}  ");
    let updated = rpc_expect!(
        &pool,
        hub_id,
        update_relay_cmd(&valid_raw),
        Reply::HubSettings(s) => s
    );
    assert_eq!(updated.relay_url.as_deref(), Some(valid_clean.as_str()));
    for bad in [
        "ws://example.com",
        "wss://user:pass@relay.example.com",
        "wss://relay.example.com?token=a&token=b",
    ] {
        pairing::assert_remote_code(
            &pool,
            hub_id,
            update_relay_cmd(bad),
            ErrorCode::InvalidInput,
        )
        .await?;
    }
    let after = rpc_expect!(
        &pool,
        hub_id,
        Command::GetHubSettings,
        Reply::HubSettings(s) => s
    );
    assert_eq!(after.relay_url.as_deref(), Some(valid_clean.as_str()));

    // UpdateHubSettings 显式 trim 首尾空白后校验合法性。
    let trimmed = rpc_expect!(
        &pool,
        hub_id,
        update_relay_cmd(&valid_padded),
        Reply::HubSettings(s) => s
    );
    assert_eq!(trimmed.relay_url.as_deref(), Some(valid_clean.as_str()));

    // 2. Connector HubClient::update_hub_network 拒绝非法中继并保持已存配置。
    let pair_code = rpc_expect!(
        &pool,
        hub_id,
        Command::CreatePairingCode,
        Reply::PairingCode { code, .. } => code
    );
    let client_pool = Arc::new(HubPool::new(Arc::new(MeshDialer)));
    let hub_store = Arc::new(FileHubStore::in_app_dir(store_dir.path()));
    let client = HubClient::new(Arc::clone(&client_pool), hub_store);
    let paired = client
        .pair_hub(&pair_code, Some("url-check-link"), || "fallback".into())
        .await
        .map_err(|e| format!("配对测试连接端失败: {e:?}"))?;
    let saved = client
        .update_hub_network(
            &paired.hub_id,
            HubNetworkPatch {
                network_mode: None,
                relay_url: Some(Some(valid_raw.clone())),
            },
        )
        .await
        .map_err(|e| format!("写入合法中继失败: {e:?}"))?;
    assert_eq!(saved.relay_url.as_deref(), Some(valid_clean.as_str()));

    for bad in BAD_RELAY_URLS
        .iter()
        .copied()
        .chain([" wss://relay.example.com"])
    {
        let err = client
            .update_hub_network(
                &paired.hub_id,
                HubNetworkPatch {
                    network_mode: None,
                    relay_url: Some(Some(bad.to_owned())),
                },
            )
            .await
            .err()
            .ok_or_else(|| format!("HubClient::update_hub_network 未拒绝 {bad:?}"))?;
        assert_eq!(
            err.code,
            ErrorCode::InvalidInput,
            "HubClient 拒绝 {bad:?} 错误码不符: {err:?}"
        );
    }
    let listed = client
        .list_hubs()
        .await
        .map_err(|e| format!("读取 Hub 列表失败: {e:?}"))?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].relay_url.as_deref(), Some(valid_clean.as_str()));

    // 3. Connector HubPool::pair 拒绝伪造配对码中的非法 relay_url。
    let pub_key = running.pub_key().to_owned();
    for bad in BAD_RELAY_URLS
        .iter()
        .copied()
        .chain([" wss://relay.example.com"])
    {
        let code = crafted_pairing_code("hijack-node", &pub_key, bad)?;
        let res = client_pool.pair(&code, "attacker").await;
        assert!(
            matches!(res, Err(ConnectorError::InvalidPairingCode(_))),
            "HubPool::pair 未拒绝非法配对中继 {bad:?}: {res:?}"
        );
    }

    let _ = pool.disconnect(hub_id).await;
    running.shutdown_async().await;
    drop(relay_stub);
    Ok(())
}

async fn spawn_relay(token: Option<&str>) -> Result<(SocketAddr, AbortOnDrop), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定中继端口失败: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("获取中继地址失败: {e}"))?;
    let cfg = RelayConfig {
        token: token.map(str::to_owned),
        trusted_proxies: Vec::new(),
    };
    let task = tokio::spawn(async move {
        let _ = serve_relay(listener, cfg).await;
    });
    Ok((addr, AbortOnDrop::new(task)))
}

async fn send_raw_http(addr: SocketAddr, req: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("连接 {addr} 失败: {e}"))?;
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("发送 HTTP 请求失败: {e}"))?;
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 512];
    timeout(Duration::from_secs(2), async {
        loop {
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("读取 HTTP 响应失败: {e}"))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() >= 4096 {
                break;
            }
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "等待 HTTP 拒绝响应超时".to_owned())??;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn ws_upgrade_req(target: &str, extra_headers: &str) -> String {
    format!(
        "GET {target} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         {extra_headers}\r\n"
    )
}

fn assert_status(resp: &str, expected: &str, label: &str) -> Result<(), String> {
    let first = resp.lines().next().unwrap_or("");
    if !first.starts_with(expected) {
        return Err(format!("{label} 期望状态 {expected}，实际首行: {first:?}"));
    }
    Ok(())
}

#[tokio::test]
async fn relay_and_lan_reject_browser_origin_and_malformed_upgrades() -> Result<(), String> {
    let secret = "relay-origin-secret";
    let (auth_addr, mut auth_task) = spawn_relay(Some(secret)).await?;
    let (anon_addr, mut anon_task) = spawn_relay(None).await?;
    let data = temp_dir()?;
    let mut running = Running::boot(data.path()).await?;

    let bearer = format!("Authorization: Bearer {secret}\r\n");
    let origin = "Origin: https://evil.example\r\n";

    // 1. 鉴权模式中继：/hub、/bridge、/link 带 Origin 一律 403；缺/错口令 401；畸形请求 400。
    for (target, hdrs, expected, label) in [
        (
            "/hub?node_id=h1",
            format!("{bearer}{origin}"),
            "HTTP/1.1 403",
            "鉴权 /hub Origin",
        ),
        (
            "/bridge?conn_id=c1",
            format!("{bearer}{origin}"),
            "HTTP/1.1 403",
            "鉴权 /bridge Origin",
        ),
        (
            "/link?node_id=h1",
            origin.to_owned(),
            "HTTP/1.1 403",
            "鉴权 /link Origin",
        ),
        (
            "/hub?node_id=h1",
            String::new(),
            "HTTP/1.1 401",
            "缺口令 /hub",
        ),
        (
            "/bridge?conn_id=c1",
            "Authorization: Bearer wrong\r\n".to_owned(),
            "HTTP/1.1 401",
            "错口令 /bridge",
        ),
        (
            "/hub?node_id=h1",
            "Authorization: Bearer a\r\nAuthorization: Bearer b\r\n".to_owned(),
            "HTTP/1.1 400",
            "重复 Authorization /hub",
        ),
        (
            "http://127.0.0.1/hub?node_id=h1",
            bearer.clone(),
            "HTTP/1.1 400",
            "绝对 URL 目标 /hub",
        ),
    ] {
        let resp = send_raw_http(auth_addr, &ws_upgrade_req(target, &hdrs)).await?;
        assert_status(&resp, expected, label)?;
    }

    // 2. 匿名模式中继：无口令保护时 /hub、/bridge 仍必须拦截浏览器 Origin。
    for (target, label) in [
        ("/hub?node_id=h-anon", "匿名 /hub Origin"),
        ("/bridge?conn_id=c-anon", "匿名 /bridge Origin"),
    ] {
        let resp = send_raw_http(anon_addr, &ws_upgrade_req(target, origin)).await?;
        assert_status(&resp, "HTTP/1.1 403", label)?;
    }

    // 3. 真实 mesh-server LAN 监听器也必须拦截浏览器 Origin。
    let lan_host = running
        .ws_url()
        .strip_prefix("ws://")
        .and_then(|s| s.split('/').next())
        .ok_or_else(|| format!("无法解析 Hub ws_url: {}", running.ws_url()))?;
    let lan_addr: SocketAddr = lan_host
        .parse()
        .map_err(|e| format!("解析 Hub 地址失败: {e}"))?;
    let lan_resp = send_raw_http(lan_addr, &ws_upgrade_req("/ws", origin)).await?;
    assert_status(&lan_resp, "HTTP/1.1 403", "LAN /ws Origin")?;

    // 4. 全部非法升级被拒后，两个中继与真实 Hub 仍保持健康。
    for (addr, label) in [
        (auth_addr, "鉴权中继 /health"),
        (anon_addr, "匿名中继 /health"),
    ] {
        let health = send_raw_http(addr, "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await?;
        assert_status(&health, "HTTP/1.1 200", label)?;
        assert!(
            health.ends_with("\r\n\r\nok"),
            "{label} 响应体异常: {health:?}"
        );
    }
    let (pool, _) = running.connect("e2e-origin-healthy").await?;
    let _ = rpc_expect!(
        &pool,
        "e2e-origin-healthy",
        Command::ListSessions {
            include_archived: false,
            query: None,
        },
        Reply::Sessions { sessions } => sessions
    );

    let _ = pool.disconnect("e2e-origin-healthy").await;
    running.shutdown_async().await;
    auth_task.abort_all();
    anon_task.abort_all();
    Ok(())
}

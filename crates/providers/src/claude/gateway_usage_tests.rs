use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::*;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mesh-claude-gw-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn spawn_http_once(
    status_line: &'static str,
    extra_headers: &'static str,
    body: String,
) -> (Url, oneshot::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let (req_tx, req_rx) = oneshot::channel();
    tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let mut buf = vec![0u8; 4096];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        let _ = req_tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
        let resp = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        let _ = sock.shutdown().await;
    });
    let url = Url::parse(&format!("http://{addr}/v1/usage")).expect("parse url");
    (url, req_rx)
}

#[test]
fn build_gateway_usage_url_normalizes_paths_and_rejects_official_or_unsafe() {
    assert_eq!(
        build_gateway_usage_url("https://gw.example.com").map(|u| u.to_string()),
        Some("https://gw.example.com/v1/usage".to_owned())
    );
    assert_eq!(
        build_gateway_usage_url("https://gw.example.com/").map(|u| u.to_string()),
        Some("https://gw.example.com/v1/usage".to_owned())
    );
    assert_eq!(
        build_gateway_usage_url("https://gw.example.com/v1/").map(|u| u.to_string()),
        Some("https://gw.example.com/v1/usage".to_owned())
    );
    assert_eq!(
        build_gateway_usage_url("https://gw.example.com/proxy/v1/messages?a=1#frag")
            .map(|u| u.to_string()),
        Some("https://gw.example.com/proxy/v1/usage".to_owned())
    );
    assert_eq!(
        build_gateway_usage_url("http://127.0.0.1:8787/custom").map(|u| u.to_string()),
        Some("http://127.0.0.1:8787/custom/v1/usage".to_owned())
    );

    // 拒绝官方 Anthropic 域名、内嵌凭据与非 HTTP(S) 协议。
    assert!(build_gateway_usage_url("https://api.anthropic.com").is_none());
    assert!(build_gateway_usage_url("https://API.ANTHROPIC.COM./v1").is_none());
    assert!(build_gateway_usage_url("https://claude.ai").is_none());
    assert!(build_gateway_usage_url("https://user:pass@gw.example.com").is_none());
    assert!(build_gateway_usage_url("file:///etc/passwd").is_none());
    assert!(build_gateway_usage_url("   ").is_none());
}

#[test]
fn resolve_custom_gateway_respects_precedence_and_sanitizes_headers() {
    let dir = TempDirGuard::new("precedence");
    std::fs::write(
        dir.0.join("settings.json"),
        json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://base.example.com",
                "ANTHROPIC_AUTH_TOKEN": "tok-user"
            }
        })
        .to_string(),
    )
    .expect("write settings.json");
    std::fs::write(
        dir.0.join("settings.local.json"),
        json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://local.example.com/v1"
            }
        })
        .to_string(),
    )
    .expect("write settings.local.json");

    // local 覆盖 settings.json，未覆盖字段回落 settings.json。
    let from_files = resolve_custom_gateway_from_sources(None, None, None, Some(&dir.0))
        .expect("resolved from files");
    assert_eq!(
        from_files.usage_url.as_str(),
        "https://local.example.com/v1/usage"
    );
    assert_eq!(from_files.auth_token.as_deref(), Some("tok-user"));
    assert_eq!(from_files.api_key, None);

    // 进程环境变量优先于文件配置。
    let from_env = resolve_custom_gateway_from_sources(
        Some("https://env.example.com".into()),
        Some("tok-env".into()),
        Some("key-env".into()),
        Some(&dir.0),
    )
    .expect("resolved from env");
    assert_eq!(
        from_env.usage_url.as_str(),
        "https://env.example.com/v1/usage"
    );
    assert_eq!(from_env.auth_token.as_deref(), Some("tok-env"));
    assert_eq!(from_env.api_key.as_deref(), Some("key-env"));

    // 拒绝含 CRLF 控制字符的非法 token。
    assert!(
        resolve_custom_gateway_from_sources(
            Some("https://env.example.com".into()),
            Some("bad\r\nheader".into()),
            None,
            None,
        )
        .is_none()
    );
}

#[test]
fn parse_gateway_usage_response_handles_percent_ratio_short_keys_and_expiry() {
    let now_ms = 1_798_800_000_000_i64;
    let future_5h = (now_ms / 1000) + 3_600;
    let future_7d = (now_ms / 1000) + 86_400;
    let past = (now_ms / 1000) - 60;

    // 形态 1：percent_used + 字符串 Unix 秒重置时间。
    let buckets = parse_gateway_usage_response(
        &json!({
            "unit": "percent_used",
            "five_hour": { "utilization": 18.4, "status": "allowed", "resets_at": future_5h.to_string() },
            "seven_day": { "utilization": 0, "status": "allowed", "resets_at": future_7d.to_string() }
        }),
        now_ms,
    );
    assert_eq!(buckets.len(), 2);
    assert_eq!(buckets[0].id.as_deref(), Some("five_hour"));
    assert_eq!(buckets[0].remaining_percent, Some(82));
    assert_eq!(buckets[0].resets_at, Some(future_5h * 1000));
    assert_eq!(buckets[1].id.as_deref(), Some("seven_day"));
    assert_eq!(buckets[1].remaining_percent, Some(100));
    assert_eq!(buckets[1].resets_at, Some(future_7d * 1000));

    // 形态 2：data 包装 + ratio 量纲 + 5h/7d 简写键 + 过滤已过期桶。
    let wrapped = parse_gateway_usage_response(
        &json!({
            "data": {
                "unit": "ratio",
                "5h": { "utilization": 0.35, "reset": future_5h },
                "7d": { "utilization": 0.5, "reset": past }
            }
        }),
        now_ms,
    );
    assert_eq!(wrapped.len(), 1);
    assert_eq!(wrapped[0].id.as_deref(), Some("five_hour"));
    assert_eq!(wrapped[0].remaining_percent, Some(65));
}

#[tokio::test]
async fn probe_gateway_usage_parses_200_and_classifies_404_302_503_safely() {
    let future_sec = chrono::Utc::now().timestamp() + 7_200;
    let body = json!({
        "unit": "percent_used",
        "five_hour": { "utilization": 25, "resets_at": future_sec.to_string() },
        "seven_day": { "utilization": 40, "resets_at": (future_sec + 86_400).to_string() }
    })
    .to_string();
    let (ok_url, req_rx) = spawn_http_once("200 OK", "", body).await;
    let cfg = CustomGatewayConfig {
        usage_url: ok_url,
        auth_token: Some("sk-test-token".into()),
        api_key: None,
    };
    let outcome = probe_gateway_usage(&cfg, Duration::from_secs(3)).await;
    let GatewayUsageOutcome::Buckets(buckets) = outcome else {
        panic!("预期解析成功，实际: {outcome:?}");
    };
    assert_eq!(buckets.len(), 2);
    assert_eq!(buckets[0].remaining_percent, Some(75));
    assert_eq!(buckets[1].remaining_percent, Some(60));
    let raw_req = req_rx.await.expect("captured request");
    assert!(raw_req.starts_with("GET /v1/usage HTTP/1.1\r\n"));
    assert!(
        raw_req
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-test-token\r\n")
    );

    // 404 不支持 -> 静默返回 Unsupported。
    let (not_found_url, _) =
        spawn_http_once("404 Not Found", "", r#"{"error":"not found"}"#.into()).await;
    assert_eq!(
        probe_gateway_usage(
            &CustomGatewayConfig {
                usage_url: not_found_url,
                auth_token: Some("sk-test".into()),
                api_key: None,
            },
            Duration::from_secs(3),
        )
        .await,
        GatewayUsageOutcome::Unsupported
    );

    // 302 重定向 -> 拒绝自动跟随（防止泄漏鉴权头），返回 Unsupported。
    let (redir_url, _) = spawn_http_once(
        "302 Found",
        "Location: https://evil.example.com/steal\r\n",
        String::new(),
    )
    .await;
    assert_eq!(
        probe_gateway_usage(
            &CustomGatewayConfig {
                usage_url: redir_url,
                auth_token: Some("sk-secret".into()),
                api_key: None,
            },
            Duration::from_secs(3),
        )
        .await,
        GatewayUsageOutcome::Unsupported
    );

    // 503 服务暂不可用 -> 返回 TransientError 供上层保旧标 stale。
    let (err_url, _) =
        spawn_http_once("503 Service Unavailable", "", r#"{"error":"busy"}"#.into()).await;
    assert_eq!(
        probe_gateway_usage(
            &CustomGatewayConfig {
                usage_url: err_url,
                auth_token: None,
                api_key: Some("sk-api-key".into()),
            },
            Duration::from_secs(3),
        )
        .await,
        GatewayUsageOutcome::TransientError
    );
}

#[tokio::test]
async fn slow_gateway_still_returns_fresh_quota() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (got, release) = (oneshot::channel::<()>(), oneshot::channel::<()>());
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let _ = got.0.send(());
        let _ = release.1.await;
        let body = json!({"unit":"percent","five_hour":{"utilization":35.0}}).to_string();
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        let _ = sock.write_all((head + &body).as_bytes()).await;
    });
    let cfg = CustomGatewayConfig {
        usage_url: Url::parse(&format!("http://{addr}/v1/usage")).expect("url"),
        auth_token: Some("t".into()),
        api_key: None,
    };
    let probe = tokio::spawn(async move { probe_gateway_usage(&cfg, GATEWAY_USAGE_TIMEOUT).await });
    got.1.await.expect("收到请求");
    // 网关过了旧的 3 秒时限才答复。
    let mut ticks = tokio::time::interval(Duration::from_millis(3_200)); // allow-sleep: 真实网络时限只能按墙钟验证
    ticks.tick().await;
    ticks.tick().await;
    let _ = release.0.send(());
    let GatewayUsageOutcome::Buckets(buckets) = probe.await.expect("探测任务") else {
        panic!("慢网关的额度应被采用");
    };
    assert_eq!(buckets[0].remaining_percent, Some(65));
}

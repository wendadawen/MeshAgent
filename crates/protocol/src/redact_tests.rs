//! `redact` 模块定向回归测试：覆盖 V50-213/239/261/263/779/780/793。

use std::time::Instant;

use super::redact_url_for_debug;
use crate::{CdpTargetInfo, Event, ExternalMcpServer, Reply, WebBrowserInfo, WebDialogKind};

#[test]
fn redact_url_fixes_password_with_at_and_slash_and_nested_variants() {
    for (raw, expected, forbidden) in [
        // V50-261: 密码同时含 `@` 与 `/`
        (
            "wss://user@p@ss/word@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "p@ss", "ss/word", "word"][..],
        ),
        (
            "wss://user@foo@bar/baz@relay.example.com/ws?token=t#f",
            "wss://[REDACTED]@relay.example.com/ws?[REDACTED]#[REDACTED]",
            &["user", "foo", "bar", "baz", "token=t", "#f"][..],
        ),
        // V50-779: 路径嵌套含 `/` 的 userinfo
        (
            "https://example.com/redirect/user:p/ass@evil.com/ws",
            "https://example.com/redirect/[REDACTED]@evil.com/ws",
            &["user:p", "ass@"][..],
        ),
        (
            "https://example.com/a/user:p/ass@evil.com/users/bob@example.com",
            "https://example.com/a/[REDACTED]@evil.com/users/bob@example.com",
            &["user:p", "ass@"][..],
        ),
        // V50-779: userinfo 内含 `?` / `#`
        (
            "wss://user:p?ss@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "p?ss", "ss@"][..],
        ),
        (
            "wss://user:p#ss@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "p#ss", "ss@"][..],
        ),
        (
            "wss://alice:p?q#r@relay.example.com/ws?k=v#frag",
            "wss://[REDACTED]@relay.example.com/ws?[REDACTED]#[REDACTED]",
            &["alice", "p?q", "k=v", "frag"][..],
        ),
        // V50-239: 含 `/` 无 `:`、`alice.smith:1234/secret`、单斜杠 `https:/`、反斜杠 `\`
        (
            "wss://user/pass@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "pass"][..],
        ),
        (
            "wss://alice.smith:1234/secret@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["alice.smith", "1234", "secret"][..],
        ),
        (
            "https:/user:pass@relay.example.com/ws?a=1",
            "https:/[REDACTED]@relay.example.com/ws?[REDACTED]",
            &["user", "pass", "a=1"][..],
        ),
        (
            "https:\\user:pass@relay.example.com\\ws",
            "https:\\[REDACTED]@relay.example.com\\ws",
            &["user", "pass"][..],
        ),
        (
            "wss://user\\pass@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "pass"][..],
        ),
        // 含 `@` 的权威段后仍跟正常邮箱路径时保留路径
        (
            "wss://user:pass@relay.example.com/users/alice@example.com",
            "wss://[REDACTED]@relay.example.com/users/alice@example.com",
            &["user:pass"][..],
        ),
        // 含 `?` 的正常查询串且不含 userinfo
        (
            "wss://relay.example.com?token=secret",
            "wss://relay.example.com?[REDACTED]",
            &["secret"][..],
        ),
        (
            "https://example.com:8443?email=alice@example.com",
            "https://example.com:8443?[REDACTED]",
            &["alice"][..],
        ),
        // V50-263: 短主机名 URL 与路径句柄不误脱敏
        (
            "wss://myhub:39780/ws/@alice",
            "wss://myhub:39780/ws/@alice",
            &[][..],
        ),
        // V50-793: 短内网主机与含下划线 scheme 不误脱敏
        (
            "myhost:8080/users/alice@example.com",
            "myhost:8080/users/alice@example.com",
            &[][..],
        ),
        (
            "my_scheme://user:pass@host.example.com/ws?k=v",
            "my_scheme://[REDACTED]@host.example.com/ws?[REDACTED]",
            &["user:pass", "k=v"][..],
        ),
        (
            "my_scheme://host.example.com/ws",
            "my_scheme://host.example.com/ws",
            &[][..],
        ),
    ] {
        let actual = redact_url_for_debug(raw);
        assert_eq!(actual, expected, "raw: {raw}");
        for secret in forbidden {
            assert!(
                !actual.contains(secret),
                "脱敏结果残留敏感片段 {secret:?}: raw={raw}, actual={actual}"
            );
        }
    }
}

#[test]
fn cdp_target_and_web_events_redact_urls_in_debug() {
    let raw_url = "https://alice:hunter2@app.example.com/page?token=tok_123#access_token=frag_456";
    let raw_ws = "wss://dev:pw/s@127.0.0.1:9222/devtools/page/1?secret=ws_789#h";
    let target = CdpTargetInfo {
        id: "t-1".into(),
        title: "Demo".into(),
        url: raw_url.into(),
        ws_url: raw_ws.into(),
    };
    let secrets = [
        "alice", "hunter2", "tok_123", "frag_456", "dev:pw", "ws_789",
    ];

    let dbg_target = format!("{target:?}");
    let dbg_browser = format!(
        "{:?}",
        Reply::WebBrowser(WebBrowserInfo {
            port: 9222,
            targets: vec![target.clone()],
        })
    );
    let dbg_targets = format!(
        "{:?}",
        Reply::WebCdpTargets {
            targets: vec![target.clone()],
        }
    );
    let dbg_one = format!("{:?}", Reply::WebCdpTarget(target));
    let dbg_frame = format!(
        "{:?}",
        Event::WebScreencastFrame {
            tab_id: "tab-1".into(),
            target_url: raw_url.into(),
            title: "Demo".into(),
            image_base64: "abc".into(),
            width: 800,
            height: 600,
            frame_id: Some(1),
        }
    );
    let dbg_dialog = format!(
        "{:?}",
        Event::WebDialogOpening {
            tab_id: "tab-1".into(),
            dialog_type: WebDialogKind::Alert,
            message: "hi".into(),
            default_prompt: None,
            url: raw_url.into(),
        }
    );

    for out in [
        &dbg_target,
        &dbg_browser,
        &dbg_targets,
        &dbg_one,
        &dbg_frame,
        &dbg_dialog,
    ] {
        assert!(out.contains("[REDACTED]"), "缺少脱敏标记: {out}");
        for s in secrets {
            assert!(!out.contains(s), "Debug 输出泄露 {s:?}: {out}");
        }
    }
    assert!(dbg_frame.contains("https://[REDACTED]@app.example.com/page?[REDACTED]#[REDACTED]"));
    assert!(dbg_dialog.contains("https://[REDACTED]@app.example.com/page?[REDACTED]#[REDACTED]"));
}

#[test]
fn external_mcp_server_debug_redacts_secret_args() {
    let server = ExternalMcpServer {
        name: "api".into(),
        command: "node".into(),
        args: vec![
            "-y".into(),
            "@mcp/tool".into(),
            "--max-tokens=4096".into(),
            "--api-key=sk-secret-inline".into(),
            "--token".into(),
            "tok-secret-next".into(),
            "-H".into(),
            "Authorization: Bearer bearer-secret".into(),
            "--header=X-Api-Key: hdr-secret".into(),
            "https://u:p@example.com/mcp?key=q-secret".into(),
        ],
        env: vec![("API_KEY".into(), "env-secret".into())],
    };
    let dbg = format!("{server:?}");
    assert!(dbg.contains("@mcp/tool"));
    assert!(dbg.contains("--max-tokens=4096"));
    assert!(dbg.contains("--api-key=[REDACTED]"));
    assert!(dbg.contains("--token"));
    assert!(dbg.contains("Authorization: [REDACTED]"));
    assert!(dbg.contains("--header=X-Api-Key: [REDACTED]"));
    assert!(dbg.contains("https://[REDACTED]@example.com/mcp?[REDACTED]"));
    for s in [
        "sk-secret-inline",
        "tok-secret-next",
        "bearer-secret",
        "hdr-secret",
        "q-secret",
        "env-secret",
    ] {
        assert!(!dbg.contains(s), "MCP Debug 泄露 {s:?}: {dbg}");
    }
}

#[test]
fn redact_url_stays_linear_on_repeated_double_slashes() {
    let make = |n: usize| format!("https://example.com/{}@end", "//a".repeat(n));
    let small = make(5_000);
    let large = make(20_000);

    let t0 = Instant::now();
    let _ = redact_url_for_debug(&small);
    let d_small = t0.elapsed();

    let t1 = Instant::now();
    let _ = redact_url_for_debug(&large);
    let d_large = t1.elapsed();

    // 4x 输入在线性实现下应远低于二次方的 16x；放宽阈值防 CI 抖动同时守住退化。
    let ratio = d_large.as_secs_f64() / d_small.as_secs_f64().max(1e-6);
    assert!(
        ratio < 9.0,
        "redact_url_for_debug 疑似退化为二次复杂度: small={d_small:?}, large={d_large:?}, ratio={ratio:.2}"
    );
}

//! `redact` 模块定向回归测试：覆盖 V50-213/239/261/263/779/780/793。

use std::time::Instant;

use super::redact_url_for_debug;
use crate::ExternalMcpServer;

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
        // 路径嵌套含 `/` 的 userinfo（含多处连续嵌套不提前 break）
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
        (
            "https://example.com/a/user:p/ass@evil.com/b/user2:p2@evil2.com/c/user3:x/y@evil3.com/ws",
            "https://example.com/a/[REDACTED]@evil.com/b/[REDACTED]@evil2.com/c/[REDACTED]@evil3.com/ws",
            &["user:p", "ass@", "user2", "p2", "user3", "x/y"][..],
        ),
        // 路径内嵌套与 authority 多 `@`、反斜杠及嵌套 scheme
        (
            "https://example.com/r/user:p/a@b@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:p", "a@b", "b@"][..],
        ),
        (
            "https://example.com/r/user:p/a@b@evil.com/users/bob@example.com",
            "https://example.com/r/[REDACTED]@evil.com/users/bob@example.com",
            &["user:p", "a@b", "b@evil"][..],
        ),
        (
            "https://example.com\\r\\user:p\\a@b@evil.com\\ws",
            "https://[REDACTED]@evil.com\\ws",
            &["user:p", "a@b", "b@"][..],
        ),
        (
            "https://example.com/r/user:p\\a@b@evil.com\\ws",
            "https://example.com/r/[REDACTED]@evil.com\\ws",
            &["user:p", "a@b", "b@"][..],
        ),
        (
            "https://example.com/r/user:p/a@b@evil.com/http://x@y@other.com/p",
            "https://example.com/r/[REDACTED]@evil.com/http://[REDACTED]@other.com/p",
            &["user:p", "a@b", "b@", "x@y", "y@"][..],
        ),
        (
            "http://a@b@host.example.com/path",
            "http://[REDACTED]@host.example.com/path",
            &["a@b", "b@"][..],
        ),
        // 深挖-40 #2: 密码同时含 `/` 与未编码 `?`/`#`，以及无协议头单斜杠 `user:/pass@host`
        (
            "wss://user:p/ss?q@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "p/ss", "ss?q"][..],
        ),
        (
            "wss://user:p/ss#q@relay.example.com/ws?k=v",
            "wss://[REDACTED]@relay.example.com/ws?[REDACTED]",
            &["user", "p/ss", "ss#q", "k=v"][..],
        ),
        (
            "wss://user:p/ss?k=v@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "p/ss", "k=v"][..],
        ),
        (
            "user:/pass@relay.example.com/ws",
            "[REDACTED]@relay.example.com/ws",
            &["user", "pass"][..],
        ),
        (
            "user:/p/ass@relay.example.com/ws",
            "[REDACTED]@relay.example.com/ws",
            &["user", "p/ass"][..],
        ),
        (
            "user:\\pass@relay.example.com/ws",
            "[REDACTED]@relay.example.com/ws",
            &["user", "pass"][..],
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
        (
            "wss://alice.smith:9999?s3cr3t@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["alice.smith", "9999", "s3cr3t"][..],
        ),
        (
            "wss://alice.smith:9999#s3cr3t@relay.example.com/ws?k=v",
            "wss://[REDACTED]@relay.example.com/ws?[REDACTED]",
            &["alice.smith", "9999", "s3cr3t", "k=v"][..],
        ),
        (
            "wss://alice.smith:9999#k=v@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["alice.smith", "9999", "k=v"][..],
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

#[test]
fn external_mcp_server_debug_redacts_camelcase_attached_h_headers_and_embedded_secrets() {
    let server = ExternalMcpServer {
        name: "api".into(),
        command: "node".into(),
        args: vec![
            "--maxToken=1024".into(),
            "--maxTokens=4096".into(),
            "--max-token=2048".into(),
            "--accessToken=sk-camel-access".into(),
            "--authToken".into(),
            "tok-camel-auth".into(),
            "--clientSecret=cs-camel-secret".into(),
            "--dbPassword=pw-camel-db".into(),
            "--sessionKey=sk-camel-session".into(),
            "-HAuthorization: Bearer hdr-attached-secret".into(),
            "--headers".into(),
            "Cookie: sid=hdr-plural-secret".into(),
            "--headers=X-Api-Key: hdr-plural-inline".into(),
            "--proxy https://proxyu:proxyp@proxy.example.com:8443/p?k=v".into(),
            "user:/singlepass@relay.example.com/ws".into(),
            "--note=use bEaReR inline-bearer-tok please".into(),
            "--note=strawberry milkshake".into(),
            r#"--cfg={"accessToken":"json-acc","APIKey":"json-api","maxTokens":4096,"url":"https://ju:jp@j.example.com/x?a=1","nested":{"clientSecret":"json-cs","note":"bearer json-bearer"}}"#.into(),
        ],
        env: Vec::new(),
    };
    let dbg = format!("{server:?}");
    assert!(dbg.contains("--maxToken=1024"));
    assert!(dbg.contains("--maxTokens=4096"));
    assert!(dbg.contains("--max-token=2048"));
    assert!(dbg.contains("strawberry milkshake"));
    assert!(dbg.contains("--accessToken=[REDACTED]"));
    assert!(dbg.contains("--clientSecret=[REDACTED]"));
    assert!(dbg.contains("--dbPassword=[REDACTED]"));
    assert!(dbg.contains("--sessionKey=[REDACTED]"));
    assert!(dbg.contains("-HAuthorization: [REDACTED]"));
    assert!(dbg.contains("Cookie: [REDACTED]"));
    assert!(dbg.contains("--headers=X-Api-Key: [REDACTED]"));
    assert!(dbg.contains("--proxy https://[REDACTED]@proxy.example.com:8443/p?[REDACTED]"));
    assert!(dbg.contains("[REDACTED]@relay.example.com/ws"));
    assert!(dbg.contains("bEaReR [REDACTED]"));
    assert!(dbg.contains(r#"\"maxTokens\":4096"#));
    assert!(dbg.contains(r#"\"accessToken\":\"[REDACTED]\""#));
    assert!(dbg.contains(r#"\"APIKey\":\"[REDACTED]\""#));
    assert!(dbg.contains(r#"\"clientSecret\":\"[REDACTED]\""#));
    for secret in [
        "sk-camel-access",
        "tok-camel-auth",
        "cs-camel-secret",
        "pw-camel-db",
        "sk-camel-session",
        "hdr-attached-secret",
        "hdr-plural-secret",
        "hdr-plural-inline",
        "proxyu",
        "proxyp",
        "k=v",
        "singlepass",
        "inline-bearer-tok",
        "json-acc",
        "json-api",
        "ju:jp",
        "a=1",
        "json-cs",
        "json-bearer",
    ] {
        assert!(!dbg.contains(secret), "MCP Debug 泄露 {secret:?}: {dbg}");
    }
}

#[test]
fn remote_browser_debug_redacts_url_and_base64() {
    use crate::{RemoteBrowserSnapshot, RemoteBrowserTab, Reply};

    let tab = RemoteBrowserTab {
        crashed: false,
        id: "t1".into(),
        title: "Dash".into(),
        url: "https://u:tabsecret@app.example.com/panel?token=tabtok#frag".into(),
        active: true,
    };
    let snap = RemoteBrowserSnapshot {
        available: true,
        tabs: vec![tab.clone()],
        active_tab_id: Some("t1".into()),
        title: "Dash".into(),
        url: "https://u:snapsecret@app.example.com/view?key=snaptok".into(),
        mime_type: "image/png".into(),
        image_base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJ".into(),
        width: 800,
        height: 600,
        captured_at: 1_700_000_000_000,
    };
    let reply = Reply::WebRemoteSnapshot(snap.clone());
    for (label, text) in [
        ("tab", format!("{tab:?}")),
        ("snap", format!("{snap:?}")),
        ("reply", format!("{reply:?}")),
    ] {
        for secret in [
            "tabsecret",
            "tabtok",
            "snapsecret",
            "snaptok",
            "iVBORw0KGgo",
        ] {
            assert!(
                !text.contains(secret),
                "{label} Debug 泄露 {secret:?}: {text}"
            );
        }
    }
    assert!(format!("{snap:?}").contains("image_base64_len: 44"));
    assert!(format!("{reply:?}").contains("image_base64_len: 44"));
}

#[test]
fn redact_embedded_secrets_handles_unclosed_and_escaped_json_and_stays_linear() {
    use super::redact_embedded_secrets;

    // 1. 未闭合敏感 JSON 字符串值必须 fail-closed 遮蔽至末尾（含普通引号、单转义与双转义）。
    for (raw, forbidden) in [
        (
            r#"{"token":"unclosed-plain-secret"#,
            "unclosed-plain-secret",
        ),
        (
            r#"{\"token\":\"unclosed-escaped-secret"#,
            "unclosed-escaped-secret",
        ),
        (
            r#"\\"token\\":\\"unclosed-double-secret"#,
            "unclosed-double-secret",
        ),
        (r#"{"apiKey":"中文秘密未闭合"#, "中文秘密未闭合"),
    ] {
        let out = redact_embedded_secrets(raw);
        assert!(out.ends_with("[REDACTED]"), "应 fail-closed 至末尾: {out}");
        assert!(!out.contains(forbidden), "未闭合敏感值泄露: {raw} -> {out}");
    }

    // 2. 单转义 `\"` 与双转义 `\\"` 键名脱敏（同时保留非敏感键如 maxTokens）。
    let escaped = r#"{\"maxTokens\":\"4096\",\"token\":\"esc-secret\",\"note\":\"ok\"}"#;
    let escaped_out = redact_embedded_secrets(escaped);
    assert_eq!(
        escaped_out,
        r#"{\"maxTokens\":\"4096\",\"token\":\"[REDACTED]\",\"note\":\"ok\"}"#
    );
    assert!(!escaped_out.contains("esc-secret"));

    let double_escaped = r#"\\"maxTokens\\":\\"4096\\",\\"token\\":\\"dbl-secret\\""#;
    let double_out = redact_embedded_secrets(double_escaped);
    assert_eq!(
        double_out,
        r#"\\"maxTokens\\":\\"4096\\",\\"token\\":\\"[REDACTED]\\""#
    );
    assert!(!double_out.contains("dbl-secret"));

    let nested = r#"{"note":"{\"token\":\"nested-secret\"}","maxTokens":128}"#;
    let nested_out = redact_embedded_secrets(nested);
    assert_eq!(
        nested_out,
        r#"{"note":"{\"token\":\"[REDACTED]\"}","maxTokens":128}"#
    );

    // 3. 大量重复 `\"` 与非敏感键输入必须保持线性复杂度（无 Θ(N²) 回扫）。
    let make = |n: usize| format!(r#"{}"token":"tail""#, r#"\"x\":1,"#.repeat(n));
    let small = make(5_000);
    let large = make(20_000);

    let t0 = Instant::now();
    let out_small = redact_embedded_secrets(&small);
    let d_small = t0.elapsed();

    let t1 = Instant::now();
    let out_large = redact_embedded_secrets(&large);
    let d_large = t1.elapsed();

    assert!(!out_small.contains("tail") && !out_large.contains("tail"));
    let ratio = d_large.as_secs_f64() / d_small.as_secs_f64().max(1e-6);
    assert!(
        ratio < 9.0,
        "redact_embedded_secrets 疑似退化为二次复杂度: small={d_small:?}, large={d_large:?}, ratio={ratio:.2}"
    );

    // 4. 大量未闭合/连续转义引号 `\"` 输入也必须保持线性复杂度。
    let make_unclosed = |n: usize| format!(r#"{}"token":"tail"#, r#"\"x\""#.repeat(n));
    let u_small = make_unclosed(5_000);
    let u_large = make_unclosed(20_000);
    let t2 = Instant::now();
    let _ = redact_embedded_secrets(&u_small);
    let du_small = t2.elapsed();
    let t3 = Instant::now();
    let out_u_large = redact_embedded_secrets(&u_large);
    let du_large = t3.elapsed();
    assert!(!out_u_large.contains("tail"));
    let u_ratio = du_large.as_secs_f64() / du_small.as_secs_f64().max(1e-6);
    assert!(
        u_ratio < 9.0,
        "未闭合转义引号场景疑似退化为二次复杂度: small={du_small:?}, large={du_large:?}, ratio={u_ratio:.2}"
    );

    // 5. 多层转义含值内转义引号绝不得提前截断泄漏后半段 `ret`，且保持 O(1) 堆内存线性扫描。
    let lvl1 = r#"{\"token\":\"sec\\\"ret\",\"ok\":\"1\"}"#;
    let lvl1_out = redact_embedded_secrets(lvl1);
    assert_eq!(lvl1_out, r#"{\"token\":\"[REDACTED]\",\"ok\":\"1\"}"#);
    assert!(!lvl1_out.contains("sec") && !lvl1_out.contains("ret"));

    let lvl2 = r#"{\"note\":\"{\\\"token\\\":\\\"sec\\\\\\\"ret\\\"}\"}"#;
    let lvl2_out = redact_embedded_secrets(lvl2);
    assert_eq!(
        lvl2_out,
        r#"{\"note\":\"{\\\"token\\\":\\\"[REDACTED]\\\"}\"}"#
    );
    assert!(!lvl2_out.contains("sec") && !lvl2_out.contains("ret"));

    let non_pow2 = r#"\\"token\\":\\"sec\\\\"ret\\",\\"ok\\":\\"1\\""#;
    let non_pow2_out = redact_embedded_secrets(non_pow2);
    assert_eq!(
        non_pow2_out,
        r#"\\"token\\":\\"[REDACTED]\\",\\"ok\\":\\"1\\""#
    );
    assert!(!non_pow2_out.contains("sec") && !non_pow2_out.contains("ret"));

    let non_pow2_nested = r#"\\"token\\":\\"sec\\\"ret\\""#;
    let non_pow2_nested_out = redact_embedded_secrets(non_pow2_nested);
    assert_eq!(non_pow2_nested_out, r#"\\"token\\":\\"[REDACTED]\\""#);
    assert!(!non_pow2_nested_out.contains("sec") && !non_pow2_nested_out.contains("ret"));

    // 大量重复 `\"` 夹杂 `\\\"` 与未闭合尾引号仍须严格线性（零 Vec<usize> 预索引分配）。
    let make_mixed = |n: usize| format!(r#"{}\""#, r#"\"\\\"x"#.repeat(n));
    let m_small = make_mixed(5_000);
    let m_large = make_mixed(20_000);
    let t4 = Instant::now();
    let _ = redact_embedded_secrets(&m_small);
    let dm_small = t4.elapsed();
    let t5 = Instant::now();
    let _ = redact_embedded_secrets(&m_large);
    let dm_large = t5.elapsed();
    let m_ratio = dm_large.as_secs_f64() / dm_small.as_secs_f64().max(1e-6);
    assert!(
        m_ratio < 9.0,
        "多层转义混合输入疑似退化为二次复杂度: small={dm_small:?}, large={dm_large:?}, ratio={m_ratio:.2}"
    );
}

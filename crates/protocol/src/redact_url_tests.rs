//! `redact_url` 边界回归测试：IPv4 字面量、`/@host`、百分号编码、多斜杠与二次 `?`/`#`。

use super::redact_url_for_debug;

#[test]
fn redact_url_covers_ipv4_slash_at_host_percent_encoded_and_multi_seg() {
    for (raw, expected, forbidden) in [
        // IPv4 字面量（含 `:port`）且拒绝 `1.2.3` 纯版本号
        (
            "wss://user:pass/@127.0.0.1:8080",
            "wss://[REDACTED]@127.0.0.1:8080",
            &["user", "pass"][..],
        ),
        (
            "user:/pass/@127.0.0.1:8080",
            "[REDACTED]@127.0.0.1:8080",
            &["user", "pass"][..],
        ),
        (
            "https://example.com/r/user:p/secret@127.0.0.1:8080/ws",
            "https://example.com/r/[REDACTED]@127.0.0.1:8080/ws",
            &["user:p", "secret"][..],
        ),
        (
            "https://example.com/r/user:p/v@1.2.3/ws",
            "https://example.com/r/user:p/v@1.2.3/ws",
            &[][..],
        ),
        // `/@<standard_host_or_ipv4>` 矛盾闭合，同时保留 `/@alice` 单标签路径句柄
        (
            "wss://user:1234/@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "1234"][..],
        ),
        (
            "https://example.com/r/user:p/@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:p"][..],
        ),
        (
            "wss://myhub:39780/ws/@alice",
            "wss://myhub:39780/ws/@alice",
            &[][..],
        ),
        // 百分号编码嵌套凭据（`%40`/`%2f`/`%3a`/`%5c`），且不破坏无关路径转义
        (
            "https://example.com/redirect/https%3A%2F%2Fuser%3Apass%40evil.com%2Fws",
            "https://example.com/redirect/https://[REDACTED]@evil.com/ws",
            &["user", "pass"][..],
        ),
        (
            "https://example.com/r/user%3Ap%2fass@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user", "ass"][..],
        ),
        (
            "https://user%3Apass%40relay.example.com/ws",
            "https://[REDACTED]@relay.example.com/ws",
            &["user", "pass"][..],
        ),
        (
            "https://example.com/docs/a%2Fb%20c?token=t",
            "https://example.com/docs/a%2Fb%20c?[REDACTED]",
            &["token=t"][..],
        ),
        // 多斜杠/反斜杠路径凭据与二次 `?`/`#` 残段泄漏
        (
            "https://example.com/r/user:p/a/b@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:p", "/a/", "b@"][..],
        ),
        (
            "https://example.com/r/user:p/a\\b@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:p", "\\b@"][..],
        ),
        (
            "https://example.com/r/user:p//a@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:p", "//a@"][..],
        ),
        (
            "https://example.com/r/user:p/a/b@evil.com/users/bob@example.com",
            "https://example.com/r/[REDACTED]@evil.com/users/bob@example.com",
            &["user:p", "/a/", "b@evil"][..],
        ),
        (
            "wss://user:p/ss?a@b?c@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user:p", "p/ss", "a@b", "b?c"][..],
        ),
        // 前序多段截断 userinfo、数字密码段、`///`、`\` 与 `user/pass/@host`
        (
            "https://example.com/r/user:p/a/b/@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:p", "/a/", "/b/"][..],
        ),
        (
            "wss://user:1234/secret/@evil.com/ws",
            "wss://[REDACTED]@evil.com/ws",
            &["user", "1234", "secret"][..],
        ),
        (
            "wss://user:1234/secret/@127.0.0.1:8080/ws",
            "wss://[REDACTED]@127.0.0.1:8080/ws",
            &["user", "1234", "secret"][..],
        ),
        (
            "https:/user:1234/a/@127.0.0.1:8080",
            "https:/[REDACTED]@127.0.0.1:8080",
            &["user", "1234"][..],
        ),
        (
            "wss://user/pass/@evil.com/ws",
            "wss://[REDACTED]@evil.com/ws",
            &["user", "pass"][..],
        ),
        (
            "wss:///user:1234\\a\\@127.0.0.1:8080",
            "wss:///[REDACTED]@127.0.0.1:8080",
            &["user", "1234"][..],
        ),
        // `@1.2.3`/`@123` 非主机标记绝不短路或提前截断
        (
            "wss://user:pass@1.2.3/a/b@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user:pass", "1.2.3", "/a/b@"][..],
        ),
        (
            "https://example.com/r/user:pass@1.2.3/secret@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:pass", "1.2.3", "secret"][..],
        ),
        (
            "https://example.com/r/user:p/v@1.2.3/secret@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:p", "1.2.3", "secret"][..],
        ),
        // 正常 `#fragment@foo` 与 `?v=1#section@top` 不倒吞域名与路径
        (
            "https://example.com/docs/page#section@top",
            "https://example.com/docs/page#[REDACTED]",
            &["section", "top"][..],
        ),
        (
            "https://example.com/path?v=1#section@top",
            "https://example.com/path?[REDACTED]#[REDACTED]",
            &["v=1", "section", "top"][..],
        ),
        (
            "https://example.com:8443/docs/page#section@top",
            "https://example.com:8443/docs/page#[REDACTED]",
            &["section", "top"][..],
        ),
        // `[ipv6]` 严格校验、不破坏正常路径 `%2F`/`%40`、嵌套编码 `%3F`/`%23` 脱敏
        (
            "https://example.com/r/user:p/x@[]/ws",
            "https://example.com/r/user:p/x@[]/ws",
            &[][..],
        ),
        (
            "https://example.com/r/user:p/x@[::1]junk/ws",
            "https://example.com/r/user:p/x@[::1]junk/ws",
            &[][..],
        ),
        (
            "https://example.com/r/user:p/x@[::1]:8443/ws",
            "https://example.com/r/[REDACTED]@[::1]:8443/ws",
            &["user:p"][..],
        ),
        (
            "https://example.com/docs/a%2Fb%20c?email=alice%40example.com",
            "https://example.com/docs/a%2Fb%20c?[REDACTED]",
            &["alice"][..],
        ),
        (
            "https://example.com/redirect/https%3A%2F%2Fuser%3Apass%40evil.com%2Fws%3Ftoken%3Ds3cr3t",
            "https://example.com/redirect/https://[REDACTED]@evil.com/ws?[REDACTED]",
            &["user", "pass", "s3cr3t"][..],
        ),
        (
            "https://example.com/redirect/https%3A%2F%2Fuser%3Apass%40evil.com%2Fws%23fragsec",
            "https://example.com/redirect/https://[REDACTED]@evil.com/ws#[REDACTED]",
            &["user", "pass", "fragsec"][..],
        ),
        // 拆离 `slash_at_exhausted` 与 `nested_exhausted` 消除跨语义短路漏敏
        (
            "https://intranet/r//user:pass@1.2.3/a/b@evil.com/ws",
            "https://intranet/r//[REDACTED]@evil.com/ws",
            &["user:pass", "1.2.3", "/a/b@"][..],
        ),
        (
            "wss://user/pass//u:p@1.2.3/a/b@evil.com/ws",
            "wss://user/pass//[REDACTED]@evil.com/ws",
            &["u:p", "1.2.3", "/a/b@"][..],
        ),
        // 路径内短主机端口形截断 userinfo 补查 `/@host`（不误伤 `/@alice` 与正常邮箱）
        (
            "https://example.com/r/user:1234/secret/@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user", "1234", "secret"][..],
        ),
        (
            "https://example.com/r/user:1234/secret/@127.0.0.1:8080/ws",
            "https://example.com/r/[REDACTED]@127.0.0.1:8080/ws",
            &["user", "1234", "secret"][..],
        ),
        (
            "https://example.com/r/user:1234///@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user", "1234"][..],
        ),
        (
            "https://example.com/r/user:1234\\secret\\@evil.com\\ws",
            "https://example.com/r/[REDACTED]@evil.com\\ws",
            &["user", "1234", "secret"][..],
        ),
        (
            "myhub:39780/users/bob@example.com",
            "myhub:39780/users/bob@example.com",
            &[][..],
        ),
        // 编码 `%3F`/`%23` 闭环且不破坏合法 `%2F`、不在 `#[REDACTED]` 后拼回 `?`
        (
            "https://example.com/ws%3Ftoken%3Ds3cr3t",
            "https://example.com/ws?[REDACTED]",
            &["s3cr3t", "token"][..],
        ),
        (
            "https://user:pass@evil.com%3Ftoken%3Ds3cr3t",
            "https://[REDACTED]@evil.com?[REDACTED]",
            &["user", "pass", "s3cr3t"][..],
        ),
        (
            "https://user:pass@evil.com%23fragsec",
            "https://[REDACTED]@evil.com#[REDACTED]",
            &["user", "pass", "fragsec"][..],
        ),
        (
            "https://example.com/a%2Fb%23file?tok=secret",
            "https://example.com/a%2Fb#[REDACTED]",
            &["file", "tok", "secret"][..],
        ),
        // `unencoded_qh_userinfo_at` 非主机 `@1.2.3`/`@[]` 跳过 `/` 继续扫
        (
            "https://user:pass?a=1@1.2.3/secret/b@evil.com",
            "https://[REDACTED]@evil.com",
            &["user:pass", "1.2.3", "secret"][..],
        ),
        (
            "https://user:pass#a=1@1.2.3/secret/b@evil.com",
            "https://[REDACTED]@evil.com",
            &["user:pass", "1.2.3", "secret"][..],
        ),
        // 严格 `Ipv6Addr` 校验 + 合法 `#fragment@foo` 豁免 `[ipv6]` 与无 `=` 查询开关
        (
            "https://example.com/r/user:pass@[not-ipv6]/secret@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:pass", "not-ipv6", "secret"][..],
        ),
        (
            "https://example.com/r/user:pass@[a]junk.com/secret@evil.com/ws",
            "https://example.com/r/[REDACTED]@evil.com/ws",
            &["user:pass", "junk.com", "secret"][..],
        ),
        (
            "https://example.com/docs/page?debug#section@top",
            "https://example.com/docs/page?[REDACTED]#[REDACTED]",
            &["debug", "section", "top"][..],
        ),
        (
            "https://[::1]/docs/page#section@evil.com",
            "https://[::1]/docs/page#[REDACTED]",
            &["section", "evil.com"][..],
        ),
        (
            "https://[::1]:8443/docs/page#section@evil.com",
            "https://[::1]:8443/docs/page#[REDACTED]",
            &["section", "evil.com"][..],
        ),
        // 合法裸 IPv6 不误判为截断 userinfo 吞掉主机
        (
            "https://[::1]/users/bob@example.com",
            "https://[::1]/users/bob@example.com",
            &[][..],
        ),
        (
            "https://[2001:db8::1]/users/bob@example.com",
            "https://[2001:db8::1]/users/bob@example.com",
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
fn redact_url_stays_linear_on_repeated_non_host_at_segments() {
    use std::time::Instant;

    for pat in ["//a@1.2.3", "\\\\a@1.2.3"] {
        let make = |n: usize| format!("https://example.com/r/{}", pat.repeat(n));
        let small = make(1_000);
        let large = make(4_000);

        let t0 = Instant::now();
        let _ = redact_url_for_debug(&small);
        let d_small = t0.elapsed();

        let t1 = Instant::now();
        let _ = redact_url_for_debug(&large);
        let d_large = t1.elapsed();

        let ratio = d_large.as_secs_f64() / d_small.as_secs_f64().max(1e-6);
        assert!(
            ratio < 9.0,
            "重复非主机段 {pat:?} 疑似退化为二次复杂度: small={d_small:?}, large={d_large:?}, ratio={ratio:.2}"
        );
    }
}

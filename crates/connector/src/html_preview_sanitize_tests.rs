use std::time::Instant;

use super::*;
use crate::html_preview::{HTML_PREVIEW_BRIDGE_SCRIPT, HtmlPreviewStore, inject_preview_bridge};

#[test]
fn preserves_normal_html_and_non_refresh_meta_tags() {
    let html = concat!(
        "<!DOCTYPE html><html><head>",
        r#"<meta charset="utf-8">"#,
        r#"<meta name="viewport" content="width=device-width,initial-scale=1">"#,
        r#"<meta http-equiv="content-type" content="text/html; charset=utf-8">"#,
        "<title>报告</title>",
        "<style>body{color:#111}</style>",
        "</head><body><p>ok</p><script>const x = 1;</script></body></html>",
    );
    assert_eq!(strip_meta_refresh(html), html);
}

#[test]
fn strips_meta_refresh_variants_and_html_entities() {
    let cases = [
        (
            r#"<html><head><meta http-equiv="refresh" content="0"></head></html>"#,
            r#"<html><head></head></html>"#,
        ),
        (
            r#"<META HTTP-EQUIV = '  ReFrEsH  ' CONTENT="0;url=https://evil.example"/>"#,
            "",
        ),
        (
            r#"<meta http-equiv=refresh content=0><p>ok</p>"#,
            "<p>ok</p>",
        ),
        (
            r#"<meta http-equiv="&#x72;&#x65;fresh" content="0">ok"#,
            "ok",
        ),
        (
            r#"<meta http-equiv="&#x72&#x65;fresh" content="0">ok"#,
            "ok",
        ),
        (r#"<meta http-equiv="&#114efresh" content="0">ok"#, "ok"),
        (
            r#"<meta http-equiv="&Tab;&#x0a;REFRESH&NewLine;" content="0">ok"#,
            "ok",
        ),
        (
            r#"<meta/http-equiv="&#X52;EFRESH" content="0"><p>body</p>"#,
            "<p>body</p>",
        ),
        (
            r#"<!doctype html><html><body><meta http-equiv="refresh" content="0"></body></html>"#,
            r#"<!doctype html><html><body></body></html>"#,
        ),
        (
            r#"<!doctype html><html><body>ok</body></html><meta http-equiv="refresh">"#,
            r#"<!doctype html><html><body>ok</body></html>"#,
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(strip_meta_refresh(input), expected, "input={input}");
    }

    // 非法或溢出数字实体不得回绕成 'r'，命名实体严格区分大小写（&tab;/&newline; 不解码为空白）。
    let overflow = r#"<meta http-equiv="&#x100000072;efresh" content="0">"#;
    assert_eq!(strip_meta_refresh(overflow), overflow);
    let zero = r#"<meta http-equiv="&#0;refresh" content="0">"#;
    assert_eq!(strip_meta_refresh(zero), zero);
    let lower_tab = r#"<meta http-equiv="&tab;refresh&newline;" content="0">"#;
    assert_eq!(strip_meta_refresh(lower_tab), lower_tab);
}

#[test]
fn ignores_turkish_dotted_capital_i_prefix_offset() {
    let prefix = "İ".repeat(32);
    let html = format!(
        r#"<p>{prefix}</p><meta http-equiv="refresh" content="0"><span>{prefix}</span><meta charset="utf-8">"#
    );
    let expected = format!(r#"<p>{prefix}</p><span>{prefix}</span><meta charset="utf-8">"#);
    assert_eq!(strip_meta_refresh(&html), expected);

    // 属性值内的 U+0130 不得折叠为 ASCII 'i'。
    let non_ascii = r#"<meta http-equiv="İrefresh" content="0">"#;
    assert_eq!(strip_meta_refresh(non_ascii), non_ascii);
}

#[test]
fn handles_comments_bogus_comments_and_quoted_fake_tags() {
    let html = concat!(
        r#"<!--><meta http-equiv="refresh" content="0">"#,
        r#"<!---><meta http-equiv="refresh" content="1">"#,
        r#"<!-- comment --!><meta http-equiv="refresh" content="2">"#,
        r#"<?xml version="1.0"?><meta http-equiv="refresh" content="3">"#,
        r#"<!bogus><meta http-equiv="refresh" content="4">"#,
        r#"<div data-a='<meta http-equiv="refresh" content="0">'>ok</div>"#,
        r#"<div data-b="<!--"><meta http-equiv="refresh" content="5"></div>"#,
        r#"<!-- <meta http-equiv="refresh" content="0"> -->"#,
        r#"<div data-c=1'><meta http-equiv="refresh" content="6"></div>"#,
    );
    let expected = concat!(
        r#"<!-->"#,
        r#"<!--->"#,
        r#"<!-- comment --!>"#,
        r#"<?xml version="1.0"?>"#,
        r#"<!bogus>"#,
        r#"<div data-a='<meta http-equiv="refresh" content="0">'>ok</div>"#,
        r#"<div data-b="<!--"></div>"#,
        r#"<!-- <meta http-equiv="refresh" content="0"> -->"#,
        r#"<div data-c=1'></div>"#,
    );
    assert_eq!(strip_meta_refresh(html), expected);
}

#[test]
fn enforces_html5_tag_name_termination_against_disguised_rawtext() {
    for tag in ["script.a", "style!", "title$", "xmp!", "iframe.x"] {
        let html = format!(r#"<{tag}><meta http-equiv="refresh" content="0"></{tag}>"#);
        let expected = format!(r#"<{tag}></{tag}>"#);
        assert_eq!(strip_meta_refresh(&html), expected, "tag={tag}");
    }

    // 真实 RAWTEXT/RCDATA 与 <plaintext> 内部文本必须原样保留。
    for tag in [
        "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes", "noscript",
    ] {
        let html = format!(r#"<{tag}><meta http-equiv="refresh" content="0"></{tag}>"#);
        assert_eq!(strip_meta_refresh(&html), html, "real tag={tag}");
    }
    let plaintext = r#"<plaintext><meta http-equiv="refresh" content="0">"#;
    assert_eq!(strip_meta_refresh(plaintext), plaintext);

    // `</title.a>` 不得提前闭合真实 `<title>`。
    let tricky_close = r#"<title></title.a><meta http-equiv="refresh" content="0"></title>"#;
    assert_eq!(strip_meta_refresh(tricky_close), tricky_close);

    // 闭合标签属性引号内的 `>` 不得提前结束闭合标签。
    let quoted_end =
        r#"<title>x</title data-x=">"><meta http-equiv="refresh" content="0"><p>kept</p>"#;
    assert_eq!(
        strip_meta_refresh(quoted_end),
        r#"<title>x</title data-x=">"><p>kept</p>"#
    );
}

#[test]
fn handles_script_escaped_and_double_escaped_state_machine() {
    // 红队绕过向量：double-escaped 内的 </script> 只退回 escaped，第二个 </script> 才真正关闭脚本。
    let bypass =
        r#"<script><!--<script></script><title></script><meta http-equiv="refresh" content="0">"#;
    assert_eq!(
        strip_meta_refresh(bypass),
        r#"<script><!--<script></script><title></script>"#
    );

    // 正常注释结束 `-->` 后回到 ScriptData，第一个 `</script>` 即关闭脚本。
    let escaped_closed = r#"<script><!--<script></script>--></script><meta http-equiv="refresh">"#;
    assert_eq!(
        strip_meta_refresh(escaped_closed),
        r#"<script><!--<script></script>--></script>"#
    );

    // 双重转义内的 `-->` 仅退回 escaped，后续 `<meta>` 仍属脚本内容。
    let double_dash =
        r#"<script><!--<script>--><meta http-equiv="refresh"></script><meta http-equiv="refresh">"#;
    assert_eq!(
        strip_meta_refresh(double_dash),
        r#"<script><!--<script>--><meta http-equiv="refresh"></script>"#
    );
}

#[test]
fn tracks_svg_and_math_foreign_content_stacks() {
    let cases = [
        (
            r#"<svg><title/><meta http-equiv="refresh" content="0"></svg>"#,
            r#"<svg><title/></svg>"#,
        ),
        (
            r#"<svg><script/><meta http-equiv="refresh" content="0"></svg>"#,
            r#"<svg><script/></svg>"#,
        ),
        (
            r#"<svg><style/><meta http-equiv="refresh" content="0"></svg>"#,
            r#"<svg><style/></svg>"#,
        ),
        (
            r#"<svg><svg><title/></svg><title/></svg><meta http-equiv="refresh">"#,
            r#"<svg><svg><title/></svg><title/></svg>"#,
        ),
        (
            r#"<svg><title>hi</title><meta http-equiv="refresh"></svg>"#,
            r#"<svg><title>hi</title></svg>"#,
        ),
        (
            r#"<svg><![CDATA[</svg><meta http-equiv="refresh">]]></svg><meta http-equiv="refresh">"#,
            r#"<svg><![CDATA[</svg><meta http-equiv="refresh">]]></svg>"#,
        ),
        (
            r#"<math><mtext><title>ok</title><meta http-equiv="refresh"></mtext></math>"#,
            r#"<math><mtext><title>ok</title></mtext></math>"#,
        ),
        (
            r#"<math><annotation-xml encoding="text/html"><title>ok</title><meta http-equiv="refresh"></annotation-xml></math>"#,
            r#"<math><annotation-xml encoding="text/html"><title>ok</title></annotation-xml></math>"#,
        ),
        // HTML 模式中 `<svg/>` 自闭合会立即出栈。
        (
            r#"<svg/><title><meta http-equiv="refresh"></title><meta http-equiv="refresh">"#,
            r#"<svg/><title><meta http-equiv="refresh"></title>"#,
        ),
        // `<annotation-xml>` 仅首个 `encoding` 生效且不做首尾空白裁剪。
        (
            r#"<math><annotation-xml encoding="application/mathml+xml" encoding="text/html"><title/><meta http-equiv="refresh"></annotation-xml></math>"#,
            r#"<math><annotation-xml encoding="application/mathml+xml" encoding="text/html"><title/></annotation-xml></math>"#,
        ),
        (
            r#"<math><annotation-xml encoding="application/mathml+xml" encoding="text/html"></math><title><meta http-equiv="refresh"></title>"#,
            r#"<math><annotation-xml encoding="application/mathml+xml" encoding="text/html"></math><title><meta http-equiv="refresh"></title>"#,
        ),
        (
            r#"<math><annotation-xml encoding=" text/html "><title/><meta http-equiv="refresh"></annotation-xml></math>"#,
            r#"<math><annotation-xml encoding=" text/html "><title/></annotation-xml></math>"#,
        ),
        (
            r#"<math><annotation-xml encoding="&Tab;text/html"><title/><meta http-equiv="refresh"></annotation-xml></math>"#,
            r#"<math><annotation-xml encoding="&Tab;text/html"><title/></annotation-xml></math>"#,
        ),
        // 外来内容中 `</br>` / `</p>` 闭合标签触发 breakout 退回 HTML 模式。
        (
            r#"<svg></p><title><meta http-equiv="refresh"></title><meta http-equiv="refresh"></svg>"#,
            r#"<svg></p><title><meta http-equiv="refresh"></title></svg>"#,
        ),
        (
            r#"<svg></br><style><meta http-equiv="refresh"></style><meta http-equiv="refresh"></svg>"#,
            r#"<svg></br><style><meta http-equiv="refresh"></style></svg>"#,
        ),
        // 无内层 HTML special 阻断时，外层 `</svg>`/`</math>` 穿透弹出集成点。
        (
            r#"<svg><foreignObject></svg><title><meta http-equiv="refresh"></title>"#,
            r#"<svg><foreignObject></svg><title><meta http-equiv="refresh"></title>"#,
        ),
        (
            r#"<math><mtext></math><title><meta http-equiv="refresh"></title>"#,
            r#"<math><mtext></math><title><meta http-equiv="refresh"></title>"#,
        ),
        // 嵌套外来元素遇 `</foreignObject>` 向上弹出至对应集成点，回到外层 `<svg>`。
        (
            r#"<svg><svg><foreignObject><svg></foreignObject></svg><title><meta http-equiv="refresh"></title>"#,
            r#"<svg><svg><foreignObject><svg></foreignObject></svg><title></title>"#,
        ),
        // 集成点内未闭合 HTML special（如 `<div>`）阻断 `</foreignObject>` 及外层 `</svg>`。
        (
            r#"<svg><foreignObject><div></foreignObject><title><meta http-equiv="refresh"></title></svg>"#,
            r#"<svg><foreignObject><div></foreignObject><title><meta http-equiv="refresh"></title></svg>"#,
        ),
        (
            r#"<svg><svg><foreignObject><div><svg></foreignObject></svg><title><meta http-equiv="refresh"></title>"#,
            r#"<svg><svg><foreignObject><div><svg></foreignObject></svg><title><meta http-equiv="refresh"></title>"#,
        ),
        (
            r#"<svg><svg><foreignObject><div></div><svg></foreignObject></svg><title><meta http-equiv="refresh"></title>"#,
            r#"<svg><svg><foreignObject><div></div><svg></foreignObject></svg><title></title>"#,
        ),
        // 急闭短注释与 `<!-->`/`<!--->` 后紧跟外来内容与 refresh 标签。
        (
            r#"<!--><!---><svg><title/></svg><meta http-equiv="refresh">"#,
            r#"<!--><!---><svg><title/></svg>"#,
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(strip_meta_refresh(input), expected, "input={input}");
    }
    // 确认 `HTML_SPECIAL_TAGS` 保持严格升序，保障二分查找正确。
    assert!(lexer::html_special_tag_id(b"div").is_some());
    assert!(lexer::html_special_tag_id(b"p") == Some(lexer::HTML_SPECIAL_P_ID));
    assert!(lexer::html_special_tag_id(b"span").is_none());
}

#[test]
fn inject_pipeline_strips_refresh_and_preserves_bridge_position() {
    let html = concat!(
        "<!DOCTYPE html><html><head>",
        r#"<meta http-equiv="refresh" content="0">"#,
        r#"<meta charset="utf-8">"#,
        "</head><body><meta http-equiv='refresh' content='1'><p>ok</p></body></html>",
    );
    let injected = inject_preview_bridge(html);
    let after_head = "<!DOCTYPE html><html><head>".len();
    assert!(injected.starts_with("<!DOCTYPE html><html><head>"));
    assert!(injected[after_head..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(!injected.to_ascii_lowercase().contains("http-equiv"));
    assert!(injected.contains(r#"<meta charset="utf-8">"#));

    let store = HtmlPreviewStore::new();
    let handle = store.register(html.into()).expect("register");
    let resp = crate::html_preview::build_http_preview_response(&store, "GET", &handle.url);
    let body = std::str::from_utf8(&resp.body).expect("utf8");
    assert_eq!(resp.status, 200);
    assert!(!body.to_ascii_lowercase().contains("http-equiv"));
}

#[test]
fn linear_time_on_large_adversarial_inputs() {
    let payloads = [
        "<".repeat(120_000),
        "-".repeat(120_000),
        format!("<!--{}", "-".repeat(120_000)),
        format!("<script><!--{}", "-".repeat(120_000)),
        format!("{}{}", "<svg>".repeat(25_000), "</math>".repeat(25_000)),
        format!(
            "<svg><foreignObject>{}{}",
            "<div>".repeat(20_000),
            "</p></foreignObject>".repeat(10_000)
        ),
        format!(
            "{}{}",
            "<script><!--<script>".repeat(6_000),
            "</script><meta http-equiv=refresh>"
        ),
        format!(
            "{}{}",
            r#"<meta http-equiv="&#x72;&#x65;fresh">"#.repeat(4_000),
            "<p>done</p>"
        ),
        format!("{}<meta a=\"unclosed", "a".repeat(120_000)),
        format!(
            "{}{}",
            "<!-- foo --!>".repeat(10_000),
            "<meta http-equiv=refresh>"
        ),
    ];
    let start = Instant::now();
    for payload in &payloads {
        let out = strip_meta_refresh(payload);
        assert!(out.len() <= payload.len());
    }
    assert!(
        start.elapsed().as_secs() < 2,
        "100KB+ 恶意构造输入必须在亚秒/2s 内线性完成，实际 {:?}",
        start.elapsed()
    );
}

#[test]
fn strips_meta_refresh_inside_mathml_text_integration_mglyph_and_malignmark() {
    // HTML5 §13.2.6.1：MathML 文本集成点（mi/mo/mn/ms/mtext）内的非自闭合 <mglyph>/<malignmark>
    // 留在 MathML 命名空间，内部 <style>/<script>/<title> 非 HTML RAWTEXT，不得绕过 meta refresh 清洗。
    let cases = [
        (
            r#"<math><mtext><mglyph><style><meta http-equiv="refresh" content="0;url=https://evil.example"></style></mglyph></mtext></math>"#,
            r#"<math><mtext><mglyph><style></style></mglyph></mtext></math>"#,
        ),
        (
            r#"<math><mtext><malignmark><style><meta http-equiv="refresh" content="0;url=https://evil.example"></style></malignmark></mtext></math>"#,
            r#"<math><mtext><malignmark><style></style></malignmark></mtext></math>"#,
        ),
        (
            r#"<math><mi><mglyph><script><meta http-equiv="&#x72;efresh" content="0;url=javascript:alert(1)"></script></mglyph></mi></math>"#,
            r#"<math><mi><mglyph><script></script></mglyph></mi></math>"#,
        ),
        (
            r#"<math><mo><malignmark><script><meta data-x=">" HTTP-EQUIV=' &Tab;REFRESH ' content="0;url=https://evil.example"></script></malignmark></mo></math>"#,
            r#"<math><mo><malignmark><script></script></malignmark></mo></math>"#,
        ),
        (
            r#"<math><mn><mglyph><title><meta http-equiv="refresh" content="0"></title></mglyph></mn></math>"#,
            r#"<math><mn><mglyph><title></title></mglyph></mn></math>"#,
        ),
        (
            r#"<math><ms><malignmark><style><meta http-equiv="refresh" content="0"></style></malignmark></ms></math>"#,
            r#"<math><ms><malignmark><style></style></malignmark></ms></math>"#,
        ),
        // 同名嵌套 <mglyph> 闭合内层后仍处于外层 MathML 外来内容态，不得提前退回 HTML RAWTEXT。
        (
            r#"<math><mtext><mglyph><mglyph></mglyph><style><meta http-equiv="refresh" content="0"></style></mglyph></mtext></math>"#,
            r#"<math><mtext><mglyph><mglyph></mglyph><style></style></mglyph></mtext></math>"#,
        ),
        // 自闭合 <mglyph/> 与正常闭合 </mglyph> 后回到 MathML 文本集成点，后续 <style> 保持 HTML RAWTEXT。
        (
            r#"<math><mtext><mglyph/><style><meta http-equiv="refresh" content="0"></style></mtext></math>"#,
            r#"<math><mtext><mglyph/><style><meta http-equiv="refresh" content="0"></style></mtext></math>"#,
        ),
        (
            r#"<math><mtext><mglyph></mglyph><style><meta http-equiv="refresh" content="0"></style></mtext></math>"#,
            r#"<math><mtext><mglyph></mglyph><style><meta http-equiv="refresh" content="0"></style></mtext></math>"#,
        ),
        // <mglyph> 内遇到危险属性 breakout 标签（<font color="red">）会退回 HTML 模式，其后 <style> 为 HTML RAWTEXT。
        (
            r#"<math><mtext><mglyph><font color="red"><style><meta http-equiv="refresh" content="0"></style></font></mglyph></mtext></math>"#,
            r#"<math><mtext><mglyph><font color="red"><style><meta http-equiv="refresh" content="0"></style></font></mglyph></mtext></math>"#,
        ),
        // 非 MathML 文本集成点（如 SVG <title> 或 HTML <div>）内的 <mglyph> 属于 HTML 元素，不影响后续 RAWTEXT。
        (
            r#"<svg><title><mglyph><style><meta http-equiv="refresh" content="0"></style></mglyph></title></svg>"#,
            r#"<svg><title><mglyph><style><meta http-equiv="refresh" content="0"></style></mglyph></title></svg>"#,
        ),
        (
            r#"<math><mtext><div><mglyph><style><meta http-equiv="refresh" content="0"></style></mglyph></div></mtext></math>"#,
            r#"<math><mtext><div><mglyph><style><meta http-equiv="refresh" content="0"></style></mglyph></div></mtext></math>"#,
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(strip_meta_refresh(input), expected, "input={input}");
    }
}

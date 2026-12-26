use serde_json::json;

use super::*;

#[test]
fn parses_codex_async_and_claude_multi_questions() {
    let codex = json!([
        { "title": "你想让我接下来做什么？", "options": ["方案A", "方案B"] }
    ]);
    let parsed = parse_structured_questions(codex.as_array().expect("arr")).expect("parsed");
    assert_eq!(parsed.items.len(), 1);
    assert_eq!(parsed.items[0].prompt, "你想让我接下来做什么？");
    assert_eq!(parsed.items[0].options.len(), 2);

    let claude = json!([
        {
            "question": "选择部署方式",
            "multiSelect": false,
            "options": [{ "label": "Docker", "description": "容器部署" }, { "label": "Binary" }]
        },
        {
            "question": "需要哪些模块？",
            "multiSelect": true,
            "options": [{ "label": "Relay" }, { "label": "Docs" }]
        }
    ]);
    let multi = parse_structured_questions(claude.as_array().expect("arr")).expect("multi");
    assert_eq!(multi.items.len(), 2);
    assert!(!multi.items[0].multi_select);
    assert!(multi.items[1].multi_select);
    assert_eq!(multi.items[0].options[0].label, "Docker — 容器部署");

    let mapped = decode_answers_by_key(&multi.keys, "1. Docker\n2. Relay、Docs");
    assert_eq!(
        mapped,
        vec![
            ("选择部署方式".to_owned(), "Docker".to_owned()),
            ("需要哪些模块？".to_owned(), "Relay、Docs".to_owned()),
        ]
    );
}

#[test]
fn agy_accepts_numbered_labels_but_not_versions_or_blank_options() {
    let parsed = parse_numbered_question_text("如何安装？\n1. 源码\n2) 二进制\n* 10.\t容器")
        .expect("编号选项");
    let labels: Vec<_> = parsed.items[0]
        .options
        .iter()
        .map(|o| o.label.as_str())
        .collect();
    assert_eq!(labels, ["源码", "二进制", "容器"]);
    for invalid in [
        "1.2",
        "2.3.0 更新",
        "1)选项",
        "1.  ",
        "1)\t",
        ". 空",
        "A. 字母",
    ] {
        assert_eq!(parse_numbered_option_line(invalid), None, "{invalid}");
    }
}

#[test]
fn parses_agy_numbered_question_blocks() {
    let text = "\n设置页怎么处理？\n- [1] 做成真实功能\n- [2] 删掉按钮\n\n本轮要做哪些？\n- [1] wss-relay\n- [2] README\n";
    let parsed = parse_numbered_question_text(text).expect("parsed");
    assert_eq!(parsed.items.len(), 2);
    assert_eq!(parsed.items[0].prompt, "设置页怎么处理？");
    assert_eq!(parsed.items[0].options.len(), 2);
    assert!(!parsed.items[0].multi_select);
    assert!(parsed.items[1].multi_select);
    assert_eq!(parsed.items[1].options[1].label, "README");

    let fallback = parse_question_or_prompt(&json!({ "prompt": "输入分支名" }), Some("answer"))
        .expect("fallback prompt");
    assert_eq!(fallback.items.len(), 1);
    assert_eq!(fallback.items[0].prompt, "输入分支名");
    assert_eq!(fallback.keys, vec!["answer"]);
}

#[test]
fn keeps_contiguous_ids_avoids_optionless_bleed_and_tightens_multi_select_heuristic() {
    let structured = json!([
        { "question": "   ", "options": ["ignored"] },
        { "question": "有效问题", "options": ["", { "label": "  " }, "A", "B"] }
    ]);
    let parsed = parse_structured_questions(structured.as_array().expect("arr")).expect("ok");
    assert_eq!(parsed.items.len(), 1);
    assert_eq!(parsed.items[0].id, "q-0");
    assert_eq!(parsed.items[0].options[0].id, "opt-0");
    assert_eq!(parsed.items[0].options[1].id, "opt-1");

    let text = "先确认以下几点：\n- [1]   \n\n目标环境？\n\n- [1] 本地\n- [2] 线上\n";
    let numbered = parse_numbered_question_text(text).expect("numbered");
    assert_eq!(numbered.items.len(), 1);
    assert_eq!(numbered.items[0].prompt, "目标环境？");
    assert_eq!(numbered.items[0].options.len(), 2);

    assert!(!detect_multi_select_hint("Enable multiple workers?"));
    assert!(!detect_multi_select_hint("以下哪些方案最合适？（单选）"));
    assert!(detect_multi_select_hint("Select multiple options"));
    assert!(detect_multi_select_hint("需要启用哪些插件？"));
}

#[test]
fn numbered_question_headings_and_prose_lists_are_classified_accurately() {
    let headed = parse_numbered_question_text(
        "1. 选择部署方式？\n- [1] Docker\n- [2] Binary\n\n2. 目标环境？\n- [1] 本地\n- [2] 线上\n",
    )
    .expect("应解析带编号的提问标题");
    assert_eq!(headed.items.len(), 2);
    assert_eq!(headed.items[0].prompt, "选择部署方式？");
    assert_eq!(headed.items[1].prompt, "目标环境？");

    let prose = "已完成以下变更：\n1. 修复解析逻辑\n2. 补充单元测试\n";
    assert!(
        parse_numbered_question_text(prose).is_none(),
        "普通说明编号列表不得误判为提问卡"
    );
}

#[test]
fn multi_question_answers_do_not_hijack_versions_times_or_embedded_lists() {
    let keys = vec!["版本与时间".to_owned(), "发布方式".to_owned()];
    let raw = "1. 升级到\n2.0.1\n10:30 发布\n3. 备注信息\n2. 灰度发布";
    let mapped = decode_answers_by_key(&keys, raw);
    assert_eq!(
        mapped,
        vec![
            (
                "版本与时间".to_owned(),
                "升级到\n2.0.1\n10:30 发布\n3. 备注信息".to_owned(),
            ),
            ("发布方式".to_owned(), "灰度发布".to_owned()),
        ]
    );
    assert_eq!(parse_answer_line("2.0.1", 10), None);
    assert_eq!(parse_answer_line("10:30", 12), None);
    assert_eq!(parse_answer_line("0. 无效题号", 2), None);
    assert_eq!(parse_answer_line("3. 越界题号", 2), None);
    assert_eq!(parse_answer_line("2.", 2), Some((2, "")));
    assert_eq!(parse_answer_line("2:\t灰度", 2), Some((2, "灰度")));
    assert_eq!(parse_answer_line("1、方案A", 2), Some((1, "方案A")));
    assert_eq!(parse_answer_line("2、 方案B", 2), Some((2, "方案B")));

    let no_leading_nl = decode_answers_by_key(&keys, "1.\n首行内容\n2、直接灰度");
    assert_eq!(
        no_leading_nl,
        vec![
            ("版本与时间".to_owned(), "首行内容".to_owned()),
            ("发布方式".to_owned(), "直接灰度".to_owned()),
        ]
    );

    // 缩进或重复编号的内嵌列表不得静默丢弃用户内容。
    let embedded = "1. 方案A\n  1. 步骤一\n  2. 步骤二\n1. 补充说明\n2. 灰度发布";
    let mapped_embedded = decode_answers_by_key(&keys, embedded);
    assert_eq!(
        mapped_embedded,
        vec![
            (
                "版本与时间".to_owned(),
                "方案A\n1. 步骤一\n2. 步骤二\n1. 补充说明".to_owned()
            ),
            ("发布方式".to_owned(), "灰度发布".to_owned()),
        ]
    );
}

#[test]
fn structured_question_aliases_fall_back_past_null_and_empty_primary_keys() {
    let raw = json!([{
        "question": null,
        "title": "   ",
        "prompt": "别名题干",
        "multiSelect": null,
        "multi_select": true,
        "options": [
            { "label": null, "value": "选项一" },
            { "label": "", "value": "选项二" }
        ]
    }]);
    let parsed = parse_structured_questions(raw.as_array().expect("arr")).expect("应回退别名字段");
    assert_eq!(parsed.items[0].prompt, "别名题干");
    assert!(parsed.items[0].multi_select);
    assert_eq!(parsed.items[0].options[0].label, "选项一");
    assert_eq!(parsed.items[0].options[1].label, "选项二");
}

#[test]
fn v50_097_215_806_negated_multi_select_reply_question_and_large_keys() {
    assert!(!detect_multi_select_hint("以下方案请选择（不要多选）"));
    assert!(has_numbered_answer_line(2, "1. host\n2. 8080"));
    assert!(!has_numbered_answer_line(2, "db.internal"));

    let q = parse_numbered_question_text("请回复你要用哪个？\n- [1] A\n- [2] B").expect("question");
    assert_eq!(q.items[0].prompt, "请回复你要用哪个？");

    let keys: Vec<String> = (1..=2000).map(|i| format!("k{i}")).collect();
    let raw: String = (1..=2000)
        .map(|i| format!("{i}. v{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let decoded = decode_answers_by_key(&keys, &raw);
    assert_eq!(decoded.len(), 2000);
    assert_eq!(decoded[0], ("k1".to_owned(), "v1".to_owned()));
    assert_eq!(decoded[1999], ("k2000".to_owned(), "v2000".to_owned()));
}

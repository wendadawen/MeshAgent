use super::*;

fn lcs_distance(a: &[u32], b: &[u32]) -> usize {
    let mut dp = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in 0..a.len() {
        for j in 0..b.len() {
            dp[i + 1][j + 1] = if a[i] == b[j] {
                dp[i][j] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    a.len() + b.len() - 2 * dp[a.len()][b.len()]
}

#[test]
fn distant_edits_in_large_file_emit_compact_multi_hunk_diff_instead_of_fake_mass_delete() {
    let mut old_lines: Vec<String> = (1..=600).map(|i| format!("line_{i} = {i}")).collect();
    let mut new_lines = old_lines.clone();
    // 顶部与底部相隔 500+ 行各改几行，模拟大文件远距多点编辑。
    new_lines[10] = "line_11 = 11_updated".to_string();
    new_lines.insert(11, "extra_top = True".to_string());
    new_lines[550] = "line_550 = 550_updated".to_string();
    new_lines.insert(551, "extra_bottom_1 = 1".to_string());
    new_lines.insert(552, "extra_bottom_2 = 2".to_string());
    old_lines.push(String::new());
    new_lines.push(String::new());

    let diff = format_text_diff(
        "src/core/parser/tokenizer.py",
        Some(&old_lines.join("\n")),
        Some(&new_lines.join("\n")),
    )
    .unwrap();

    let hunks = diff.lines().filter(|l| l.starts_with("@@ ")).count();
    let added = diff
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++ "))
        .count();
    let removed = diff
        .lines()
        .filter(|l| l.starts_with('-') && !l.starts_with("--- "))
        .count();

    assert_eq!(
        hunks, 2,
        "两处相距 500 行的编辑应拆成 2 个紧凑 hunk:\n{diff}"
    );
    assert_eq!(added, 5, "实际新增 5 行（2 处修改 + 3 行插入）:\n{diff}");
    assert_eq!(removed, 2, "实际删除 2 行（2 处修改旧行）:\n{diff}");
}

#[test]
fn huge_single_hunk_rewrite_splits_budget_fairly_without_starving_additions() {
    let old = (1..=1600)
        .map(|i| format!("old_line_{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let new = (1..=1600)
        .map(|i| format!("new_line_{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let diff = format_text_diff("big.py", Some(&old), Some(&new)).unwrap();
    let added = diff
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++ "))
        .count();
    let removed = diff
        .lines()
        .filter(|l| l.starts_with('-') && !l.starts_with("--- "))
        .count();
    assert!(added >= 500, "超大整文件改写不得饿死新增行，added={added}");
    assert!(
        removed >= 500,
        "超大整文件改写应保留对等删除行，removed={removed}"
    );
    assert!(
        diff.contains(&format!("@@ -1,{removed} +1,{added} @@")),
        "hunk 头必须与实际输出行数严格一致"
    );
}

#[test]
fn myers_matches_exact_lcs_and_roundtrips_on_randomized_sequences() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    for _ in 0..200 {
        let alphabet = ((next_u64() % 6) + 2) as u32;
        let n = (next_u64() % 30) as usize;
        let m = (next_u64() % 30) as usize;
        let a: Vec<u32> = (0..n).map(|_| (next_u64() as u32) % alphabet).collect();
        let b: Vec<u32> = (0..m).map(|_| (next_u64() as u32) % alphabet).collect();

        let mut ops = Vec::new();
        myers_diff(&a, &b, 0, 0, &mut ops);

        let mut rec_a = Vec::new();
        let mut rec_b = Vec::new();
        let mut edits = 0usize;
        for op in ops {
            match op {
                EditOp::Equal(i, j) => {
                    assert_eq!(a[i], b[j]);
                    rec_a.push(a[i]);
                    rec_b.push(b[j]);
                }
                EditOp::Delete(i) => {
                    rec_a.push(a[i]);
                    edits += 1;
                }
                EditOp::Insert(j) => {
                    rec_b.push(b[j]);
                    edits += 1;
                }
            }
        }
        assert_eq!(rec_a, a, "还原旧序列失败");
        assert_eq!(rec_b, b, "还原新序列失败");
        assert_eq!(edits, lcs_distance(&a, &b), "Myers 应产出最优最短编辑脚本");
    }
}

#[test]
fn format_text_diff_distinguishes_none_from_empty_text_and_claude_result_diff_is_three_state() {
    use crate::diff_util::{
        ClaudeToolResultDiff, extract_claude_edit_input_diff, extract_claude_tool_result_diff,
    };

    // 1) 已有文件删除片段（old=Some("a\n"), new=Some("")）必须是 a/ -> b/，严禁误报 +++ /dev/null。
    let snippet_del =
        format_text_diff("src/lib.rs", Some("fn dead() {}\n"), Some("")).expect("删片段 diff");
    assert!(snippet_del.starts_with("--- a/src/lib.rs\n+++ b/src/lib.rs\n"));
    assert!(!snippet_del.contains("/dev/null"));

    // 2) 向空已有文件插入内容（old=Some(""), new=Some("x\n")）必须是 a/ -> b/，严禁误报 --- /dev/null。
    let insert_into_empty =
        format_text_diff("src/lib.rs", Some(""), Some("let x = 1;\n")).expect("空文件插入 diff");
    assert!(insert_into_empty.starts_with("--- a/src/lib.rs\n+++ b/src/lib.rs\n"));

    // 3) 真正新建空文件（old=None, new=Some("")）与删除空文件（old=Some(""), new=None）均保留 /dev/null 头。
    let create_empty = format_text_diff("src/empty.rs", None, Some("")).expect("新建空文件 diff");
    assert_eq!(
        create_empty,
        "--- /dev/null\n+++ b/src/empty.rs\n@@ -0,0 +0,0 @@"
    );
    let delete_empty = format_text_diff("src/empty.rs", Some(""), None).expect("删除空文件 diff");
    assert_eq!(
        delete_empty,
        "--- a/src/empty.rs\n+++ /dev/null\n@@ -0,0 +0,0 @@"
    );
    assert!(format_text_diff("src/empty.rs", Some(""), Some("")).is_none());

    // 4) Claude Write 无改动（structuredPatch 为空或 originalFile == content）返回 NoChange，禁止回退伪造整文件新建。
    let no_change_res = serde_json::json!({
        "type": "update",
        "filePath": "src/app.rs",
        "structuredPatch": [],
        "originalFile": "fn main() {}\n",
        "content": "fn main() {}\n"
    });
    assert_eq!(
        extract_claude_tool_result_diff(Some(&no_change_res), Some("w1"), Some("src/app.rs")),
        ClaudeToolResultDiff::NoChange
    );

    // 5) 多 tool_result 同帧或路径不匹配时返回 Absent，杜绝串包；NotebookEdit 支持 notebook_path。
    assert_eq!(
        extract_claude_tool_result_diff(Some(&no_change_res), Some("w1"), Some("src/other.rs")),
        ClaudeToolResultDiff::Absent
    );
    let nb_diff = extract_claude_edit_input_diff(
        "NotebookEdit",
        &serde_json::json!({
            "notebook_path": "analysis.ipynb",
            "edit_mode": "delete",
            "old_source": "import os\n"
        }),
    )
    .expect("NotebookEdit delete diff");
    assert!(nb_diff.starts_with("--- a/analysis.ipynb\n+++ b/analysis.ipynb\n"));
    assert!(!nb_diff.contains("/dev/null"));
}

#[test]
fn respects_48k_guard_for_huge_single_lines_and_detects_crlf_and_trailing_newline_changes() {
    // 1) 单行超大文本（新建与修改）均严格受 48 KiB 护栏约束。
    let huge_old = "a".repeat(120 * 1024);
    let huge_new = "b".repeat(120 * 1024);
    let created = format_text_diff("bundle.min.js", None, Some(&huge_new)).expect("create diff");
    assert!(created.len() <= MAX_DIFF_BYTES, "len={}", created.len());
    let edited =
        format_text_diff("bundle.min.js", Some(&huge_old), Some(&huge_new)).expect("edit diff");
    assert!(edited.len() <= MAX_DIFF_BYTES, "len={}", edited.len());
    assert!(edited.contains("\n-") && edited.contains("\n+"));
    let nl = format_text_diff("long", Some(&(huge_old + "\n")), Some(&huge_new)).expect("patch");
    assert!(nl.len() <= MAX_DIFF_BYTES && nl.contains("No newline"));

    // 2) 多 hunk 耗尽预算后剩余不足 1 KiB 时，half_bytes 不得翻倍撑破 48 KiB 护栏。
    let old_lines: Vec<String> = (0..1200).map(|i| format!("same_{i}")).collect();
    let mut new_lines = old_lines.clone();
    new_lines[0] = "x".repeat(47 * 1024);
    new_lines[1199] = "y".repeat(4 * 1024);
    let multi = format_text_diff(
        "multi.txt",
        Some(&old_lines.join("\n")),
        Some(&new_lines.join("\n")),
    )
    .expect("multi diff");
    assert!(multi.len() <= MAX_DIFF_BYTES, "len={}", multi.len());

    // 3) CRLF -> LF 与尾换行变更不得误报 None / NoChange。
    let crlf = format_text_diff("win.txt", Some("a\r\nb\r\n"), Some("a\nb\n")).expect("crlf diff");
    assert!(crlf.contains("-a\r\n") && crlf.contains("+a"));

    let trail_rm =
        format_text_diff("nl.txt", Some("a\nb\n"), Some("a\nb")).expect("trailing nl removed");
    assert!(trail_rm.contains("No newline at end of file"));
    let trail_add =
        format_text_diff("nl.txt", Some("a\nb"), Some("a\nb\n")).expect("trailing nl added");
    assert!(trail_add.contains("No newline at end of file"));

    let crlf_res = serde_json::json!({
        "type": "update",
        "filePath": "win.txt",
        "structuredPatch": [],
        "originalFile": "a\r\n",
        "content": "a\n"
    });
    assert!(matches!(
        crate::diff_util::extract_claude_tool_result_diff(Some(&crlf_res), None, Some("win.txt")),
        crate::diff_util::ClaudeToolResultDiff::Patch(_)
    ));
}

#[test]
fn sanitizes_header_path_emits_no_newline_on_combined_edit_and_keeps_hunk_aligned() {
    // 路径含换行符不得注入伪造 +++ 头行。
    let injected = format_text_diff("a.rs\n+++ b/evil.rs", Some("x\n"), Some("y\n")).expect("diff");
    assert_eq!(
        injected.lines().filter(|l| l.starts_with("+++ ")).count(),
        1,
        "不得注入额外 +++ 头行:\n{injected}"
    );

    // 末行内容与尾换行同时变更时必须输出 \ No newline at end of file。
    let combined = format_text_diff("end.txt", Some("a\nb\n"), Some("a\nB")).expect("diff");
    assert!(
        combined.contains("-b\n+B\n\\ No newline at end of file"),
        "got:\n{combined}"
    );
    let suffix_nl = format_text_diff("end2.txt", Some("x\nsame\n"), Some("y\nsame")).expect("diff");
    assert!(
        suffix_nl.contains("\\ No newline at end of file"),
        "got:\n{suffix_nl}"
    );

    // 前置超大上下文被跳过时 @@ 起始行号必须指向首个实际输出行，且中段上下文不被静默丢弃。
    let huge_ctx = "c".repeat(50 * 1024);
    let old = format!("{huge_ctx}\nkeep\nold1\nmid1\nmid2\nmid3\nold2\n");
    let new = format!("{huge_ctx}\nkeep\nnew1\nmid1\nmid2\nmid3\nnew2\n");
    let diff = format_text_diff("bigctx.txt", Some(&old), Some(&new)).expect("diff");
    assert!(
        diff.contains("@@ -2,") || diff.contains("@@ -3,"),
        "跳过前置 50K 上下文后行号必须前移:\n{diff}"
    );
}

#[test]
fn truncated_change_stops_before_splicing_trailing_context_and_later_edits() {
    // 第一段改动触发截断后，紧随其后的中段上下文与第二段改动不得被错位拼进同一个截断 hunk。
    let mut old_lines: Vec<String> = (0..1300).map(|i| format!("old_block1_{i}")).collect();
    let mut new_lines: Vec<String> = (0..1300).map(|i| format!("new_block1_{i}")).collect();
    for mid in ["MID_CTX_1", "MID_CTX_2"] {
        old_lines.push(mid.to_owned());
        new_lines.push(mid.to_owned());
    }
    old_lines.push("SECOND_BLOCK_OLD".to_owned());
    new_lines.push("SECOND_BLOCK_NEW".to_owned());

    let diff = format_text_diff(
        "spliced.txt",
        Some(&old_lines.join("\n")),
        Some(&new_lines.join("\n")),
    )
    .expect("diff");
    assert!(
        !diff.contains(" MID_CTX_1"),
        "截断改动后不得继续拼接中段上下文:\n{diff}"
    );
    assert!(
        !diff.contains("SECOND_BLOCK_OLD") && !diff.contains("SECOND_BLOCK_NEW"),
        "截断改动后不得继续拼接后续改动块:\n{diff}"
    );
}

#[test]
fn preview_long_replacement_with_context_shows_changed_lines() {
    let make = |ch: &str| format!("a\nb\nc\n{}\nd\ne\nf\n", ch.repeat(25000));
    let patch = format_text_diff("d.js", Some(&make("a")), Some(&make("b"))).expect("patch");
    assert!(patch.contains("\n-aaa") && patch.contains("\n+bbb"));
    assert!(patch.len() <= MAX_DIFF_BYTES);
}

#[test]
fn preview_newline_change_outside_first_edit_context() {
    let patch = format_text_diff(
        "d.js",
        Some("a\n2\n3\n4\n5\n6\n7\n"),
        Some("b\n2\n3\n4\n5\n6\n7"),
    )
    .expect("patch");
    assert!(patch.contains("-7\n+7\n\\ No newline"), "{patch}");
}

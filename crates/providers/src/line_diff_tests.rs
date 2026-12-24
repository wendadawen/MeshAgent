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
    // 顶部与底部相隔 500+ 行各改几行，模拟 mrope.py / paddleocr_vl.py 真实编辑。
    new_lines[10] = "line_11 = 11_updated".to_string();
    new_lines.insert(11, "extra_top = True".to_string());
    new_lines[550] = "line_550 = 550_updated".to_string();
    new_lines.insert(551, "extra_bottom_1 = 1".to_string());
    new_lines.insert(552, "extra_bottom_2 = 2".to_string());
    old_lines.push(String::new());
    new_lines.push(String::new());

    let diff = format_text_diff(
        "vllm/model_executor/layers/rotary_embedding/mrope.py",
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

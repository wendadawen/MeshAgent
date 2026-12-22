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

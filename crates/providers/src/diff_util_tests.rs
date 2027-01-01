use serde_json::json;

use super::*;

#[test]
fn formats_create_edit_delete_and_acp_diff_blocks() {
    let created = format_text_diff("src/new.rs", None, Some("fn a() {}\n")).unwrap();
    assert!(created.contains("--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,1 @@\n+fn a() {}"));

    let edited = format_text_diff(
        "src/lib.rs",
        Some("a\nb\nc\nd\nold\ne\nf\ng\nh\n"),
        Some("a\nb\nc\nd\nnew\ne\nf\ng\nh\n"),
    )
    .unwrap();
    assert!(edited.contains("@@ -2,7 +2,7 @@"));
    assert!(edited.contains("-old\n+new"));
    assert!(!edited.contains("\n a\n"));

    let acp = extract_acp_diff_content(&json!({
        "content": [{
            "type": "diff",
            "path": "src/config/settings.py",
            "oldText": "X = 1\n",
            "newText": "X = 2\n"
        }]
    }))
    .unwrap();
    assert!(acp.contains("--- a/src/config/settings.py\n+++ b/src/config/settings.py"));
    assert!(acp.contains("-X = 1\n+X = 2"));
}

#[test]
fn extracts_claude_structured_patch_and_normalizes_codex_bare_diff() {
    let msg = json!({
        "toolUseResult": {
            "filePath": "src/app.ts",
            "structuredPatch": [{
                "oldStart": 10,
                "oldLines": 2,
                "newStart": 10,
                "newLines": 2,
                "lines": [" const a = 1;", "-const b = 2;", "+const b = 3;"]
            }]
        }
    });
    let patch = match extract_claude_tool_result_diff(msg.get("toolUseResult"), None, None) {
        ClaudeToolResultDiff::Patch(p) => p,
        other => panic!("expected Patch, got {other:?}"),
    };
    assert!(patch.contains("@@ -10,2 +10,2 @@"));
    assert!(patch.contains("-const b = 2;\n+const b = 3;"));

    let codex = normalize_file_patch("src/main.rs", "+println!(\"hi\");");
    assert!(codex.contains("--- a/src/main.rs\n+++ b/src/main.rs\n@@ -0,0 +1,1 @@"));
}

#[test]
fn normalize_file_patch_preserves_context_spaces_and_handles_deleted_dash_comments() {
    let with_hunk = normalize_file_patch(
        "src/a.rs",
        "\r\n@@ -1,3 +1,3 @@\n fn a() {}\n-let x = 1;\n+let x = 2;\n \r\n",
    );
    assert_eq!(
        with_hunk,
        "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@\n fn a() {}\n-let x = 1;\n+let x = 2;\n "
    );

    let bare_context = normalize_file_patch("src/b.rs", " fn keep() {}\n-old\n+new\n \n");
    assert_eq!(
        bare_context,
        "--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1,3 +1,3 @@\n fn keep() {}\n-old\n+new\n "
    );

    let sql_comment = normalize_file_patch("db/init.sql", "--- old comment\n+-- new comment\n");
    assert_eq!(
        sql_comment,
        "--- a/db/init.sql\n+++ b/db/init.sql\n@@ -1,1 +1,1 @@\n--- old comment\n+-- new comment"
    );
    let dash_plus_bare = normalize_file_patch("doc.md", "--- old line\n+++ new line\n");
    assert_eq!(
        dash_plus_bare,
        "--- a/doc.md\n+++ b/doc.md\n@@ -1,1 +1,1 @@\n--- old line\n+++ new line"
    );
    let single_del = normalize_file_patch("db/drop.sql", "--- removed comment\n");
    assert_eq!(
        single_del,
        "--- a/db/drop.sql\n+++ b/db/drop.sql\n@@ -1,1 +0,0 @@\n--- removed comment"
    );
    assert_eq!(normalize_file_patch("empty.rs", "\r\n"), "");

    let full = "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n-a\n+b\n \n";
    assert_eq!(
        normalize_file_patch("x.rs", full),
        "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n-a\n+b\n "
    );
}

#[test]
fn claude_and_acp_mappers_preserve_unified_diff_on_edit_tool_finish() {
    let mut parser = crate::claude::map::ClaudeTurnParser::new(None);
    let (started, _) = parser.push(&json!({
        "type": "assistant",
        "message": {
            "id": "m1",
            "content": [{
                "type": "tool_use",
                "id": "call-edit-1",
                "name": "Edit",
                "input": {
                    "file_path": "src/lib.rs",
                    "old_string": "let x = 1;",
                    "new_string": "let x = 2;"
                }
            }]
        }
    }));
    assert!(started.iter().any(|e| matches!(e, crate::traits::DriverEvent::ToolStarted { call_id, .. } if call_id == "call-edit-1")));
    let (finished, _) = parser.push(&json!({
        "type": "user",
        "message": {
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call-edit-1",
                "content": "The file src/lib.rs has been updated successfully."
            }]
        }
    }));
    assert!(finished.iter().any(|e| matches!(
        e,
        crate::traits::DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }
        if call_id == "call-edit-1" && output_summary.contains("-let x = 1;\n+let x = 2;")
    )));

    let acp_events = crate::acp::map::map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "acp-1",
                "kind": "edit",
                "status": "completed",
                "rawOutput": { "message": "Made 1 replacement in src/app.py (+1/-1 lines)" },
                "content": [{
                    "type": "diff",
                    "path": "src/app.py",
                    "oldText": "DEBUG = False\n",
                    "newText": "DEBUG = True\n"
                }]
            }
        }),
        true,
    );
    assert!(acp_events.iter().any(|e| matches!(
        e,
        crate::traits::DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }
        if call_id == "acp-1" && output_summary.contains("-DEBUG = False\n+DEBUG = True")
    )));
}

#[test]
fn windows_rel_paths_call_id_aliases_binary_crlf_and_trailing_blank_lines() {
    let same = json!({
        "filePath": ".\\src\\a.rs",
        "structuredPatch": [],
        "originalFile": "x",
        "content": "x"
    });
    assert_eq!(
        extract_claude_tool_result_diff(Some(&same), Some("c1"), Some("./src/a.rs")),
        ClaudeToolResultDiff::NoChange
    );
    let mismatch = json!({
        "toolUseId": "",
        "tool_use_id": "other-call",
        "filePath": "src/a.rs",
        "originalFile": "a",
        "content": "b"
    });
    assert_eq!(
        extract_claude_tool_result_diff(Some(&mismatch), Some("c1"), Some("src/a.rs")),
        ClaudeToolResultDiff::Absent
    );
    let alias = json!({
        "filePath": "src/a.rs",
        "originalFile": null,
        "original_file": "a\n",
        "content": null,
        "updatedFile": "b\n"
    });
    assert!(matches!(
        extract_claude_tool_result_diff(Some(&alias), None, Some("src/a.rs")),
        ClaudeToolResultDiff::Patch(p) if p.contains("-a\n+b")
    ));
    let trailing_blank = json!({
        "filePath": "src/a.rs",
        "structuredPatch": [{
            "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 2,
            "lines": [" a", "+"]
        }]
    });
    let trailing_blank_2 = json!({
        "filePath": "src/a.rs",
        "structuredPatch": [{
            "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 2,
            "lines": [" a", ""]
        }]
    });
    assert!(matches!(
        extract_claude_tool_result_diff(Some(&trailing_blank), None, None),
        ClaudeToolResultDiff::Patch(p) if p.ends_with("\n+")
    ));
    assert!(matches!(
        extract_claude_tool_result_diff(Some(&trailing_blank_2), None, None),
        ClaudeToolResultDiff::Patch(p) if p.ends_with("\n a\n")
    ));
    let acp = extract_acp_diff_content(&json!({
        "content": [{
            "type": "diff", "path": "a.rs",
            "oldText": null, "old_text": "old\n",
            "newText": null, "new_text": "new\n"
        }]
    }))
    .expect("acp alias");
    assert!(acp.contains("--- a/a.rs") && !acp.contains("/dev/null"));

    let bin = "GIT binary patch\nliteral 4\n";
    assert_eq!(normalize_file_patch("img.png", bin), bin.trim_end());
    let with_idx = "index 111..222 100644\n--- a/x.rs\n+++ b/x.rs\n@@ -1,1 +1,1 @@\n-a\n+b";
    assert_eq!(normalize_file_patch("x.rs", with_idx), with_idx);
    let empty_hdr = "--- a/empty\n+++ b/empty";
    assert_eq!(normalize_file_patch("empty", empty_hdr), empty_hdr);
    let crlf = "@@ -1,1 +1,1 @@\r\n-old\r\n+new\r\n";
    assert!(!normalize_file_patch("w.txt", crlf).contains('\r'));
}

#[test]
fn sanitizes_injected_headers_caps_structured_patch_and_rejects_dot_relative_mismatch() {
    // V50-070 / V50-072: 路径与行内换行不得注入伪造 diff 文件头，且 200 KiB 单行严格封顶 48 KiB。
    let huge_line = format!("+{}", "a".repeat(200 * 1024));
    let injected = json!({
        "filePath": "src/a.rs\n+++ b/evil.rs",
        "structuredPatch": [{
            "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 1,
            "lines": ["+ok\n+++ b/forged.rs", huge_line]
        }]
    });
    let patch = match extract_claude_tool_result_diff(Some(&injected), None, None) {
        ClaudeToolResultDiff::Patch(p) => p,
        other => panic!("expected Patch, got {other:?}"),
    };
    assert!(patch.len() <= 48 * 1024);
    assert!(!patch.lines().any(|l| l == "+++ b/evil.rs"));
    assert!(!patch.lines().any(|l| l == "+++ b/forged.rs"));

    // V50-071: normalize_file_patch 同样清洗 path 内换行。
    let norm = normalize_file_patch("a.rs\n+++ b/evil.rs", "+hi");
    assert!(!norm.lines().any(|l| l == "+++ b/evil.rs"));

    // V50-094: 显式 ./lib.rs 不得与 packages/other/lib.rs 误判同一目标。
    assert!(!paths_refer_to_same_target(
        "./lib.rs",
        "packages/other/lib.rs"
    ));
    assert!(!paths_refer_to_same_target(
        "packages/other/lib.rs",
        "./lib.rs"
    ));

    // V50-095: 缺失 @@ 的标准文件头不双倍套文件头。
    let no_hunk_std = "--- a/foo.rs\n+++ b/foo.rs\n-old\n+new";
    let res = normalize_file_patch("foo.rs", no_hunk_std);
    assert_eq!(res.matches("--- a/").count(), 1);
}

#[test]
fn preview_structured_patch_keeps_both_sides() {
    let lines = [
        format!("-{}", "a".repeat(64)),
        format!("+{}", "b".repeat(64)),
    ]
    .into_iter()
    .flat_map(|line| std::iter::repeat_n(line, 800))
    .collect::<Vec<_>>();
    let result = json!({"filePath":"d.js","structuredPatch":[{"oldStart":1,"newStart":1,"oldLines":800,"newLines":800,"lines":lines}]});
    let ClaudeToolResultDiff::Patch(p) = extract_claude_tool_result_diff(Some(&result), None, None)
    else {
        panic!("patch")
    };
    let n = p.matches("\n-aaa").count();
    let m = p.matches("\n+bbb").count();
    assert!(n > 0 && m > 0 && p.contains(&format!("@@ -1,{n} +1,{m} @@")) && p.len() <= 48 * 1024);
}

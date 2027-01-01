
use super::*;

#[tokio::test]
async fn interrupted_read_keeps_partial_frame_and_limit() -> std::io::Result<()> {
    let (mut tx, rx) = tokio::io::duplex(64);
    let mut reader = LineReader::new(rx);
    for limit in [64, 4] {
        tx.write_all(br#"{"id":1,"result":"#).await?;
        tokio::select! {
            biased;
            _ = reader.next(limit) => panic!("帧未结束"),
            _ = std::future::ready(()) => {}
        }
        tx.write_all(b"true}\n{}\n").await?;
        match reader.next(limit).await? {
            ReadLineOutcome::Line(line) if limit == 64 => {
                assert_eq!(line, b"{\"id\":1,\"result\":true}\n")
            }
            ReadLineOutcome::TooLong if limit == 4 => (),
            _ => panic!("帧边界损坏"),
        }
        assert!(matches!(reader.next(limit).await?, ReadLineOutcome::Line(v) if v == b"{}\n"));
    }
    Ok(())
}

#[test]
fn small_mcp_line_passes_through_verbatim() {
    let dir = std::env::temp_dir().join(format!("mesh-bmcp-br-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let line = br#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"ok"}]}}"#;
    assert_eq!(compact_oversized_mcp_line(line, &dir), line);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn oversized_text_result_spills_full_body_to_file_and_keeps_valid_compact_jsonrpc() {
    let dir = std::env::temp_dir().join(format!("mesh-bmcp-spill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let huge = "中".repeat(220_000); // ~660 KiB UTF-8 multi-byte payload
    let raw = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 42,
        "result": {
            "content": [{ "type": "text", "text": huge }]
        }
    }))
    .expect("serialize");
    assert!(raw.len() > MAX_INLINE_MCP_LINE_BYTES);

    let compacted = compact_oversized_mcp_line(&raw, &dir);
    assert!(compacted.len() <= MAX_INLINE_MCP_LINE_BYTES);
    let parsed: Value = serde_json::from_slice(&compacted).expect("valid json");
    assert_eq!(parsed["id"], 42);
    let text = parsed["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(text.contains("已自动保存至"));

    let saved_files: Vec<_> = std::fs::read_dir(&dir)
        .expect("readdir")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(saved_files.len(), 1);
    let saved_body = std::fs::read_to_string(saved_files[0].path()).expect("read spill");
    assert_eq!(saved_body, huge);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn oversized_non_text_result_falls_back_to_full_json_spill() {
    let dir = std::env::temp_dir().join(format!("mesh-bmcp-fb-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let huge_blob = "A".repeat(MAX_INLINE_MCP_LINE_BYTES + 10_000);
    let raw = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "req-9",
        "result": {
            "content": [{ "type": "image", "data": huge_blob, "mimeType": "image/png" }]
        }
    }))
    .expect("serialize");

    let compacted = compact_oversized_mcp_line(&raw, &dir);
    assert!(compacted.len() <= MAX_INLINE_MCP_LINE_BYTES);
    let parsed: Value = serde_json::from_slice(&compacted).expect("valid json");
    assert_eq!(parsed["id"], "req-9");
    let text = parsed["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(text.contains("已自动保存至"));
    let _ = std::fs::remove_dir_all(&dir);
}

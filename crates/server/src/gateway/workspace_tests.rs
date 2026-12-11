use super::*;
use crate::storage::{SqliteStore, Store};

#[tokio::test]
async fn mentioned_texts_reassemble_streaming_deltas_and_ignore_user_messages() -> Result<(), String>
{
    let store = SqliteStore::open_in_memory()
        .await
        .map_err(|e| e.to_string())?;
    // 模拟低权限用户试图在提问里注入路径：绝不能进入放行集合
    store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "请帮我看 /Users/me/private/injected.txt".into(),
                images: Vec::new(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    // 模拟 Agent 跨多段流式分片输出真实报告路径
    store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "分析完成，见 /Users/me/code/".into(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    for _ in 0..2050 {
        store
            .append_event(
                Some("s1"),
                Event::ToolFinished {
                    call_id: "other".into(),
                    ok: true,
                    input_summary: None,
                    output_summary: "完成".into(),
                },
            )
            .await
            .map_err(|e| e.to_string())?;
    }
    store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "demo-app/triage_report.md".into(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    store
        .append_event(
            Some("s1"),
            Event::ToolFinished {
                call_id: "t1".into(),
                ok: true,
                input_summary: Some("/Users/me/code/demo-app/tool_verified.md".into()),
                output_summary: "done".into(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;

    let ids = ["s1".to_owned()];
    for path in [
        "/Users/me/code/demo-app/triage_report.md",
        "/Users/me/code/demo-app/tool_verified.md",
    ] {
        assert!(agent_path_mentioned(&store, &ids, Path::new(path), path).await);
    }
    let injected = "/Users/me/private/injected.txt";
    assert!(!agent_path_mentioned(&store, &ids, Path::new(injected), injected).await);
    Ok(())
}

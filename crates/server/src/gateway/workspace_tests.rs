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

    let texts = collect_agent_texts_from_store(&store, &["s1".to_owned()]).await;
    assert!(external_files::is_path_mentioned_in_texts(
        Path::new("/Users/me/code/demo-app/triage_report.md"),
        "/Users/me/code/demo-app/triage_report.md",
        &texts
    ));
    assert!(external_files::is_path_mentioned_in_texts(
        Path::new("/Users/me/code/demo-app/tool_verified.md"),
        "/Users/me/code/demo-app/tool_verified.md",
        &texts
    ));
    assert!(!external_files::is_path_mentioned_in_texts(
        Path::new("/Users/me/private/injected.txt"),
        "/Users/me/private/injected.txt",
        &texts
    ));
    Ok(())
}

//! `WebPreviewManager` 的 Phase 5-D1 扩展控制方法（控制权锁、AI 光标、帧确认与无头弹窗/下拉/文件选择）。

use chrono::Utc;
use mesh_protocol::{Event, EventEnvelope, WebControlHolder, WebControlState, WebPointerAction};

use super::WebPreviewManager;
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_stream::CdpControl;

impl WebPreviewManager {
    pub fn get_control(&self, session_id: &str) -> WebControlState {
        self.controls.get(session_id)
    }

    pub fn set_control(&self, session_id: &str, holder: WebControlHolder) -> WebControlState {
        let state = self.controls.set(session_id, holder);
        let _ = self.ephemeral_tx.send(EventEnvelope {
            seq: 0,
            ts: Utc::now().timestamp_millis(),
            session_id: Some(session_id.to_owned()),
            event: Event::WebControlChanged {
                state: state.clone(),
            },
        });
        state
    }

    pub fn is_human_locked(&self, session_id: &str) -> bool {
        self.controls.is_human_locked(session_id)
    }

    pub(in crate::workspace) fn notify_agent_pointer(
        &self,
        owner_id: &str,
        target_id: &str,
        x: i32,
        y: i32,
        action: WebPointerAction,
    ) {
        let _ = self.ephemeral_tx.send(EventEnvelope {
            seq: 0,
            ts: Utc::now().timestamp_millis(),
            session_id: Some(owner_id.to_owned()),
            event: Event::WebAgentPointer {
                tab_id: String::new(),
                target_id: target_id.to_owned(),
                x,
                y,
                action,
            },
        });
    }

    pub async fn cdp_frame_ack(&self, tab_id: &str, frame_id: u64) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(tab_id, CdpControl::FrameAck { frame_id })
            .await
    }

    pub async fn cdp_handle_dialog(
        &self,
        tab_id: &str,
        accept: bool,
        prompt_text: Option<String>,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(
            tab_id,
            CdpControl::HandleDialog {
                accept,
                prompt_text,
            },
        )
        .await
    }

    pub async fn cdp_select_option(
        &self,
        tab_id: &str,
        selector_id: String,
        indices: Vec<u32>,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(
            tab_id,
            CdpControl::SelectOption {
                selector_id,
                indices,
            },
        )
        .await
    }

    pub async fn cdp_set_file_input(
        &self,
        tab_id: &str,
        backend_node_id: u64,
        paths: Vec<String>,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(
            tab_id,
            CdpControl::SetFileInput {
                backend_node_id,
                paths,
            },
        )
        .await
    }
}

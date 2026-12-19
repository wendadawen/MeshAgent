//! `WebPreviewManager` 的控制权锁、AI 光标、帧确认与无头弹窗/下拉/文件选择扩展方法。

use chrono::Utc;
use mesh_protocol::{
    Event, EventEnvelope, WebCdpInputEvent, WebCdpNavAction, WebControlHolder, WebControlState,
    WebPointerAction,
};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{WebPreviewManager, now_millis};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_cdp::CdpViewport;
use crate::workspace::web_dialog::validate_upload_paths_against_policy;
use crate::workspace::web_http::validate_cdp_navigate_url;
use crate::workspace::web_stream::{CdpControl, CdpNav};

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

    pub fn has_any_human_lock(&self) -> bool {
        self.controls.has_any_human_lock()
    }

    /// 核实目标标签是否归属或正附着于任意持有人机控制权锁的会话（用于跨会话保护）。
    pub(in crate::workspace) async fn is_target_human_locked(&self, target_id: &str) -> bool {
        if !self.controls.has_any_human_lock() {
            return false;
        }
        if let Some(owner) = self.quota.lock().await.owner_of(target_id)
            && self.controls.is_human_locked(owner)
        {
            return true;
        }
        if self
            .cdp_tabs
            .lock()
            .await
            .values()
            .any(|h| h.target_id == target_id && self.controls.is_human_locked(&h.session_id))
        {
            return true;
        }
        self.pending
            .lock()
            .await
            .values()
            .any(|p| p.target_id == target_id && self.controls.is_human_locked(&p.session_id))
    }

    /// AI 经 CDP 代理创建新页面后登记归属与最近使用时间。
    pub(in crate::workspace) async fn record_ai_tab_owner(&self, target_id: &str, owner_id: &str) {
        self.quota
            .lock()
            .await
            .record_tab(target_id, owner_id, now_millis());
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
        self.cdp_ctrl(tab_id, None, CdpControl::FrameAck { frame_id })
            .await
    }

    pub async fn cdp_frame_ack_owned(
        &self,
        conn_id: Uuid,
        session_id: &str,
        tab_id: &str,
        frame_id: u64,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(
            tab_id,
            Some((conn_id, session_id)),
            CdpControl::FrameAck { frame_id },
        )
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
            None,
            CdpControl::HandleDialog {
                accept,
                prompt_text,
            },
        )
        .await
    }

    pub async fn cdp_handle_dialog_owned(
        &self,
        conn_id: Uuid,
        session_id: &str,
        tab_id: &str,
        accept: bool,
        prompt_text: Option<String>,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(
            tab_id,
            Some((conn_id, session_id)),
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
            None,
            CdpControl::SelectOption {
                selector_id,
                indices,
            },
        )
        .await
    }

    pub async fn cdp_select_option_owned(
        &self,
        conn_id: Uuid,
        session_id: &str,
        tab_id: &str,
        selector_id: String,
        indices: Vec<u32>,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(
            tab_id,
            Some((conn_id, session_id)),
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
        let safe_paths = validate_upload_paths_against_policy(self.data_dir.clone(), paths).await?;
        self.cdp_ctrl(
            tab_id,
            None,
            CdpControl::SetFileInput {
                backend_node_id,
                paths: safe_paths,
            },
        )
        .await
    }

    pub async fn cdp_set_file_input_owned(
        &self,
        conn_id: Uuid,
        session_id: &str,
        tab_id: &str,
        backend_node_id: u64,
        paths: Vec<String>,
    ) -> Result<(), WorkspaceError> {
        let safe_paths = validate_upload_paths_against_policy(self.data_dir.clone(), paths).await?;
        self.cdp_ctrl(
            tab_id,
            Some((conn_id, session_id)),
            CdpControl::SetFileInput {
                backend_node_id,
                paths: safe_paths,
            },
        )
        .await
    }

    /// 动态调整已附着 CDP 页面的逻辑视口与缩放比（无需重新附着，静态页同步重绘）。
    pub async fn cdp_resize(
        &self,
        tab_id: &str,
        viewport: CdpViewport,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(tab_id, None, CdpControl::Resize(viewport))
            .await
    }

    pub async fn cdp_resize_owned(
        &self,
        conn_id: Uuid,
        session_id: &str,
        tab_id: &str,
        viewport: CdpViewport,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(
            tab_id,
            Some((conn_id, session_id)),
            CdpControl::Resize(viewport),
        )
        .await
    }

    pub async fn cdp_input(
        &self,
        tab_id: &str,
        input: WebCdpInputEvent,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(tab_id, None, CdpControl::Input(input)).await
    }

    pub async fn cdp_input_owned(
        &self,
        conn_id: Uuid,
        session_id: &str,
        tab_id: &str,
        input: WebCdpInputEvent,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(
            tab_id,
            Some((conn_id, session_id)),
            CdpControl::Input(input),
        )
        .await
    }

    /// 提取已附着 CDP 页面的当前选中文本（供快捷键复制与剪切）。
    pub async fn cdp_extract_selection(&self, tab_id: &str) -> Result<String, WorkspaceError> {
        self.extract_selection_inner(tab_id, None).await
    }

    pub async fn cdp_extract_selection_owned(
        &self,
        conn_id: Uuid,
        session_id: &str,
        tab_id: &str,
    ) -> Result<String, WorkspaceError> {
        self.extract_selection_inner(tab_id, Some((conn_id, session_id)))
            .await
    }

    async fn extract_selection_inner(
        &self,
        tab_id: &str,
        caller: Option<(Uuid, &str)>,
    ) -> Result<String, WorkspaceError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cdp_ctrl(
            tab_id,
            caller,
            CdpControl::ExtractSelection { reply: reply_tx },
        )
        .await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx)
            .await
            .map_err(|_| WorkspaceError::Io("提取页面选中文本超时".into()))?
            .map_err(|_| WorkspaceError::Io("CDP 实况流已断开".into()))?
    }

    pub async fn cdp_navigate(
        &self,
        tab_id: &str,
        action: WebCdpNavAction,
    ) -> Result<(), WorkspaceError> {
        self.navigate_inner(tab_id, None, action).await
    }

    pub async fn cdp_navigate_owned(
        &self,
        conn_id: Uuid,
        session_id: &str,
        tab_id: &str,
        action: WebCdpNavAction,
    ) -> Result<(), WorkspaceError> {
        self.navigate_inner(tab_id, Some((conn_id, session_id)), action)
            .await
    }

    async fn navigate_inner(
        &self,
        tab_id: &str,
        caller: Option<(Uuid, &str)>,
        action: WebCdpNavAction,
    ) -> Result<(), WorkspaceError> {
        let nav = match action {
            WebCdpNavAction::Goto { url } => CdpNav::Goto(validate_cdp_navigate_url(&url)?),
            WebCdpNavAction::Reload => CdpNav::Reload,
            WebCdpNavAction::Back => CdpNav::Back,
            WebCdpNavAction::Forward => CdpNav::Forward,
        };
        self.cdp_ctrl(tab_id, caller, CdpControl::Navigate(nav))
            .await
    }
}

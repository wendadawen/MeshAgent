//! 监听 Chrome 的真实标签创建与变更事件，归属由已拥有标签弹出的子标签页。

use std::sync::Arc;

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mesh_protocol::{Event, EventEnvelope};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use super::{CdpSocket, WebPreviewManager, connect_cdp_socket};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_http::HTTP_TIMEOUT;
use crate::workspace::web_tabs::TabOwnership;

pub(super) struct BrowserMonitor {
    pub(super) endpoint: String,
    task: JoinHandle<()>,
}

impl Drop for BrowserMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn cdp_request(id: u64, method: &str, params: Value) -> Message {
    Message::Text(
        json!({ "id": id, "method": method, "params": params })
            .to_string()
            .into(),
    )
}

async fn cdp_command(
    ws: &mut CdpSocket,
    id: u64,
    method: &str,
    params: Value,
    mut buffered: Option<&mut Vec<Value>>,
) -> Result<(), WorkspaceError> {
    tokio::time::timeout(HTTP_TIMEOUT, async {
        ws.send(cdp_request(id, method, params))
            .await
            .map_err(|err| WorkspaceError::BrowserConnection(err.to_string()))?;
        while let Some(Ok(message)) = ws.next().await {
            if let Message::Text(text) = message
                && let Ok(payload) = serde_json::from_str::<Value>(&text)
            {
                if payload.get("id").and_then(Value::as_u64) == Some(id) {
                    return if let Some(err) = payload.get("error") {
                        Err(WorkspaceError::BrowserConnection(err.to_string()))
                    } else {
                        Ok(())
                    };
                }
                if let Some(events) = buffered.as_deref_mut()
                    && payload.get("method").is_some()
                {
                    events.push(payload);
                }
            }
        }
        Err(WorkspaceError::BrowserConnection("浏览器连接已关闭".into()))
    })
    .await
    .map_err(|_| WorkspaceError::BrowserConnection("浏览器指令超时".into()))?
}

struct MonitorEvents {
    endpoint: String,
    owners: Arc<Mutex<TabOwnership>>,
    events: broadcast::Sender<EventEnvelope>,
}

impl MonitorEvents {
    async fn run(self, mut ws: CdpSocket) {
        while let Some(Ok(message)) = ws.next().await {
            let Message::Text(text) = message else {
                if matches!(message, Message::Close(_)) {
                    break;
                }
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            self.handle_event(&event).await;
        }
    }

    async fn handle_event(&self, event: &Value) {
        let Some(params) = event.get("params") else {
            return;
        };
        if matches!(
            event.get("method").and_then(Value::as_str),
            Some("Target.targetCreated" | "Target.targetInfoChanged")
        ) {
            self.target_info(params).await;
        }
    }

    async fn target_info(&self, params: &Value) {
        let Some(target) = params
            .get("targetInfo")
            .filter(|target| target.get("type").and_then(Value::as_str) == Some("page"))
        else {
            return;
        };
        let Some(id) = target.get("targetId").and_then(Value::as_str) else {
            return;
        };
        let url = target.get("url").and_then(Value::as_str);
        let opener_id = target.get("openerId").and_then(Value::as_str);
        let opener_frame_id = target.get("openerFrameId").and_then(Value::as_str);
        let mut owners = self.owners.lock().await;
        if !owners.is_browser(&self.endpoint) {
            return;
        }
        if owners.owner_of(id).is_some() {
            if let Some(url) = url {
                owners.update_url(id, url);
            }
        } else if let Some(owner) = owners.claim_from_opener(id, opener_id, opener_frame_id, url) {
            let _ = self.events.send(EventEnvelope {
                seq: 0,
                ts: Utc::now().timestamp_millis(),
                session_id: Some(owner.clone()),
                event: Event::WebTargetsChanged {
                    owner_id: owner,
                    active_target_id: Some(id.to_owned()),
                },
            });
        }
    }
}

impl WebPreviewManager {
    pub(super) async fn ensure_monitor(&self, endpoint: &str) -> Result<(), WorkspaceError> {
        let mut monitor = self.monitor.lock().await;
        if monitor
            .as_ref()
            .is_some_and(|monitor| monitor.endpoint == endpoint && !monitor.task.is_finished())
        {
            return Ok(());
        }
        let mut ws = connect_cdp_socket(endpoint).await?;
        let mut initial_events = Vec::new();
        cdp_command(
            &mut ws,
            1,
            "Target.setDiscoverTargets",
            json!({ "discover": true }),
            Some(&mut initial_events),
        )
        .await?;
        let events = MonitorEvents {
            endpoint: endpoint.to_owned(),
            owners: Arc::clone(&self.tab_owners),
            events: self.ephemeral_tx.clone(),
        };
        for event in initial_events {
            events.handle_event(&event).await;
        }
        let task = tokio::spawn(events.run(ws));
        *monitor = Some(BrowserMonitor {
            endpoint: endpoint.to_owned(),
            task,
        });
        Ok(())
    }
}

#[cfg(test)]
#[path = "web_monitor_tests.rs"]
mod tests;

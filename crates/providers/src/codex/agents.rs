//! 原生子代理进度单独转发。只有主线程的协作工具或带明确父 ID 的原生创建事件可以登记子线程。
//! 不读取子线程正文、思考、审批、工具参数或 `agentsStates.message`。
use std::sync::{Arc, atomic::Ordering};

use mesh_protocol::{NativeAgentProgress as Agent, NativeAgentStatus as Status};
use serde_json::Value;

use super::{conn::CodexState, routing};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::traits::DriverEvent;

struct Worker {
    view: Agent,
    turn: Option<String>,
}

/// 生命周期绑定到一个 app-server 连接，快照绑定到其中一次主轮次。
#[derive(Default)]
pub(super) struct Workers {
    owner_turn: String,
    members: Vec<Worker>,
}

impl Workers {
    /// 返回 true 才可进入主会话消息处理。子代理只有状态通道，没有正文通道。
    pub(super) async fn route(
        &mut self,
        state: &CodexState,
        rpc: &Arc<JsonRpcClient>,
        method: &str,
        params: &Value,
    ) -> bool {
        let parent = routing::owns(state, rpc, method, params).await;
        let collab = matches!(method, "item/started" | "item/completed")
            && params.pointer("/item/type").and_then(Value::as_str) == Some("collabAgentToolCall");
        if parent && !collab {
            return true;
        }
        if !parent
            && !matches!(
                method,
                "turn/started"
                    | "turn/completed"
                    | "thread/started"
                    | "thread/closed"
                    | "thread/status/changed"
            )
        {
            return false;
        }
        if !state.turn_active.load(Ordering::SeqCst)
            || state.cancelled.load(Ordering::SeqCst)
            || state.stopped.load(Ordering::SeqCst)
        {
            return false;
        }
        let Some(live) = state.conn.lock().await.clone() else {
            return false;
        };
        if !Arc::ptr_eq(&live.rpc, rpc) {
            return false;
        }
        let Some(turn) = state.active_turn_id.lock().await.clone() else {
            return false;
        };
        if self.owner_turn != turn {
            self.owner_turn = turn;
            self.members.clear();
        }
        let changed = if parent {
            self.collaboration(&live.thread_id, &params["item"])
        } else {
            self.lifecycle(&live.thread_id, method, params)
        };
        if changed {
            let agents = self.members.iter().map(|w| w.view.clone()).collect();
            let _ = state
                .events
                .send(DriverEvent::NativeAgentsUpdated { agents });
        }
        false
    }

    fn update(
        &mut self,
        id: &str,
        status: Option<Status>,
        task: Option<&str>,
        model: Option<&str>,
    ) -> bool {
        let entry = self.members.iter_mut().find(|w| w.view.id == id);
        if let Some(worker) = entry {
            let old = &worker.view;
            let updated = Agent {
                id: old.id.clone(),
                status: status.unwrap_or(old.status),
                task: task.map(str::to_owned).or_else(|| old.task.clone()),
                model: model.map(str::to_owned).or_else(|| old.model.clone()),
            };
            if updated == worker.view {
                return false;
            }
            worker.view = updated;
        } else {
            self.members.push(Worker {
                view: Agent {
                    id: id.to_owned(),
                    status: status.unwrap_or(Status::Unknown),
                    task: task.map(str::to_owned),
                    model: model.map(str::to_owned),
                },
                turn: None,
            });
        }
        true
    }

    fn collaboration(&mut self, owner: &str, item: &Value) -> bool {
        if item["senderThreadId"].as_str() != Some(owner) {
            return false;
        }
        let Some(tool) = item["tool"].as_str() else {
            return false;
        };
        let Some(ids) = item["receiverThreadIds"].as_array() else {
            return false;
        };
        let states = item["agentsStates"].as_object();
        let mut changed = false;
        let spawn = tool == "spawnAgent";
        let task = if spawn {
            short_line(&item["prompt"], 96)
        } else {
            None
        };
        let model = if spawn {
            short_line(&item["model"], 80)
        } else {
            None
        };
        let targets = ids.iter().filter_map(Value::as_str).chain(
            states
                .into_iter()
                .flat_map(|m| m.keys().map(String::as_str))
                .filter(|_| tool == "listAgents"),
        );
        for id in targets.filter(|id| valid_id(id, owner)) {
            let reported = states
                .and_then(|s| s.get(id))
                .and_then(|v| v["status"].as_str())
                .map(agent_status);
            // 完成的是派工动作，不是子任务。没有子状态时不能把调用成功算成工作结束。
            let status = match (tool, item["status"].as_str()) {
                ("closeAgent", Some("completed")) => Some(Status::Closed),
                ("interruptAgent", Some("completed")) => Some(Status::Interrupted),
                ("spawnAgent", Some("failed")) => Some(Status::Failed),
                _ => reported,
            };
            if !spawn && status.is_none() {
                continue;
            }
            changed |= self.update(id, status, task.as_deref(), model.as_deref());
        }
        changed
    }

    fn lifecycle(&mut self, owner: &str, method: &str, params: &Value) -> bool {
        if method == "thread/started" {
            let thread = &params["thread"];
            let Some(spawn) = thread.pointer("/source/subAgent/thread_spawn") else {
                return false;
            };
            let Some(id) = thread["id"].as_str().filter(|id| valid_id(id, owner)) else {
                return false;
            };
            if spawn["parent_thread_id"].as_str() != Some(owner)
                || spawn["depth"] != 1
                || self.members.iter().any(|w| w.view.id == id)
            {
                return false;
            }
            return self.update(id, Some(Status::Starting), None, None);
        }
        let Some(id) = params["threadId"].as_str() else {
            return false;
        };
        let Some(worker) = self.members.iter_mut().find(|w| w.view.id == id) else {
            return false;
        };
        let next = match method {
            "turn/started" | "turn/completed" => {
                let Some(turn) = params
                    .pointer("/turn/id")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                else {
                    return false;
                };
                if params.get("turnId").is_some_and(|v| v != turn) {
                    return false;
                }
                if method == "turn/started" {
                    if worker.turn.as_deref() == Some(turn) {
                        return false;
                    }
                    worker.turn = Some(turn.to_owned());
                    Status::Running
                } else {
                    if worker.turn.as_deref().is_some_and(|active| active != turn) {
                        return false;
                    }
                    worker.turn = Some(turn.to_owned());
                    match params.pointer("/turn/status").and_then(Value::as_str) {
                        Some("completed") => Status::Completed,
                        Some("failed") => Status::Failed,
                        Some("interrupted" | "cancelled") => Status::Interrupted,
                        _ => return false,
                    }
                }
            }
            "thread/closed" => Status::Closed,
            "thread/status/changed" => match params.pointer("/status/type").and_then(Value::as_str)
            {
                Some("active") => Status::Running,
                Some("systemError") => Status::Failed,
                _ => return false,
            },
            _ => return false,
        };
        if worker.view.status == next {
            return false;
        }
        worker.view.status = next;
        true
    }
}

fn valid_id(id: &str, owner: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id != owner && !id.contains(char::is_whitespace)
}
fn short_line(value: &Value, limit: usize) -> Option<String> {
    let title = value.as_str()?.trim().lines().next()?.trim();
    if title.is_empty() {
        return None;
    }
    let mut parts = title.chars().filter(|c| !c.is_control());
    let mut text: String = parts.by_ref().take(limit).collect();
    if parts.next().is_some() {
        text.push('…');
    }
    Some(text)
}
fn agent_status(value: &str) -> Status {
    match value {
        "pendingInit" => Status::Starting,
        "running" => Status::Running,
        "completed" => Status::Completed,
        "interrupted" => Status::Interrupted,
        "errored" => Status::Failed,
        "shutdown" => Status::Closed,
        _ => Status::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_our_direct_children_are_tracked_and_spawn_success_is_not_completion() {
        let mut workers = Workers::default();
        for (parent, depth, valid) in [("another", 1, false), ("ours", 2, false), ("ours", 1, true)]
        {
            let params = json!({"thread":{"id":"native", "source":{"subAgent":{"thread_spawn":{
                "parent_thread_id":parent,"depth":depth
            }}}}});
            assert_eq!(workers.lifecycle("ours", "thread/started", &params), valid);
        }
        assert!(!workers.lifecycle(
            "ours",
            "turn/completed",
            &json!({"threadId":"peer","turn":{"id":"t","status":"completed"}})
        ));
        let created = json!({"tool":"spawnAgent","senderThreadId":"ours","status":"completed","receiverThreadIds":["native"],
            "model":"model-a","prompt":"检查文件\n未公开的说明","agentsStates":{}});
        assert!(workers.collaboration("ours", &created));
        assert!(!workers.collaboration("ours", &created));
        assert_eq!(workers.members.len(), 1);
        assert_eq!(workers.members[0].view.status, Status::Starting);
        assert_eq!(workers.members[0].view.task.as_deref(), Some("检查文件"));
        let live = json!({"threadId":"native","turn":{"id":"t1"}});
        assert!(workers.lifecycle("ours", "turn/started", &live));
        let previous = json!({"threadId":"native","turn":{"id":"old","status":"completed"}});
        assert!(!workers.lifecycle("ours", "turn/completed", &previous));
        assert_eq!(workers.members[0].view.status, Status::Running);
    }

    #[test]
    fn parent_snapshots_do_not_copy_responses_or_invent_worker_states() {
        let mut workers = Workers::default();
        let list = json!({"tool":"listAgents", "senderThreadId":"ours", "status":"completed", "receiverThreadIds":[],
            "agentsStates":{"a":{"status":"running"},"b":{"status":"errored","message":"不能写入进度"},
            "c":{"status":"notFound"},"ours":{"status":"completed"}}});
        assert!(workers.collaboration("ours", &list));
        assert!(!workers.collaboration("ours", &list));
        assert_eq!(workers.members.len(), 3);
        let states: Vec<_> = workers.members.iter().map(|w| w.view.status).collect();
        assert!(states.contains(&Status::Running));
        assert!(states.contains(&Status::Failed));
        assert!(states.contains(&Status::Unknown));
        assert!(
            workers
                .members
                .iter()
                .all(|w| w.view.task.is_none() && w.view.model.is_none())
        );
        let close = json!({"tool":"closeAgent", "senderThreadId":"ours", "status":"completed", "receiverThreadIds":["a"],
            "agentsStates":{"a":{"status":"running"},"b":{"status":"completed"}}});
        assert!(workers.collaboration("ours", &close));
        assert!(
            workers
                .members
                .iter()
                .any(|w| w.view.id == "a" && w.view.status == Status::Closed)
        );
        assert!(
            workers
                .members
                .iter()
                .any(|w| w.view.id == "b" && w.view.status == Status::Failed)
        );
    }
}

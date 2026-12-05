// 把事件流按序号去重后折叠成时间线条目。

import type { EventEnvelope } from "../protocol";
import type { TimelineEntry, ToolStep } from "./types";

type Assistant = Extract<TimelineEntry, { kind: "assistant" }>;

export function foldTimeline(events: EventEnvelope[]): TimelineEntry[] {
  const ordered = dedupeSort(events);
  const items: TimelineEntry[] = [];
  let current: Assistant | null = null;

  const seal = (error: string | null) => {
    if (!current) return;
    current.live = false;
    if (error) current.error = error;
    current = null;
  };

  const ensure = (env: EventEnvelope, turnId: string): Assistant => {
    if (current) return current;
    const created: Assistant = {
      kind: "assistant",
      key: `a-${turnId}`,
      seq: env.seq,
      ts: env.ts,
      turnId,
      thinking: "",
      body: "",
      tools: [],
      error: null,
      live: true,
    };
    current = created;
    items.push(created);
    return created;
  };

  for (const env of ordered) {
    const event = env.event;
    switch (event.type) {
      case "user_message":
        seal(null);
        items.push({ kind: "user", key: `u-${env.seq}`, seq: env.seq, ts: env.ts, text: event.text });
        break;
      case "turn_started":
        seal(null);
        ensure(env, event.turn_id);
        break;
      case "thinking_delta":
        ensure(env, `live-${env.seq}`).thinking += event.text;
        break;
      case "text_delta":
        ensure(env, `live-${env.seq}`).body += event.text;
        break;
      case "tool_started": {
        const block = ensure(env, `live-${env.seq}`);
        block.tools = [...block.tools, toolFrom(event)];
        break;
      }
      case "tool_finished": {
        const block = ensure(env, `live-${env.seq}`);
        block.tools = block.tools.map((tool) =>
          tool.callId === event.call_id ? { ...tool, ok: event.ok, outputSummary: event.output_summary } : tool,
        );
        break;
      }
      case "approval_requested":
        items.push({
          kind: "approval",
          key: `p-${event.request.id}`,
          seq: env.seq,
          ts: env.ts,
          approvalId: event.request.id,
          toolName: event.request.tool_name,
          summary: event.request.summary,
          detail: event.request.detail,
          decision: null,
        });
        break;
      case "approval_resolved":
        for (const item of items) {
          if (item.kind === "approval" && item.approvalId === event.approval_id) item.decision = event.decision;
        }
        break;
      case "turn_finished":
        if (!current && event.error) {
          items.push({ kind: "error", key: `e-${env.seq}`, seq: env.seq, ts: env.ts, text: event.error });
        }
        seal(event.error);
        break;
      case "notice":
        if (event.level === "error") {
          items.push({
            kind: "error",
            key: `n-${env.seq}`,
            seq: env.seq,
            ts: env.ts,
            text: event.body ? `${event.title}：${event.body}` : event.title,
          });
        }
        break;
      case "session_updated":
      case "queue_updated":
      case "context_updated":
        break;
      default:
        break;
    }
  }
  return items;
}

function toolFrom(event: { call_id: string; name: string; input_summary: string }): ToolStep {
  return {
    callId: event.call_id,
    name: event.name,
    inputSummary: event.input_summary,
    outputSummary: null,
    ok: null,
  };
}

export function dedupeSort(events: EventEnvelope[]): EventEnvelope[] {
  if (isStrictlyAscending(events)) return events;
  const map = new Map<number, EventEnvelope>();
  for (const event of events) {
    if (!map.has(event.seq)) map.set(event.seq, event);
  }
  return [...map.values()].sort((left, right) => left.seq - right.seq);
}

function isStrictlyAscending(events: EventEnvelope[]): boolean {
  for (let i = 1; i < events.length; i += 1) {
    const prev = events[i - 1];
    const curr = events[i];
    if (!prev || !curr || curr.seq <= prev.seq) return false;
  }
  return true;
}

export function unionEvents(current: EventEnvelope[], incoming: EventEnvelope[]): EventEnvelope[] {
  return dedupeSort([...current, ...incoming]);
}

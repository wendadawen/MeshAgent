// 将递增序号事件流折叠为严格按发生顺序交错的时间线条目。

import type { EventEnvelope, ImageAttachment } from "../protocol";
import type { AssistantSegment, TimelineEntry } from "./types";

type Assistant = Extract<TimelineEntry, { kind: "assistant" }>;

export function foldTimeline(events: EventEnvelope[]): TimelineEntry[] {
  const ordered = dedupeSort(events);
  const items: TimelineEntry[] = [];
  let current: Assistant | null = null;
  let lastUser: { text: string; images: ImageAttachment[] } | null = null;

  const ensure = (env: EventEnvelope, turnId: string): Assistant => {
    if (current) return current;
    const created: Assistant = {
      kind: "assistant",
      key: `a-${turnId}`,
      seq: env.seq,
      ts: env.ts,
      turnId,
      segments: [],
      error: null,
      interrupted: false,
      live: true,
      durationMs: 0,
      waitMs: 0,
      model: null,
      usage: null,
      finishedAt: null,
      retryText: lastUser?.text ?? null,
      retryImages: lastUser?.images ?? [],
    };
    current = created;
    items.push(created);
    return created;
  };

  const finishCurrent = (apply: (item: Assistant) => void): boolean => {
    if (!current) return false;
    apply(current);
    current = null;
    return true;
  };

  const seal = (error: string | null) => {
    finishCurrent((item) => {
      item.live = false;
      if (error) item.error = error;
    });
  };

  for (const env of ordered) {
    const event = env.event;
    switch (event.type) {
      case "user_message":
        seal(null);
        lastUser = { text: event.text, images: event.images ?? [] };
        items.push({
          kind: "user",
          key: `u-${env.seq}`,
          seq: env.seq,
          ts: env.ts,
          text: event.text,
          images: event.images ?? [],
        });
        break;
      case "model_changed":
        seal(null);
        items.push({
          kind: "model_changed",
          key: `mc-${env.seq}`,
          seq: env.seq,
          ts: env.ts,
          model: event.model,
          effort: event.effort,
          fast: event.fast,
        });
        break;
      case "turn_started":
        seal(null);
        ensure(env, event.turn_id);
        break;
      case "thinking_delta":
        appendDelta(ensure(env, `live-${env.seq}`), "thinking", event.text, env.seq);
        break;
      case "text_delta":
        appendDelta(ensure(env, `live-${env.seq}`), "text", event.text, env.seq);
        break;
      case "tool_started": {
        const block = ensure(env, `live-${env.seq}`);
        block.segments = [
          ...block.segments,
          {
            kind: "tool",
            callId: event.call_id,
            name: event.name,
            inputSummary: event.input_summary,
            outputSummary: null,
            ok: null,
          },
        ];
        break;
      }
      case "tool_finished": {
        const block = ensure(env, `live-${env.seq}`);
        block.segments = block.segments.map((seg) =>
          seg.kind === "tool" && seg.callId === event.call_id
            ? { ...seg, ok: event.ok, outputSummary: event.output_summary }
            : seg,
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
          resolvedBy: "human",
        });
        break;
      case "approval_resolved":
        for (const item of items) {
          if (item.kind === "approval" && item.approvalId === event.approval_id) {
            item.decision = event.decision;
            item.resolvedBy = event.resolved_by ?? "human";
          }
        }
        break;
      case "question_requested":
        items.push({
          kind: "question",
          key: `q-${event.request.id}`,
          seq: env.seq,
          ts: env.ts,
          questionId: event.request.id,
          prompt: event.request.prompt,
          options: event.request.options,
          answer: null,
          resolvedBy: "human",
        });
        break;
      case "question_resolved":
        for (const item of items) {
          if (item.kind === "question" && item.questionId === event.question_id) {
            item.answer = event.answer;
            item.resolvedBy = event.resolved_by ?? "human";
          }
        }
        break;
      case "turn_finished": {
        const closed = finishCurrent((item) => {
          item.live = false;
          item.interrupted = Boolean(event.interrupted);
          item.error = event.error;
          item.durationMs = event.duration_ms ?? 0;
          item.waitMs = event.wait_ms ?? 0;
          item.model = event.model ?? null;
          item.usage = event.usage ?? null;
          item.finishedAt = env.ts;
        });
        if (!closed && event.error) {
          items.push({ kind: "error", key: `e-${env.seq}`, seq: env.seq, ts: env.ts, text: event.error });
        }
        break;
      }
      case "session_cleared":
        items.length = 0;
        current = null;
        lastUser = null;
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
      default:
        break;
    }
  }
  return items;
}

function appendDelta(block: Assistant, kind: "thinking" | "text", text: string, seq: number) {
  const last = block.segments[block.segments.length - 1];
  if (last && last.kind === kind) {
    const updated: AssistantSegment = { ...last, text: last.text + text };
    block.segments = [...block.segments.slice(0, -1), updated];
    return;
  }
  block.segments = [...block.segments, { kind, id: `${kind}-${seq}`, text }];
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

const HELP_TEXT = [
  "### 可用斜杠命令",
  "",
  "- `/compact` — 压缩当前会话上下文，保留关键摘要",
  "- `/clear` — 清空当前会话上下文，下一轮开启新上下文（原始历史仍在 Hub 完整保留）",
  "- `/model` — 打开模型、推理强度与快速档选择面板",
  "- `/help` — 显示本帮助",
  "",
  "### 常用快捷键",
  "",
  "- `⌘N` 新建会话 · `⌘B` 折叠/展开侧栏 · `Shift+Enter` 换行",
].join("\n");

export function makeHelpEntries(seed: number): TimelineEntry[] {
  const ts = Date.now();
  return [
    { kind: "user", key: `help-u-${seed}`, seq: seed, ts, text: "/help", images: [] },
    {
      kind: "assistant",
      key: `help-a-${seed}`,
      seq: seed + 1,
      ts,
      turnId: `help-${seed}`,
      segments: [{ kind: "text", id: `help-text-${seed}`, text: HELP_TEXT }],
      error: null,
      interrupted: false,
      live: false,
      durationMs: 0,
      waitMs: 0,
      model: null,
      usage: null,
      finishedAt: null,
      retryText: null,
      retryImages: [],
    },
  ];
}

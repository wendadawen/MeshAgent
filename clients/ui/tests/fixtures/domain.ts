// 共享领域测试夹具工厂：集中提供状态重置、Session / Event / Reply / File / Timeline / TurnEntry / BgTaskInfo / deferred / flushMicrotasks。

import { makeSession } from "../../src/bridge/mockData";
import type {
  ApprovalDecision,
  ApprovalRequest,
  BgTaskInfo,
  Event,
  EventEnvelope,
  FileContent,
  ModelInfo,
  QuestionRequest,
  Reply,
  Session,
} from "../../src/protocol";
import { createEmptyHubState, useMesh, type MeshState } from "../../src/state/store";
import { useCodeReader } from "../../src/state/codeReader";
import { clearAllPendingSends } from "../../src/state/pendingSends";
import { EMPTY_TIMELINE } from "../../src/state/timeline";
import type { Timeline, TurnEntry } from "../../src/state/types";

export interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason?: unknown) => void;
}

export function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

export async function flushMicrotasks(rounds = 8): Promise<void> {
  for (let i = 0; i < rounds; i += 1) {
    await Promise.resolve();
  }
}

/** 将全局 useMesh 仓库原子重置为干净初始态，并按需叠加用例覆写。 */
export function resetMeshState(overrides: Partial<MeshState> = {}): void {
  clearAllPendingSends();
  useCodeReader.setState({ scopes: {} });
  useMesh.setState({
    ...createEmptyHubState(),
    hubs: [],
    hubId: null,
    connection: { state: "disconnected", reason: null },
    reconnectGrace: null,
    hubName: "Hub",
    localHub: { supported: false, running: false, pairingCode: null },
    localHubBusy: false,
    newChat: null,
    mode: "chat",
    settingsPage: null,
    narrowView: "list",
    drafts: {},
    hubDrafts: {},
    dialog: null,
    lightbox: null,
    focusTick: 0,
    pendingVersion: 0,
    toasts: [],
    ...overrides,
  });
}

export function testModel(id: string, label = id, patch?: Partial<ModelInfo>): ModelInfo {
  return {
    id,
    label,
    efforts: [],
    default_effort: null,
    supports_fast: false,
    supports_thinking: false,
    default_thinking: false,
    supports_image: true,
    context_tiers: [],
    default_context_tier: null,
    ...patch,
  };
}

export function testSession(overrides: Partial<Session> = {}): Session {
  return makeSession({
    id: "p1",
    title: "测试会话",
    provider: "codex",
    model: "gpt-5",
    cwd: "/repo",
    permission: "ask",
    status: "idle",
    ...overrides,
  });
}

export function testEnvelope(
  seq: number,
  session_id: string | null,
  event: Event,
  ts = 10_000 + seq,
): EventEnvelope {
  return { seq, ts, session_id, event };
}

export function testTurnFinished(
  turn_id: string,
  ok = true,
  overrides?: Partial<Extract<Event, { type: "turn_finished" }>>,
): Extract<Event, { type: "turn_finished" }> {
  return {
    type: "turn_finished",
    turn_id,
    ok,
    interrupted: false,
    error: ok ? null : { code: "turn_failed", detail: "超时" },
    duration_ms: 50,
    wait_ms: 0,
    model: null,
    provider: null,
    usage: null,
    ...overrides,
  };
}

export function testApprovalEvent(
  id: string,
  session_id: string,
  overrides?: Partial<ApprovalRequest>,
): Extract<Event, { type: "approval_requested" }> {
  return {
    type: "approval_requested",
    request: {
      id,
      session_id,
      tool_name: "shell",
      summary: "echo",
      detail: null,
      created_at: 1,
      ...overrides,
    },
  };
}

export function testApprovalResolvedEvent(
  approval_id: string,
  decision: ApprovalDecision = "allow",
): Extract<Event, { type: "approval_resolved" }> {
  return { type: "approval_resolved", approval_id, decision };
}

export function testQuestionEvent(
  id: string,
  session_id: string,
  overrides?: Partial<QuestionRequest>,
): Extract<Event, { type: "question_requested" }> {
  return {
    type: "question_requested",
    request: {
      id,
      session_id,
      items: [
        {
          id: "q-0",
          prompt: "继续？",
          options: [],
          multi_select: false,
          required: false,
          allow_text: true,
        },
      ],
      deferred: false,
      awaiting_parent: false,
      created_at: 1,
      ...overrides,
    },
  };
}

export function testQuestionResolvedEvent(
  question_id: string,
  overrides?: Partial<Extract<Event, { type: "question_resolved" }>>,
): Extract<Event, { type: "question_resolved" }> {
  return {
    type: "question_resolved",
    question_id,
    answer: "ok",
    resolved_by: "human",
    ...overrides,
  };
}

export function testDetail(
  session: Session,
  events: EventEnvelope[] = [],
  overrides?: Partial<Extract<Reply, { type: "session_detail" }>>,
): Extract<Reply, { type: "session_detail" }> {
  return {
    type: "session_detail",
    session,
    events,
    has_more: false,
    pending_approvals: [],
    pending_questions: [],
    queue: [],
    ...overrides,
  };
}

export function testFile(path: string, content: string, extra?: Partial<FileContent>): FileContent {
  return {
    path,
    content,
    size: content.length,
    truncated: false,
    binary: false,
    mime_type: null,
    data_base64: null,
    ...extra,
  };
}

export function testTimeline(entries: TurnEntry[] = [], extra?: Partial<Timeline>): Timeline {
  return {
    ...EMPTY_TIMELINE,
    entries,
    loaded: true,
    firstSeq: 1,
    lastSeq: 1,
    ...extra,
  };
}

export function testTurn(
  overrides: Partial<TurnEntry> & Pick<TurnEntry, "key" | "parts">,
): TurnEntry {
  return {
    kind: "turn",
    ts: 1000,
    state: "live",
    error: null,
    finishedAt: null,
    durationMs: 0,
    waitMs: 0,
    provider: "codex",
    model: "gpt-5",
    usage: null,
    retry: null,
    compactFrom: null,
    genMs: 0,
    genEstTokens: 0,
    lastStreamAt: null,
    streamSamples: [],
    ...overrides,
  };
}

export function testTask(overrides: Partial<BgTaskInfo> & { id: string }): BgTaskInfo {
  const name = overrides.name ?? "task";
  return {
    name,
    kind: "command",
    command: `run ${name}`,
    status: "running",
    pid: 1001,
    exit_code: null,
    started_at: 1_700_000_000_000,
    finished_at: null,
    fire_at: null,
    ...overrides,
  };
}

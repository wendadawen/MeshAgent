// 共享领域测试夹具工厂：集中提供 Session / EventEnvelope / TurnEntry / BgTaskInfo / deferred / flushMicrotasks。

import { makeSession } from "../../src/bridge/mockData";
import type { BgTaskInfo, Event, EventEnvelope, Session } from "../../src/protocol";
import type { TurnEntry } from "../../src/state/types";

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

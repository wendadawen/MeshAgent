// v0.8.50 第二轮状态同步修复回归单测（覆盖连接/漏帧/通知/时间线/协作/链接/错误等核心不变量）。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Event, EventEnvelope } from "../protocol";
import { createAlertBatcher } from "./alertBatch";
import { mergeCollabSnapshot, patchCollabOnSessionUpdated, canInterruptChild } from "./collabModel";
import { toError, unexpected } from "./errors";
import { handleMarkdownLink, normalizeRelativePath, openHtmlPreviewLocalLink } from "./linkRouter";
import {
  activeNotifyToastKeys,
  clearAllNotifyToasts,
  dismissNotifyToastsForBatch,
  setNotifyToastNavigator,
  showNotifyToast,
} from "./notifyToast";
import { appendCappedToast, applyContextWatermark, mergeRestoredSessions } from "./sessionIndex";
import { foldEvents, prependOlderEvents } from "./timeline";
import { applyTimelineBatch } from "./timelineCache";
import { mergeSplitTurn } from "./timelineHelpers";
import { finalizeEntry } from "./timelinePrepend";
import {
  clearWatchedStreamSession,
  setStreamUnwatched,
  shouldMarkUnwatchedStale,
} from "./streamWatch";
import { EMPTY_TIMING, calcFinishedTokRate, calcTurnInferences, calcTurnLlmMs } from "./timing";
import { useMesh } from "./store";
import type { Session, TurnEntry } from "./types";

function env(seq: number, sessionId: string, event: Event, ts = seq * 1000): EventEnvelope {
  return { seq, ts, session_id: sessionId, event };
}

function turnFinished(turnId: string): Event {
  return {
    type: "turn_finished",
    turn_id: turnId,
    ok: true,
    interrupted: false,
    error: null,
    duration_ms: 100,
    wait_ms: 0,
    model: "sonnet",
    provider: "claude",
    usage: null,
  };
}

function makeSession(overrides: Partial<Session> & { id: string }): Session {
  return {
    title: overrides.id,
    provider: "claude",
    model: "sonnet",
    effort: null,
    fast: false,
    thinking: false,
    context_tier: null,
    external_id: null,
    cwd: "/work/repo",
    permission: "auto",
    status: "idle",
    archived: false,
    unread: false,
    pinned_at: null,
    parent_id: null,
    process_alive: false,
    context_used: 0,
    context_limit: 200_000,
    updated_at: 100,
    created_at: 1,
    agent_models: {},
    ...overrides,
  };
}

function makeTurn(overrides: Partial<TurnEntry> = {}): TurnEntry {
  return {
    kind: "turn",
    key: "t1",
    ts: 1000,
    parts: [],
    state: "done",
    error: null,
    finishedAt: 2000,
    durationMs: 1000,
    waitMs: 0,
    provider: "claude",
    model: "sonnet",
    usage: null,
    retry: null,
    compactFrom: null,
    genMs: 0,
    genEstTokens: 0,
    lastStreamAt: null,
    streamSamples: [],
    timing: EMPTY_TIMING,
    ...overrides,
  };
}

describe("fix2-ui-state-sync regressions", () => {
  beforeEach(() => {
    clearAllNotifyToasts();
    setNotifyToastNavigator(() => true);
    useMesh.setState({
      hubId: "hub-a",
      sessions: [],
      timelines: {},
      toasts: [],
      collabs: {},
      collabDirty: {},
    });
  });

  afterEach(() => {
    clearAllNotifyToasts();
    setNotifyToastNavigator(null);
    vi.restoreAllMocks();
  });

  it("V50-324: discardCatchup(false) 密封补齐水位，旧序号 turn_finished 不变成实时弹窗", () => {
    const batcher = createAlertBatcher();
    batcher.onConnected("hub-a", 50, true);
    batcher.discardCatchup("hub-a", false);
    const oldDone = {
      title: "s1",
      kind: "done" as const,
      error: null,
      away: true,
      target: { hubId: "hub-a", sessionId: "s1", kind: "done" as const, turnId: "t-old" },
    };
    expect(
      batcher.processBatch("hub-a", [env(42, "s1", turnFinished("t-old"))], [oldDone]),
    ).toEqual([]);
    const liveDone = {
      ...oldDone,
      target: { ...oldDone.target, turnId: "t-live" },
    };
    expect(
      batcher.processBatch("hub-a", [env(51, "s1", turnFinished("t-live"))], [liveDone]),
    ).toHaveLength(1);
  });

  it("V50-158 / V50-159 / V50-333 / V50-335: notifyToast 去重水位、新鲜度、优先级淘汰与已读撤回", () => {
    useMesh.setState({
      sessions: [makeSession({ id: "s1", updated_at: 500, unread: true })],
    });
    showNotifyToast(
      {
        title: "s1",
        kind: "approval",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-1" },
      },
      "等待审批",
    );
    // 过期 turn_finished（seq <= minSeq）不得撤回活审批
    dismissNotifyToastsForBatch("hub-a", [env(5, "s1", turnFinished("t-old"))], 10);
    expect(activeNotifyToastKeys()).toHaveLength(1);

    // 过期归档（updated_at < 500）不得撤回活审批
    dismissNotifyToastsForBatch(
      "hub-a",
      [
        env(11, "s1", {
          type: "session_updated",
          session: makeSession({ id: "s1", updated_at: 400, archived: true }),
        }),
      ],
      10,
    );
    expect(activeNotifyToastKeys()).toHaveLength(1);

    // V50-333: 满额时优先淘汰 done，保留审批
    showNotifyToast(
      {
        title: "s2",
        kind: "done",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s2", kind: "done", turnId: "t2" },
      },
      "已完成",
    );
    showNotifyToast(
      {
        title: "s3",
        kind: "approval",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s3", kind: "approval", requestId: "ap-3" },
      },
      "等待审批",
    );
    showNotifyToast(
      {
        title: "s4",
        kind: "approval",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s4", kind: "approval", requestId: "ap-4" },
      },
      "等待审批",
    );
    expect(activeNotifyToastKeys().some((k) => k.includes("ap-1"))).toBe(true);
    expect(activeNotifyToastKeys().some((k) => k.includes("t2"))).toBe(false);

    // V50-335: 跨端已读同步撤回 done Toast
    showNotifyToast(
      {
        title: "s1",
        kind: "done",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s1", kind: "done", turnId: "t-done" },
      },
      "已完成",
    );
    dismissNotifyToastsForBatch(
      "hub-a",
      [
        env(20, "s1", {
          type: "session_updated",
          session: makeSession({ id: "s1", updated_at: 500, unread: false }),
        }),
      ],
      10,
    );
    expect(activeNotifyToastKeys().some((k) => k.includes("t-done"))).toBe(false);
  });

  it("V50-018 / V50-019 / V50-379 / V50-380 / V50-392 / V50-825: 时间线缝合与乱序保序", () => {
    // V50-392: 仅空白字符的 compact 回合折叠为 note
    const blankCompact = makeTurn({
      turnId: "tc",
      compactFrom: 1000,
      measuredContext: 500,
      parts: [{ kind: "text", id: "x", text: "   \n " }],
    });
    expect(finalizeEntry(blankCompact).kind).toBe("note");

    // V50-379 / V50-380: 跨页缝合保留已决审批与已完成工具
    const older = makeTurn({
      parts: [
        {
          kind: "tool",
          id: "c1",
          name: "Bash",
          input: "ls",
          output: "ok",
          ok: true,
          startedAt: 10,
          durationMs: 5,
        },
        {
          kind: "approval",
          id: "a1",
          ts: 10,
          tool: "Bash",
          command: "ls",
          reason: null,
          decision: "allow",
          by: "human",
          resolvedAt: 15,
          cancelled: false,
        },
      ],
    });
    const newer = makeTurn({
      parts: [
        {
          kind: "tool",
          id: "c1",
          name: "Bash",
          input: "ls",
          output: null,
          ok: null,
          startedAt: 10,
          durationMs: null,
        },
        {
          kind: "approval",
          id: "a1",
          ts: 10,
          tool: "Bash",
          command: "ls",
          reason: null,
          decision: null,
          by: "human",
          resolvedAt: null,
          cancelled: false,
        },
      ],
    });
    const merged = mergeSplitTurn(older, newer);
    expect(merged.parts[0]?.kind === "tool" && merged.parts[0].ok).toBe(true);
    expect(merged.parts[1]?.kind === "approval" && merged.parts[1].decision).toBe("allow");

    // V50-019: 乱序中间 seq 不被丢弃
    const base = foldEvents([
      env(1, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, "s1", { type: "text_delta", text: "A" }),
    ]);
    const loaded = { ...base, loaded: true };
    applyTimelineBatch("s1", loaded, [env(10, "s1", { type: "text_delta", text: "C" })], false);
    const next = applyTimelineBatch(
      "s1",
      loaded,
      [env(5, "s1", { type: "text_delta", text: "B" })],
      true,
    );
    const entry = next.entries[0];
    expect(
      entry?.kind === "turn" && entry.parts[0]?.kind === "text" ? entry.parts[0].text : "",
    ).toBe("ABC");

    // V50-825: 乱序批先按 seq 排序再判 stale
    setStreamUnwatched();
    expect(
      shouldMarkUnwatchedStale("s1", [
        env(6, "s1", { type: "text_delta", text: "hi" }),
        env(5, "s1", turnFinished("t1")),
      ]),
    ).toBe(true);
    clearWatchedStreamSession();

    // V50-018: 跨页拼接 compact note 保留 turnId
    const page2 = foldEvents([
      env(10, "s1", { type: "turn_started", turn_id: "t-comp", kind: "compact" }),
      env(11, "s1", turnFinished("t-comp")),
    ]);
    const stitched = prependOlderEvents(
      [env(1, "s1", { type: "context_updated", used: 1000, limit: 2000 })],
      false,
      page2,
    );
    const dup = foldEvents([env(12, "s1", turnFinished("t-comp"))], stitched);
    expect(dup.turnCount).toBe(stitched.turnCount);
  });

  it("V50-161 / V50-511 / V50-516 / V50-518 / V50-519 / V50-787: 协作归约正确性", () => {
    const prevChild = {
      child_id: "c1",
      title: "子",
      provider: "claude" as const,
      model: "sonnet",
      status: "waiting_approval" as const,
      archived: false,
      active_bg_tasks: 0,
      turns: [
        {
          parent_id: "p1",
          child_id: "c1",
          turn_id: "t-gone",
          round: 1,
          status: "running" as const,
          created_at: 1,
          finished_at: null,
          handled_at: null,
          start_seq: 1,
          end_seq: null,
          summary: null,
          error: null,
        },
      ],
    };
    const snap = mergeCollabSnapshot(
      [prevChild],
      [
        {
          ...prevChild,
          turns: [
            {
              ...prevChild.turns[0]!,
              turn_id: "t-done",
              status: "done",
              end_seq: null,
            },
          ],
        },
      ],
    );
    // V50-161: 旧 t-gone 裁剪
    expect(snap[0]?.turns.map((t) => t.turn_id)).toEqual(["t-done"]);
    // V50-511: 保留 waiting_approval
    expect(snap[0]?.status).toBe("waiting_approval");
    // V50-519: 孙辈会话也可打断
    expect(
      canInterruptChild(makeSession({ id: "child-parent", parent_id: "root" }), snap[0]!),
    ).toBe(true);
    // V50-516: 快照前单条 session_updated 标脏
    const patched = patchCollabOnSessionUpdated(
      {},
      { p1: { loaded: true } },
      makeSession({ id: "c2", parent_id: "p1" }),
    );
    expect(patched.markDirty).toBe("p1");
  });

  it("V50-435 / V50-612 / V50-790 / V50-703 / V50-791 / V50-525 / V50-528 / V50-861 / V50-231 / V50-641", () => {
    // V50-435: 淘汰优先牺牲普通提示，保护粘性错误与交互通知
    const nextToasts = appendCappedToast(
      [
        { id: 1, text: "错误", icon: "alert", tone: "error", detail: "详情" },
        { id: 2, text: "普通", icon: "check", tone: "info", detail: "" },
        {
          id: 3,
          text: "动作",
          icon: "alert",
          tone: "info",
          detail: "",
          action: { label: "看", onClick: () => {} },
        },
      ],
      {
        id: 4,
        text: "新动作",
        icon: "alert",
        tone: "info",
        detail: "",
        action: { label: "看", onClick: () => {} },
      },
    );
    expect(nextToasts.map((t) => t.id)).toEqual([1, 3, 4]);

    // V50-612: 入参重复 id 去重
    const merged = mergeRestoredSessions(
      [],
      [makeSession({ id: "a", updated_at: 1 }), makeSession({ id: "a", updated_at: 2 })],
    );
    expect(merged.sessions).toHaveLength(1);
    expect(merged.sessions[0]?.updated_at).toBe(2);

    // V50-790: 缺失 limit 不覆写已有 context_limit
    expect(
      applyContextWatermark(makeSession({ id: "s1", context_limit: 200_000 }), {
        used: 100,
        limit: undefined,
      }).context_limit,
    ).toBe(200_000);

    // V50-703 / V50-791: toError & unexpected
    expect(toError({ code: "invalid_input", detail: null })).toEqual({
      code: "invalid_input",
      detail: "",
    });
    expect(toError({})).toEqual({ code: "unknown", detail: "" });
    expect(unexpected(null).code).toBe("unknown");

    // V50-528 / V50-861 / V50-525
    expect(calcTurnLlmMs(makeTurn({ durationMs: Number.NaN }))).toBe(0);
    expect(
      calcTurnInferences(
        makeTurn({
          usage: {
            input_tokens: 0,
            output_tokens: 64,
            total_tokens: 64,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            inferences: Array.from({ length: 64 }, () => ({
              model: "sonnet",
              input_tokens: 0,
              output_tokens: 1,
              cache_read_tokens: 0,
              cache_creation_tokens: 0,
              stream_ms: 100,
            })),
          },
        }),
      ).capped,
    ).toBe(false);
    expect(
      calcFinishedTokRate(
        makeTurn({
          durationMs: 2000,
          usage: {
            input_tokens: 0,
            output_tokens: 200,
            total_tokens: 200,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            inferences: [
              {
                model: "sonnet",
                input_tokens: 0,
                output_tokens: 200,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                stream_ms: 50,
              },
            ],
          },
        }),
      )?.rate,
    ).toBeGreaterThan(0);

    // V50-231 / V50-641
    expect(openHtmlPreviewLocalLink("s1", "%252e%252e/secret.md", "/work/doc/a.html")).toBe(false);
    expect(openHtmlPreviewLocalLink("s1", "a\u202eb.md", "/work/doc/a.html")).toBe(false);
    expect(normalizeRelativePath(["..\\secret"])).toBeNull();
    handleMarkdownLink("s1", "javascript%3aalert(1)");
    expect(useMesh.getState().fileOpenRequest).toBeNull();
  });
});

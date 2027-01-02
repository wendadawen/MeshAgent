import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { markLiveStateStaleForRecovery } from "../src/state/connectionRecovery";
import {
  addPendingSend,
  clearAllPendingSends,
  consumePendingSend,
  usePendingSends,
} from "../src/state/pendingSends";
import { clearQueueHeld, setQueueHeld, useQueueHeld } from "../src/state/queueMeta";
import { createEmptyHubState, ingest, restoreSessionList, useMesh } from "../src/state/store";
import { Flow } from "../src/views/chat/Flow";
import { collectTurnFileChanges } from "../src/views/chat/TurnChangesBar";
import { makeSession } from "../src/bridge/mockData";

function QueueHeldProbe(props: { sid: string }) {
  return <span data-testid="held">{useQueueHeld(props.sid) ? "held" : "open"}</span>;
}

function PendingProbe(props: { sid: string }) {
  return (
    <span data-testid="pending">
      {usePendingSends(props.sid)
        .map((x) => x.text)
        .join(",")}
    </span>
  );
}

function testSession(extra: Partial<Parameters<typeof makeSession>[0]> = {}) {
  return makeSession({
    id: "s1",
    title: "测试会话",
    provider: "agy",
    model: "gemini-2.5-pro",
    ...extra,
  });
}

describe("前端 P0 自愈对账、陈旧事件拦截与静默黑洞防线", () => {
  afterEach(() => {
    cleanup();
  });
  beforeEach(() => {
    clearQueueHeld();
    clearAllPendingSends();
    useMesh.setState({
      ...createEmptyHubState(),
      hubId: "hub-1",
      connection: {
        state: "connected",
        via: "lan",
        latencyMs: null,
        latestSeq: 100,
        server: {
          node_id: "n1",
          name: "Hub",
          version: "0.8.22",
          platform: "macos",
          data_dir: "",
          log_path: "",
        },
        link: null,
      },
    });
  });

  it("已加载会话收到无匹配回合的孤儿 turn_finished 时，自动标脏触发静默重拉", () => {
    const base = {
      ...foldEvents(
        [
          {
            seq: 10,
            ts: 1000,
            session_id: "s1",
            event: { type: "user_message", text: "你好", images: [] },
          },
        ],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    const next = foldEvents(
      [
        {
          seq: 15,
          ts: 2000,
          session_id: "s1",
          event: {
            type: "turn_finished",
            turn_id: "t-missed",
            ok: true,
            interrupted: false,
            error: null,
            duration_ms: 100,
            wait_ms: 0,
            model: null,
            provider: null,
            usage: null,
          },
        },
      ],
      base,
    );
    expect(next.loaded).toBe(false);
    expect(next.entries).toHaveLength(1);
  });

  it("旧 seq 的 queue_updated 与 turn_started 不能倒灌覆写已同步的更新快照", () => {
    const sess = testSession({ status: "idle", updated_at: 200 });
    useMesh.setState({
      sessions: [sess],
      queues: { s1: [] },
      timelines: {
        s1: { ...EMPTY_TIMELINE, loaded: true, lastSeq: 52 },
      },
    });
    setQueueHeld("s1", false, 52);

    const { getByTestId } = render(<QueueHeldProbe sid="s1" />);
    expect(getByTestId("held").textContent).toBe("open");

    ingest([
      {
        seq: 50,
        ts: 150,
        session_id: "s1",
        event: {
          type: "queue_updated",
          queue: [{ id: "q1", text: "旧排队", images: [] }],
          held: true,
        },
      },
      {
        seq: 50,
        ts: 150,
        session_id: "s1",
        event: { type: "turn_started", turn_id: "old-t", kind: "chat" },
      },
    ]);

    expect(useMesh.getState().queues.s1).toEqual([]);
    expect(useMesh.getState().runStartedAt.s1).toBeUndefined();
    expect(getByTestId("held").textContent).toBe("open");
  });

  it("会话状态已回落 idle 但本地已加载时间线仍挂着未闭合回合时，自动标脏对账", () => {
    const sess = testSession({ status: "running", updated_at: 100 });
    const openTl = {
      ...foldEvents(
        [
          {
            seq: 1,
            ts: 100,
            session_id: "s1",
            event: { type: "turn_started", turn_id: "t1", kind: "chat" },
          },
        ],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    useMesh.setState({ sessions: [sess], timelines: { s1: openTl } });

    restoreSessionList([testSession({ status: "idle", updated_at: 200 })]);
    expect(useMesh.getState().timelines.s1?.loaded).toBe(false);
  });

  it("漏帧恢复同步清空 queues、queueHeld 与 runStartedAt，不残留脏控制态", () => {
    const sess = testSession({ status: "idle" });
    useMesh.setState({
      sessions: [sess],
      queues: { s1: [{ id: "q1", text: "待发", images: [] }] },
      runStartedAt: { s1: 1234 },
      timelines: { s1: { ...EMPTY_TIMELINE, loaded: true, lastSeq: 10 } },
    });
    setQueueHeld("s1", true, 10);

    const { getByTestId } = render(<QueueHeldProbe sid="s1" />);
    expect(getByTestId("held").textContent).toBe("held");

    act(() => {
      markLiveStateStaleForRecovery(() => undefined);
    });
    expect(useMesh.getState().queues).toEqual({});
    expect(useMesh.getState().runStartedAt).toEqual({});
    expect(getByTestId("held").textContent).toBe("open");
  });

  it("存在旧缓存条目但 loaded=false 且加载失败时，底部展示可见重试入口避免静默黑洞", () => {
    const onRetry = vi.fn();
    const sess = testSession({ status: "idle" });
    const entries = foldEvents(
      [
        {
          seq: 1,
          ts: 100,
          session_id: "s1",
          event: { type: "user_message", text: "历史消息", images: [] },
        },
      ],
      EMPTY_TIMELINE,
    ).entries;

    render(
      <Flow
        session={sess}
        entries={entries}
        range={{ start: 0, end: 0, topPx: 0, bottomPx: 0 }}
        loaded={false}
        loadError="请求超时"
        onRetryLoad={onRetry}
        loadingMore={false}
        loadEarlierFailed={false}
        topSpacerRef={{ current: null }}
        bottomSpacerRef={{ current: null }}
        active
      />,
    );

    const btn = screen.getByRole("button", { name: /同步最新消息失败（请求超时），点击重试/ });
    btn.click();
    expect(onRetry).toHaveBeenCalledTimes(1);
  });

  it("consumePendingSend 内容不匹配时绝不误删在途发送气泡", () => {
    addPendingSend({
      key: "k1",
      sessionId: "s1",
      text: "我的带图消息",
      images: [],
      ts: 1,
      mode: "send",
    });
    const { getByTestId } = render(<PendingProbe sid="s1" />);
    expect(getByTestId("pending").textContent).toBe("我的带图消息");

    act(() => {
      consumePendingSend("s1", "另一台设备的消息", 0);
    });
    expect(getByTestId("pending").textContent).toBe("我的带图消息");

    act(() => {
      consumePendingSend("s1", "我的带图消息", 0);
    });
    expect(getByTestId("pending").textContent).toBe("");
  });

  it("TurnChangesBar 重建回落 Diff 时不重复拼接 ++/-- 前缀", () => {
    const diffOut = [
      "--- a/src/demo.ts",
      "+++ b/src/demo.ts",
      "@@ -1,2 +1,2 @@",
      " const a = 1;",
      "-const b = 2;",
      "+const b = 3;",
    ].join("\n");
    const summary = collectTurnFileChanges(
      [
        {
          kind: "tool",
          id: "c1",
          name: "edit",
          input: "src/demo.ts",
          output: diffOut,
          ok: true,
          startedAt: 100,
          durationMs: 10,
        },
      ],
      "/repo",
    );
    expect(summary.files).toHaveLength(1);
    const diff = summary.files[0]?.diff ?? "";
    expect(diff).toContain("\n-const b = 2;\n+const b = 3;");
    expect(diff).not.toContain("--const b");
    expect(diff).not.toContain("++const b");
  });

  it("TurnChangesBar 忽略 execute/read 输出的只读 git show/diff，不误报修改了文件", () => {
    const gitShowOut = [
      "diff --git a/src/math_utils.py b/src/math_utils.py",
      "--- a/src/math_utils.py",
      "+++ b/src/math_utils.py",
      "@@ -1,2 +1,2 @@",
      "-old()",
      "+new()",
    ].join("\n");
    const summary = collectTurnFileChanges(
      [
        {
          kind: "tool",
          id: "cmd-1",
          name: "execute",
          input: "git show 0123456789a",
          output: gitShowOut,
          ok: true,
          startedAt: 100,
          durationMs: 20,
        },
        {
          kind: "tool",
          id: "read-1",
          name: "read",
          input: "patch.diff",
          output: gitShowOut,
          ok: true,
          startedAt: 120,
          durationMs: 5,
        },
      ],
      "/repo",
    );
    expect(summary.files).toEqual([]);
    expect(summary.totalAdded).toBe(0);
    expect(summary.totalRemoved).toBe(0);
  });
});

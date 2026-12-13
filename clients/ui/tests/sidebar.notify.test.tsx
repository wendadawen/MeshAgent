// 跨端同步置顶、移动端侧栏时间与更多菜单、T2 单通道通知及错误 Toast 语义隔离回归测试。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ClientBridge } from "../src/bridge/interface";
import { Toasts } from "../src/components/overlays";
import * as actionsMod from "../src/state/actions";
import { alertError, fail } from "../src/state/errors";
import { announceAlerts } from "../src/state/notify";
import { ingest, useMesh } from "../src/state/store";
import * as connection from "../src/state/connection";
import type { EventEnvelope } from "../src/protocol";
import type { QueuedMessage, Session } from "../src/state/types";
import { TopBar } from "../src/views/chat/TopBar";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { SessionList } from "../src/views/sidebar/SessionList";
import { toneOf } from "../src/views/sidebar/SessionRow";

function makeSession(overrides: Partial<Session> & { id: string; title: string }): Session {
  return {
    provider: "agy",
    model: "gemini-4-neon",
    effort: null,
    fast: false,
    thinking: false,
    cwd: "/tmp/mesh",
    permission: "auto",
    status: "idle",
    external_id: null,
    parent_id: null,
    archived: false,
    unread: false,
    pinned_at: null,
    context_used: 0,
    context_limit: 0,
    process_alive: false,
    created_at: 1_000,
    updated_at: Date.now() - 3_600_000,
    ...overrides,
  };
}

describe("Hub 置顶同步、移动端侧栏菜单与 T2 通知收敛", () => {
  beforeEach(() => {
    useMesh.setState({
      sessions: [],
      activeId: null,
      mode: "chat",
      queues: {},
      collabs: {},
      runStartedAt: {},
      quotas: [],
      toasts: [],
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("手动归档出错明确提示子会话及失败原因且不篡改归档态", async () => {
    const child = makeSession({ id: "c1", title: "修复任务", parent_id: "p" });
    useMesh.setState({ sessions: [child], lastSeq: 1 });
    vi.spyOn(connection, "invoke").mockRejectedValue(fail("workspace", "快照提交失败"));
    await actionsMod.archive(child.id, true);
    expect(useMesh.getState().toasts).toMatchObject([
      { text: "子会话「修复任务」归档失败", tone: "error", detail: "快照提交失败" },
    ]);
    expect(useMesh.getState().sessions[0]?.archived).toBe(false);
  });

  it("SessionList 按 pinned_at 倒序置顶，且移动端更多菜单可触发置顶与归档并保留相对时间", async () => {
    const pinSpy = vi.spyOn(actionsMod, "pin").mockResolvedValue(undefined);
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    const s1 = makeSession({ id: "s1", title: "早置顶", pinned_at: 1000 });
    const s2 = makeSession({ id: "s2", title: "后置顶", pinned_at: 2000 });
    const s3 = makeSession({ id: "s3", title: "普通会话", pinned_at: null });
    useMesh.setState({ sessions: [s1, s2, s3] });

    const view = render(<SessionList query="" narrow />);
    const titles = Array.from(view.container.querySelectorAll("button")).map((b) => b.textContent);
    const idx2 = titles.findIndex((t) => t?.includes("后置顶"));
    const idx1 = titles.findIndex((t) => t?.includes("早置顶"));
    const idx3 = titles.findIndex((t) => t?.includes("普通会话"));
    expect(idx2).toBeGreaterThanOrEqual(0);
    expect(idx2).toBeLessThan(idx1);
    expect(idx1).toBeLessThan(idx3);
    // 相对时间保留在 DOM 中供移动端展示
    expect(view.container.textContent).toContain("1 小时");

    const moreButtons = view.container.querySelectorAll('button[title="更多操作"]');
    expect(moreButtons.length).toBe(3);
    // 打开「普通会话」的更多菜单并点击置顶
    fireEvent.click(moreButtons[2]);
    const pinItem = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "置顶",
    );
    expect(pinItem).toBeDefined();
    if (pinItem) fireEvent.click(pinItem);
    await waitFor(() => expect(pinSpy).toHaveBeenCalledWith("s3", true));

    // 打开「后置顶」的更多菜单并点击归档
    fireEvent.click(moreButtons[0]);
    const archiveItem = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "归档",
    );
    expect(archiveItem).toBeDefined();
    if (archiveItem) fireEvent.click(archiveItem);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledWith("s2", true));
  });

  it("执行中和已完成未读的状态分别标在对应会话上", () => {
    const runningS = makeSession({ id: "s-run", title: "运行中任务", status: "running" });
    const doneUnread = makeSession({ id: "s-done", title: "已完成未读", unread: true });
    useMesh.setState({
      sessions: [runningS, doneUnread],
      runStartedAt: { "s-run": Date.now() - 8000 },
    });
    const { getByTitle } = render(<SessionList query="" narrow={false} />);
    expect(getByTitle("运行中任务").contains(getByTitle("执行中"))).toBe(true);
    expect(getByTitle("已完成未读").contains(getByTitle("已完成（未读）"))).toBe(true);
  });

  it("出错会话侧栏红点仅在未读且未归档时亮起，已读后恢复空闲点", () => {
    const errUnread = makeSession({ id: "e1", title: "出错未读", status: "error", unread: true });
    const errRead = makeSession({ id: "e2", title: "出错已读", status: "error", unread: false });
    const errArch = makeSession({
      id: "e3",
      title: "出错归档",
      status: "error",
      unread: true,
      archived: true,
    });
    expect(toneOf(errUnread, true)).toBe("error");
    expect(toneOf(errRead, false)).toBe("idle");
    expect(toneOf(errArch, true)).toBe("idle");
    useMesh.setState({ sessions: [errUnread, errRead] });
    const { getByTitle } = render(<SessionList query="" narrow={false} />);
    expect(getByTitle("出错未读").contains(getByTitle("执行失败"))).toBe(true);
    expect(getByTitle("出错已读").querySelector('[title="执行失败"]')).toBeNull();
  });

  it("项目分组归档需二次确认，仅归档该分组内未置顶会话且不误伤置顶会话", async () => {
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    const pinnedSameDir = makeSession({ id: "p1", title: "置顶保留", cwd: "/tmp", pinned_at: 100 });
    const g1 = makeSession({ id: "g1", title: "临时会话 1", cwd: "/tmp" });
    const g2 = makeSession({ id: "g2", title: "临时会话 2", cwd: "/tmp" });
    useMesh.setState({ sessions: [pinnedSameDir, g1, g2] });

    const view = render(<SessionList query="" narrow={false} />);
    const archBtn = view.container.querySelector('button[title="归档「tmp」全部 2 个会话"]');
    expect(archBtn).not.toBeNull();
    // 第一次点击进入二次确认态，不立即归档
    if (archBtn) fireEvent.click(archBtn);
    expect(archiveSpy).not.toHaveBeenCalled();

    const confirmBtn = Array.from(view.container.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "确认(2)",
    );
    expect(confirmBtn).toBeDefined();
    if (confirmBtn) fireEvent.click(confirmBtn);
    await waitFor(() => {
      expect(archiveSpy).toHaveBeenCalledTimes(2);
      expect(archiveSpy).toHaveBeenCalledWith("g1", true);
      expect(archiveSpy).toHaveBeenCalledWith("g2", true);
      expect(archiveSpy).not.toHaveBeenCalledWith("p1", true);
    });
  });

  it("T2 通知仅走系统原生通知，兼容无 target 普通通知并为实时事件附带真实定位 ID（不含正文或密钥）", () => {
    const notify = vi.fn().mockResolvedValue(undefined);
    const bridge = {
      capabilities: { canNativeNotify: true, nativeBackgroundNotify: false },
      notify,
    } as unknown as ClientBridge;

    // 普通无 target 通知保持 2 参数调用兼容。
    announceAlerts(bridge, [{ title: "MeshAgent 开发", kind: "done", error: null, away: true }]);
    expect(notify).toHaveBeenCalledWith("MeshAgent 开发", "已完成");
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 真实事件产出的 Alert 仅带 hubId / sessionId / turnId 或 requestId，不携带正文、路径或密钥。
    notify.mockClear();
    const s1 = makeSession({ id: "s-notify", title: "架构排查" });
    useMesh.setState({ hubId: "hub-real", sessions: [s1], activeId: "other", mode: "chat" });
    const alerts = ingest([
      {
        seq: 10,
        ts: 1000,
        session_id: "s-notify",
        event: {
          type: "turn_finished",
          turn_id: "turn-42",
          ok: true,
          interrupted: false,
          error: null,
          duration_ms: 120,
          wait_ms: 0,
          model: null,
          provider: "codex",
          usage: null,
        },
      },
      {
        seq: 11,
        ts: 1001,
        session_id: "s-notify",
        event: {
          type: "approval_requested",
          request: {
            id: "ap-7",
            session_id: "s-notify",
            tool_name: "shell",
            summary: "SECRET_TOKEN=xyz rm -rf /tmp/a",
            detail: "/Users/secret/key",
            created_at: 1001,
          },
        },
      },
      {
        seq: 12,
        ts: 1002,
        session_id: "s-notify",
        event: {
          type: "question_requested",
          request: {
            id: "q-9",
            session_id: "s-notify",
            prompt: "请确认机密配置",
            options: [],
            items: [],
            deferred: false,
            awaiting_parent: false,
            created_at: 1002,
          },
        },
      },
      {
        seq: 13,
        ts: 1003,
        session_id: "s-notify",
        event: {
          type: "request_escalated",
          request_id: "ap-escalated",
          is_question: false,
        },
      },
    ]);
    announceAlerts(bridge, alerts);
    expect(notify).toHaveBeenNthCalledWith(1, "架构排查", "已完成", {
      hubId: "hub-real",
      sessionId: "s-notify",
      kind: "done",
      turnId: "turn-42",
    });
    expect(notify).toHaveBeenNthCalledWith(2, "架构排查", "等待审批", {
      hubId: "hub-real",
      sessionId: "s-notify",
      kind: "approval",
      requestId: "ap-7",
    });
    expect(notify).toHaveBeenNthCalledWith(3, "架构排查", "等待回答", {
      hubId: "hub-real",
      sessionId: "s-notify",
      kind: "question",
      requestId: "q-9",
    });
    expect(notify).toHaveBeenNthCalledWith(4, "架构排查", "等待审批", {
      hubId: "hub-real",
      sessionId: "s-notify",
      kind: "approval",
      requestId: "ap-escalated",
    });
    for (const [, , target] of notify.mock.calls) {
      expect(JSON.stringify(target)).not.toContain("SECRET_TOKEN");
      expect(JSON.stringify(target)).not.toContain("/Users/secret/key");
      expect(JSON.stringify(target)).not.toContain("请确认机密配置");
    }
  });

  it("错误提示具备独立 error 语义与关闭按钮，配对码空值走弹窗内联提示", () => {
    alertError(fail("forbidden", "无权执行该操作"));
    const toasts = useMesh.getState().toasts;
    expect(toasts).toHaveLength(1);
    expect(toasts[0]?.tone).toBe("error");

    const onClose = vi.fn();
    const toastView = render(<Toasts items={toasts} onClose={onClose} />);
    const alertEl = toastView.container.querySelector('[role="alert"]');
    expect(alertEl).not.toBeNull();
    const closeBtn = toastView.container.querySelector('button[aria-label="关闭"]');
    expect(closeBtn).not.toBeNull();
    if (closeBtn) fireEvent.click(closeBtn);
    expect(onClose).toHaveBeenCalledWith(toasts[0]?.id);
    toastView.unmount();

    // AddHubDialog 空提交就地报错且不弹 Toast
    useMesh.setState({ toasts: [] });
    const dlg = render(<AddHubDialog />);
    const connectBtn = Array.from(dlg.container.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "连接",
    );
    expect(connectBtn).toBeDefined();
    if (connectBtn) fireEvent.click(connectBtn);
    expect(dlg.container.querySelector('[role="alert"]')?.textContent).toBe("请输入配对码");
    expect(useMesh.getState().toasts).toHaveLength(0);
    dlg.unmount();
  });

  it("TopBar 按当前模型精准匹配所属额度池，不拿无关池子 0% 误报，并可原地弹出全厂商额度卡片", () => {
    const geminiSession = makeSession({
      id: "s-top",
      title: "开发中",
      provider: "agy",
      model: "gemini-4-neon",
    });
    const claudeSession = makeSession({
      id: "s-claude",
      title: "Claude 调试",
      provider: "agy",
      model: "claude-opus-5-5",
    });
    const future = Date.now() + 2 * 3_600_000;
    const mkBucket = (label: string, remaining_percent: number) => ({
      label,
      source: "official" as const,
      remaining_percent,
      resets_at: future,
    });
    useMesh.setState({
      sessions: [geminiSession, claudeSession],
      activeId: geminiSession.id,
      quotas: [
        {
          provider: "codex",
          logged_in: true,
          plan_label: "Plus",
          buckets: [mkBucket("5 小时", 78), mkBucket("7 天", 36)],
        },
        {
          provider: "cursor",
          logged_in: true,
          plan_label: "Pro",
          buckets: [mkBucket("本账期套餐", 0), mkBucket("按量上限", 75)],
        },
        {
          provider: "agy",
          logged_in: true,
          plan_label: "Antigravity",
          buckets: [mkBucket("Gemini · 5 小时", 84), mkBucket("Claude / GPT · 5 小时", 0)],
        },
      ],
    });

    // 1. Gemini 模型会话必须展示 Gemini 池的 84%，不能被 Claude 池的 0% 拖成 0%
    const view = render(
      <TopBar session={geminiSession} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    const quotaBtn = Array.from(view.container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Gemini84%"),
    );
    expect(quotaBtn).toBeDefined();
    // 进度条按「剩余电量」同向渲染：84% 对应 width=84
    const barRects = quotaBtn?.querySelectorAll("rect");
    expect(barRects?.[1]?.getAttribute("width")).toBe("84");
    if (quotaBtn) fireEvent.click(quotaBtn);
    expect(document.body.textContent).toContain("实时额度");
    expect(document.body.textContent).toContain("剩余 36%");

    const fullBtn = Array.from(document.body.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("查看官方额度"),
    );
    expect(fullBtn).toBeDefined();
    if (fullBtn) fireEvent.click(fullBtn);
    expect(useMesh.getState().mode).toBe("settings");
    expect(useMesh.getState().settingsPage).toBe("usage");
    view.unmount();

    // 2. Claude 模型会话池子归零但 Gemini/其他厂商有余量时，提示「当前 0%」而非裸 0%
    const view2 = render(
      <TopBar session={claudeSession} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    const zeroBtn = Array.from(view2.container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("当前0%"),
    );
    expect(zeroBtn).toBeDefined();
    expect(zeroBtn?.getAttribute("title")).toContain("其他模型或厂商仍有可用额度");
    expect(zeroBtn?.querySelectorAll("rect")?.[1]?.getAttribute("width")).toBe("0");
    view2.unmount();

    // 3. Cursor 套餐归零但按量上限有 75% 时，展示按量 75%
    const cursorSession = makeSession({
      id: "s-cur",
      title: "Cursor",
      provider: "cursor",
      model: "grok-4.7",
    });
    const view3 = render(
      <TopBar session={cursorSession} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    expect(view3.container.textContent).toContain("按量75%");
    view3.unmount();
  });

  it("SessionList 仅按主会话组织，不再渲染子会话树、展开按钮或批量清理已完成子会话菜单", () => {
    const parent = makeSession({ id: "p1", title: "Hy-Decision 开发" });
    const runningKid = makeSession({
      id: "k-run",
      parent_id: "p1",
      title: "正在盯守任务",
      status: "running",
    });
    const idleKids = [1, 2, 3].map((n) =>
      makeSession({ id: `k-idle-${n}`, parent_id: "p1", title: `历史子任务${n}` }),
    );
    useMesh.setState({ sessions: [parent, runningKid, ...idleKids] });

    const view = render(<SessionList query="" narrow={false} />);
    expect(view.container.textContent).toContain("Hy-Decision 开发");
    expect(view.container.textContent).not.toContain("正在盯守任务");
    expect(view.container.textContent).not.toContain("历史子任务1");
    expect(view.container.textContent).not.toContain("已完成子会话");
    expect(view.container.querySelector('button[title="收起子会话"]')).toBeNull();
    expect(view.container.querySelector('button[title="展开子会话"]')).toBeNull();

    const parentRow = view.getByTitle("Hy-Decision 开发");
    const parentMore = parentRow.querySelector('button[title="更多操作"]');
    expect(parentMore).not.toBeNull();
    if (parentMore) fireEvent.click(parentMore);
    expect(document.body.textContent).not.toContain("清理已完成子会话");
  });

  it("父会话仍有直属协作或用户排队时不早报完成，但保留失败、审批、提问与最终完成提醒", () => {
    const fin = (
      seq: number,
      session_id: string,
      turn_id: string,
      ok = true,
      interrupted = false,
    ): EventEnvelope => ({
      seq,
      ts: 2_000 + seq,
      session_id,
      event: {
        type: "turn_finished",
        turn_id,
        ok,
        interrupted,
        error: ok ? null : { code: "turn_failed", detail: "执行失败" },
        duration_ms: 80,
        wait_ms: 0,
        model: null,
        provider: "codex",
        usage: null,
      },
    });
    const q1: QueuedMessage = { id: "q1", text: "补充一步", images: [], queued_at: 2_000 };
    const parent = makeSession({ id: "p-main", title: "主任务", unread: true });
    const child = makeSession({ id: "c-1", parent_id: "p-main", title: "子任务", status: "idle" });
    useMesh.setState({
      hubId: "hub-1",
      sessions: [parent, child],
      activeId: "other",
      runStartedAt: { "p-main": 1_500 },
    });

    // 1. 同批直属协作进入 running / waiting_approval 或父会话有排队时，抑制父成功且不改未读、不漏清运行态。
    expect(
      ingest([
        {
          seq: 1,
          ts: 2_001,
          session_id: "c-1",
          event: { type: "session_updated", session: { ...child, status: "running" } },
        },
        fin(2, "p-main", "t-run"),
      ]),
    ).toEqual([]);
    expect(useMesh.getState().runStartedAt["p-main"]).toBeUndefined();
    expect(useMesh.getState().sessions.find((s) => s.id === "p-main")?.unread).toBe(true);

    expect(
      ingest([
        {
          seq: 3,
          ts: 2_003,
          session_id: "c-1",
          event: { type: "session_updated", session: { ...child, status: "waiting_approval" } },
        },
        fin(4, "p-main", "t-wait"),
        fin(5, "p-main", "t-fail-busy", false),
      ]).map((a) => [a.kind, a.target?.turnId]),
    ).toEqual([["failed", "t-fail-busy"]]);

    // 2. 协作已空闲但父有用户排队时同样抑制（即使同批随后出队开始下一轮），失败/审批/提问/停止语义均不变。
    const mixed = ingest([
      {
        seq: 6,
        ts: 2_006,
        session_id: "c-1",
        event: { type: "session_updated", session: { ...child, status: "idle" } },
      },
      { seq: 7, ts: 2_007, session_id: "p-main", event: { type: "queue_updated", queue: [q1] } },
      fin(8, "p-main", "t-queued"),
      fin(9, "p-main", "t-stop", true, true),
      fin(10, "p-main", "t-fail", false),
      {
        seq: 11,
        ts: 2_011,
        session_id: "c-1",
        event: {
          type: "approval_requested",
          request: {
            id: "ap-1",
            session_id: "c-1",
            tool_name: "shell",
            summary: "run",
            detail: "",
            created_at: 2_011,
          },
        },
      },
      {
        seq: 12,
        ts: 2_012,
        session_id: "p-main",
        event: {
          type: "question_requested",
          request: {
            id: "qs-1",
            session_id: "p-main",
            prompt: "确认？",
            options: [],
            items: [],
            deferred: false,
            awaiting_parent: false,
            created_at: 2_012,
          },
        },
      },
      { seq: 13, ts: 2_013, session_id: "p-main", event: { type: "queue_updated", queue: [] } },
    ]);
    expect(mixed.map((a) => [a.kind, a.target?.turnId ?? a.target?.requestId])).toEqual([
      ["failed", "t-fail"],
      ["approval", "ap-1"],
      ["question", "qs-1"],
    ]);

    // 3. 排队清空且直属协作已空闲后，后续最终成功正常发出 done。
    expect(ingest([fin(14, "p-main", "t-final")])).toMatchObject([
      { kind: "done", title: "主任务", target: { sessionId: "p-main", turnId: "t-final" } },
    ]);

    // 4. 无关会话繁忙/排队、子会话已独立或已归档均不抑制父完成，已独立子会话自身完成也正常提醒。
    const otherParent = makeSession({ id: "p-other", title: "别的主会话", status: "running" });
    const otherChild = makeSession({
      id: "c-other",
      parent_id: "p-other",
      title: "别的子会话",
      status: "running",
    });
    const archivedChild = makeSession({
      id: "c-arch",
      parent_id: "p-main",
      title: "已归档子会话",
      status: "running",
      archived: true,
    });
    useMesh.setState({
      sessions: [parent, child, otherParent, otherChild, archivedChild],
      queues: { "p-other": [q1] },
    });

    const afterDetach = ingest([
      {
        seq: 15,
        ts: 2_015,
        session_id: "c-1",
        event: {
          type: "session_updated",
          session: { ...child, parent_id: null, status: "running" },
        },
      },
      fin(16, "p-main", "t-after-detach"),
      fin(17, "c-1", "t-child-detached"),
    ]);
    expect(afterDetach.map((a) => [a.kind, a.target?.sessionId, a.target?.turnId])).toEqual([
      ["done", "p-main", "t-after-detach"],
      ["done", "c-1", "t-child-detached"],
    ]);
  });
});

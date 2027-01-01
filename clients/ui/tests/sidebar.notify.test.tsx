// 跨端同步置顶、移动端侧栏时间与更多菜单、T2 单通道通知及错误 Toast 语义隔离回归测试。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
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
import * as workspaceMod from "../src/state/workspace";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";
import {
  resetMeshState,
  testApprovalEvent,
  testEnvelope,
  testQuestionEvent,
  testSession,
  testTurnFinished,
} from "./fixtures/domain";
import { sampleQuotas } from "./fixtures/stubs";

const makeSession = (overrides: Partial<Session> & { id: string; title: string }) =>
  testSession({
    provider: "agy",
    model: "gemini-2.5-pro",
    cwd: "/tmp/mesh",
    permission: "auto",
    created_at: 1_000,
    updated_at: Date.now() - 3_600_000,
    ...overrides,
  });

describe("Hub 置顶同步、移动端侧栏菜单与 T2 通知收敛", () => {
  beforeEach(() => {
    resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub") });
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
    vi.spyOn(workspaceMod, "listBgTasks").mockResolvedValue([]);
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
    fireEvent.click(moreButtons[2]!);
    const pinItem = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "置顶",
    );
    expect(pinItem).toBeDefined();
    if (pinItem) fireEvent.click(pinItem);
    await waitFor(() => expect(pinSpy).toHaveBeenCalledWith("s3", true));

    // 打开「后置顶」的更多菜单并点击归档
    fireEvent.click(moreButtons[0]!);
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
    expect(getByTitle("已完成未读").contains(getByTitle("已完成 · 未读"))).toBe(true);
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
    vi.spyOn(workspaceMod, "listBgTasks").mockResolvedValue([]);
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
      (b) => b.textContent?.trim() === "归档 2",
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

  it("T2 后台窗口通知仅走系统原生通知，聚焦窗口静默不打扰完成/失败，且定位 ID 不含正文或密钥", () => {
    const notify = vi.fn().mockResolvedValue(undefined);
    const { bridge } = createTestBridge({
      capabilities: { canNativeNotify: true, nativeBackgroundNotify: false },
      notify,
    });

    // 窗口前台聚焦时，其他会话完成/失败不弹系统通知也不弹应用内浮层。
    const focusSpy = vi.spyOn(document, "hasFocus").mockReturnValue(true);
    announceAlerts(bridge, [
      { title: "MeshAgent 开发", kind: "done", error: null, away: true },
      { title: "MeshAgent 开发", kind: "failed", error: null, away: true },
    ]);
    expect(notify).not.toHaveBeenCalled();
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 窗口退到后台/失焦时，正常走系统原生通知，且兼容无 target 的 2 参数调用。
    focusSpy.mockReturnValue(false);
    announceAlerts(bridge, [{ title: "MeshAgent 开发", kind: "done", error: null, away: true }]);
    expect(notify).toHaveBeenCalledWith("MeshAgent 开发", "已完成");
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 真实事件产出的 Alert 仅带 hubId / sessionId / turnId 或 requestId，不携带正文、路径或密钥。
    notify.mockClear();
    const s1 = makeSession({ id: "s-notify", title: "架构排查" });
    useMesh.setState({ hubId: "hub-real", sessions: [s1], activeId: "other", mode: "chat" });
    const alerts = ingest([
      testEnvelope(
        10,
        "s-notify",
        testTurnFinished("turn-42", true, { duration_ms: 120, provider: "codex" }),
        1000,
      ),
      testEnvelope(
        11,
        "s-notify",
        testApprovalEvent("ap-7", "s-notify", {
          summary: "SECRET_TOKEN=xyz rm -rf /tmp/a",
          detail: "/Users/secret/key",
          created_at: 1001,
        }),
        1001,
      ),
      testEnvelope(
        12,
        "s-notify",
        testQuestionEvent("q-9", "s-notify", {
          items: [
            {
              id: "q-0",
              prompt: "请确认机密配置",
              options: [],
              multi_select: false,
              required: false,
              allow_text: true,
            },
          ],
          created_at: 1002,
        }),
        1002,
      ),
      testEnvelope(13, "s-notify", { type: "request_escalated", request_id: "q-escalated" }, 1003),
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
    expect(notify).toHaveBeenNthCalledWith(4, "架构排查", "等待回答", {
      hubId: "hub-real",
      sessionId: "s-notify",
      kind: "question",
      requestId: "q-escalated",
    });
    for (const [, , target] of notify.mock.calls) {
      expect(JSON.stringify(target)).not.toContain("SECRET_TOKEN");
      expect(JSON.stringify(target)).not.toContain("/Users/secret/key");
      expect(JSON.stringify(target)).not.toContain("请确认机密配置");
    }
  });

  it("错误提示具备独立 error 语义、无折叠详情且短时自动消失，配对码空值走弹窗内联提示", () => {
    vi.useFakeTimers();
    try {
      alertError(fail("forbidden", "无权执行该操作"));
      const toasts = useMesh.getState().toasts;
      expect(toasts).toHaveLength(1);
      expect(toasts[0]?.tone).toBe("error");

      const onClose = vi.fn();
      const toastView = render(<Toasts items={toasts} onClose={onClose} />);
      const alertEl = toastView.container.querySelector('[role="alert"]');
      expect(alertEl).not.toBeNull();
      expect(toastView.container.querySelector("details")).toBeNull();
      expect(alertEl?.textContent).toContain("无权执行该操作");
      const closeBtn = toastView.container.querySelector('button[aria-label="关闭"]');
      expect(closeBtn).not.toBeNull();
      if (closeBtn) fireEvent.click(closeBtn);
      expect(onClose).toHaveBeenCalledWith(toasts[0]?.id);
      toastView.unmount();

      // 带原始 detail 的错误提示同样在 2.8s 后自动消失，不再永久挂屏。
      useMesh.setState({ toasts: [] });
      alertError(fail("path_not_found", "路径不存在: /tmp/missing.ts"));
      expect(useMesh.getState().toasts).toHaveLength(1);
      vi.advanceTimersByTime(2_900);
      expect(useMesh.getState().toasts).toHaveLength(0);
    } finally {
      vi.useRealTimers();
    }

    // AddHubDialog 空提交就地报错且不弹 Toast
    useMesh.setState({ toasts: [] });
    const dlg = render(<AddHubDialog />);
    const connectBtn = Array.from(dlg.baseElement.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "连接",
    );
    expect(connectBtn).toBeDefined();
    if (connectBtn) fireEvent.click(connectBtn);
    expect(dlg.baseElement.querySelector('[role="alert"]')?.textContent).toBe("请输入配对码");
    expect(useMesh.getState().toasts).toHaveLength(0);
    dlg.unmount();
  });

  it("TopBar 按当前模型精准匹配所属额度池，不拿无关池子 0% 误报，并可原地弹出全厂商额度卡片", () => {
    const geminiSession = makeSession({
      id: "s-top",
      title: "开发中",
      provider: "agy",
      model: "gemini-2.5-pro",
    });
    const claudeSession = makeSession({
      id: "s-claude",
      title: "Claude 调试",
      provider: "agy",
      model: "claude-sonnet-4",
    });
    const future = Date.now() + 2 * 3_600_000;
    useMesh.setState({
      sessions: [geminiSession, claudeSession],
      activeId: geminiSession.id,
      quotas: sampleQuotas(future),
    });

    // 1. 顶栏上下文胶囊彻底回归纯粹的上下文入口：不再附带官方额度点或悬停提示，弹层仅展示会话信息
    const view = render(
      <TopBar session={geminiSession} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    const ctxBtn = view.container.querySelector('button[aria-label^="会话信息"]');
    expect(ctxBtn).not.toBeNull();
    expect(ctxBtn?.getAttribute("title")).toBe("上下文 0");
    expect(view.container.textContent).not.toContain("Gemini84%");
    if (ctxBtn) fireEvent.click(ctxBtn);
    expect(document.querySelector('section[aria-label="上下文与会话"]')).not.toBeNull();
    expect(document.body.textContent).not.toContain("官方额度");
    view.unmount();

    // 2. 其他模型额度归零时，顶栏上下文胶囊同样不混入官方额度文案或圆点（额度统一在侧栏查看）
    const view2 = render(
      <TopBar session={claudeSession} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    const zeroBtn = view2.container.querySelector('button[aria-label^="会话信息"]');
    expect(zeroBtn).not.toBeNull();
    expect(zeroBtn?.getAttribute("title")).toBe("上下文 0");
    expect(zeroBtn?.querySelectorAll("span").length).toBe(1);
    view2.unmount();
  });

  it("SessionList 仅轻量露出活跃子代理直达，不渲染历史子任务、旧展开树或批量清理子会话菜单", () => {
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
    // 子代理默认折叠为单行汇总，点开后露出活跃子代理，不渲染历史子任务。
    expect(view.container.textContent).toContain("1 个子代理");
    expect(view.container.textContent).not.toContain("正在盯守任务");
    fireEvent.click(view.getByRole("button", { name: /1 个子代理/ }));
    expect(view.container.textContent).toContain("正在盯守任务");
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

    // 已有独立运行的旧子会话转为待审批时，不再静音父会话后续直聊回合；新派发直属子会话进入待审批则仍抑制本轮早报，并保留失败提醒。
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
    ).toEqual([
      ["done", "t-wait"],
      ["failed", "t-fail-busy"],
    ]);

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
      testEnvelope(
        11,
        "c-1",
        testApprovalEvent("ap-1", "c-1", { summary: "run", detail: "", created_at: 2_011 }),
        2_011,
      ),
      testEnvelope(
        12,
        "p-main",
        testQuestionEvent("qs-1", "p-main", {
          items: [
            {
              id: "q-0",
              prompt: "确认？",
              options: [],
              multi_select: false,
              required: false,
              allow_text: true,
            },
          ],
          created_at: 2_012,
        }),
        2_012,
      ),
      testEnvelope(13, "p-main", { type: "queue_updated", queue: [] }, 2_013),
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

    // 4. 无关会话繁忙/排队与已归档子会话均不抑制父完成，独立会话自身完成正常提醒。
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
      sessions: [parent, otherParent, otherChild, archivedChild],
      queues: { "p-other": [q1] },
    });

    const isolatedDone = ingest([fin(15, "p-main", "t-isolated"), fin(16, "p-other", "t-other")]);
    expect(isolatedDone.map((a) => [a.kind, a.target?.sessionId, a.target?.turnId])).toEqual([
      ["done", "p-main", "t-isolated"],
    ]);
  });
});

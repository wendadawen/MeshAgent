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
import type { Session } from "../src/state/types";
import { TopBar } from "../src/views/chat/TopBar";
import { AddHubDialog } from "../src/views/dialogs/RosterDialogs";
import { SessionList } from "../src/views/sidebar/SessionList";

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
    worktree_branch: null,
    worktree_base_branch: null,
    roster_row_id: null,
    roster: { rows: [], silent_wake_minutes: 5 },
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
      runStartedAt: {},
      quotas: [],
      toasts: [],
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("手动归档与后台级联出错都明确提示子会话及失败原因", async () => {
    const child = makeSession({ id: "c1", title: "修复任务", parent_id: "p" });
    useMesh.setState({ sessions: [child], lastSeq: 1 });
    vi.spyOn(connection, "invoke").mockRejectedValue(fail("workspace", "快照提交失败"));
    await actionsMod.archive(child.id, true);
    expect(useMesh.getState().toasts).toMatchObject([
      { text: "子会话「修复任务」归档失败", tone: "error", detail: "快照提交失败" },
    ]);
    expect(useMesh.getState().sessions[0]?.archived).toBe(false);
    ingest([{
      seq: 2, ts: 12, session_id: null,
      event: { type: "child_archive_failed", child_id: "c2", title: "检查任务", detail: "清理目录失败" },
    }]);
    expect(useMesh.getState().lastSeq).toBe(2);
    expect(useMesh.getState().toasts[1]).toMatchObject({
      text: "子会话「检查任务」归档失败", tone: "error", detail: "清理目录失败",
    });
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

  it("运行中与已完成未读分别使用旋转环与绿色对勾，形态和颜色双重区隔", () => {
    const runningS = makeSession({ id: "s-run", title: "运行中任务", status: "running" });
    const doneUnread = makeSession({ id: "s-done", title: "已完成未读", unread: true });
    useMesh.setState({
      sessions: [runningS, doneUnread],
      runStartedAt: { "s-run": Date.now() - 8000 },
    });
    const statusView = render(<SessionList query="" narrow={false} />);
    expect(statusView.container.querySelector('[data-tone="running"] svg')).not.toBeNull();
    expect(statusView.container.querySelector('[data-tone="unread"] svg')).not.toBeNull();
    expect(statusView.container.querySelector('[data-tone="running"]')?.getAttribute("title")).toBe(
      "执行中",
    );
    expect(statusView.container.querySelector('[data-tone="unread"]')?.getAttribute("title")).toBe(
      "已完成（未读）",
    );
    statusView.unmount();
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

  it("T2 通知仅走系统原生通知，不再在应用内重复弹出黑底 Toast", () => {
    const notify = vi.fn().mockResolvedValue(undefined);
    const bridge = {
      capabilities: { canNativeNotify: true, nativeBackgroundNotify: false },
      notify,
    } as unknown as ClientBridge;

    announceAlerts(bridge, [{ title: "MeshAgent 开发", kind: "done", error: null, away: true }]);
    expect(notify).toHaveBeenCalledWith("MeshAgent 开发", "已完成");
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("错误提示具备独立 error 语义与关闭按钮，配对码空值走弹窗内联提示", () => {
    alertError(fail("forbidden", "仅管理员可操作"));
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
      input_tokens: 0,
      output_tokens: 0,
      cache_read_tokens: 0,
      cache_creation_tokens: 0,
      has_token_usage: false,
      turns: 0,
      cost_usd_micros: 0,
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
      b.textContent?.includes("查看完整用量统计"),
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

  it("SessionList 智能折叠超出 2 个的已完成子会话，支持单条子会话归档与父会话一键清理已完成子会话", async () => {
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    const parent = makeSession({ id: "p1", title: "Hy-Decision 开发" });
    const runningKid = makeSession({
      id: "k-run",
      parent_id: "p1",
      title: "正在盯守任务",
      status: "running",
    });
    const idleKids = [1, 2, 3, 4].map((n) =>
      makeSession({ id: `k-idle-${n}`, parent_id: "p1", title: `历史子任务${n}` }),
    );
    useMesh.setState({ sessions: [parent, runningKid, ...idleKids] });

    const view = render(<SessionList query="" narrow={false} />);
    // 运行中子会话 + 前 2 个历史子会话直接展示，其余 2 个自动折叠
    expect(view.container.textContent).toContain("正在盯守任务");
    expect(view.container.textContent).toContain("历史子任务1");
    expect(view.container.textContent).toContain("历史子任务2");
    expect(view.container.textContent).not.toContain("历史子任务3");
    const expandBtn = view.getByText("其余 2 个已完成子会话");
    fireEvent.click(expandBtn);
    expect(view.container.textContent).toContain("历史子任务3");
    expect(view.container.textContent).toContain("历史子任务4");

    // 单条子会话归档按钮绑定到子会话自身 ID（非父会话）
    const kidRow = view.getByTitle("历史子任务1");
    const kidArchiveBtn = kidRow.querySelector('button[title="归档"]');
    expect(kidArchiveBtn).not.toBeNull();
    if (kidArchiveBtn) fireEvent.click(kidArchiveBtn);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledWith("k-idle-1", true));
    archiveSpy.mockClear();

    // 父会话更多菜单提供「清理已完成子会话（4）」，仅归档已完成项、不触碰运行中子会话
    const parentRow = view.getByTitle("Hy-Decision 开发");
    const parentMore = parentRow.querySelector('button[title="更多操作"]');
    expect(parentMore).not.toBeNull();
    if (parentMore) fireEvent.click(parentMore);
    const cleanBtn = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "清理已完成子会话（4）",
    );
    expect(cleanBtn).toBeDefined();
    if (cleanBtn) fireEvent.click(cleanBtn);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledTimes(4));
    expect(archiveSpy).not.toHaveBeenCalledWith("k-run", true);
    expect(archiveSpy).not.toHaveBeenCalledWith("p1", true);
  });
});

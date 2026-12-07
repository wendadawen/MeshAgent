// 跨端同步置顶、移动端侧栏时间与更多菜单、T2 单通道通知及错误 Toast 语义隔离回归测试。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ClientBridge } from "../src/bridge/interface";
import { Toasts } from "../src/components/overlays";
import * as actionsMod from "../src/state/actions";
import { alertError, fail } from "../src/state/errors";
import { announceAlerts } from "../src/state/notify";
import { useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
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
      unread: {},
      runStartedAt: {},
      toasts: [],
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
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
    const doneUnread = makeSession({ id: "s-done", title: "已完成未读" });
    useMesh.setState({
      sessions: [runningS, doneUnread],
      unread: { "s-done": true },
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
});

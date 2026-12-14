// 侧栏会话快捷筛选测试：验证「项目 / 活跃 / 最近」三视图切换、活跃子协作归并计数与排序。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import { Sidebar } from "../src/views/sidebar/Sidebar";

function makeSession(overrides: Partial<Session> & { id: string; title: string }): Session {
  return {
    provider: "codex",
    model: "gpt-5.4",
    effort: null,
    fast: false,
    thinking: false,
    context_tier: null,
    cwd: "/tmp/proj-a",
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
    updated_at: 2_000,
    ...overrides,
  };
}

describe("侧栏会话快捷筛选（项目 / 活跃 / 最近）", () => {
  beforeEach(() => {
    useMesh.setState({
      hubId: "hub-1",
      hubName: "本机 Hub",
      connection: { state: "disconnected", reason: null },
      sessions: [
        makeSession({ id: "s-idle", title: "静止会话", cwd: "/tmp/alpha", updated_at: 9_000 }),
        makeSession({
          id: "s-unread",
          title: "未读会话",
          cwd: "/tmp/beta",
          unread: true,
          updated_at: 5_000,
        }),
        makeSession({
          id: "s-parent",
          title: "带忙子项的主会话",
          cwd: "/tmp/gamma",
          status: "idle",
          updated_at: 4_000,
        }),
        makeSession({
          id: "s-child",
          title: "运行中子协作",
          parent_id: "s-parent",
          cwd: "/tmp/gamma",
          status: "running",
          updated_at: 8_000,
        }),
        makeSession({
          id: "s-wait",
          title: "待审批会话",
          cwd: "/tmp/delta",
          status: "waiting_approval",
          updated_at: 3_000,
        }),
      ],
      activeId: null,
      mode: "chat",
      runStartedAt: {},
      pendingVersion: 0,
      toasts: [],
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("活跃筛选精准汇总运行中/待审批/未读/含忙子项的会话并按优先级排序，最近视图按时间倒序平铺", () => {
    const view = render(<Sidebar narrow={false} onCollapse={() => {}} />);
    // 默认项目分组视图，活跃按钮带实时计数（未读 + 带忙子项 + 待审批 = 3）。
    const activeTab = screen.getByRole("radio", { name: "活跃 3" });
    expect(activeTab).toBeTruthy();

    fireEvent.click(activeTab);
    expect(screen.queryByText("静止会话")).toBeNull();
    const titles = [...view.container.querySelectorAll('[class*="rowSub"]')].map((n) =>
      n.getAttribute("title"),
    );
    expect(titles).toEqual(["待审批会话", "带忙子项的主会话", "未读会话"]);

    // 切换至「最近」平铺视图：按 updated_at 倒序展示全部 4 个顶层会话。
    fireEvent.click(screen.getByRole("radio", { name: "最近" }));
    const recentTitles = [...view.container.querySelectorAll('[class*="rowSub"]')].map((n) =>
      n.getAttribute("title"),
    );
    expect(recentTitles).toEqual(["静止会话", "未读会话", "带忙子项的主会话", "待审批会话"]);
  });
});

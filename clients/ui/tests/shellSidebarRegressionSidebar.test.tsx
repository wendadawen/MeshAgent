// 侧栏菜单、QuickSwitcher、分组折叠、归档确认、PinnedList 与全文搜索回归测试。

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as actionsMod from "../src/state/actions";
import { dispatchBack } from "../src/state/back";
import * as connectionMod from "../src/state/connection";
import * as errorsMod from "../src/state/errors";
import * as hubActionsMod from "../src/state/hubActions";
import * as rpcMod from "../src/state/rpc";
import * as sessionOpsMod from "../src/state/sessionOps";
import { useMesh } from "../src/state/store";
import * as workspaceMod from "../src/state/workspace";
import { PinnedList } from "../src/views/sidebar/PinnedList";
import { QuickSwitcher } from "../src/views/sidebar/QuickSwitcher";
import { QuotaStrip } from "../src/views/sidebar/QuotaStrip";
import { SessionGroupCard } from "../src/views/sidebar/SessionGroupCard";
import { SessionList } from "../src/views/sidebar/SessionList";
import { SessionRow } from "../src/views/sidebar/SessionRow";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { HubMenu, InboxMenu } from "../src/views/sidebar/SidebarMenus";
import {
  isSearchableContentQuery,
  useSessionContentSearch,
} from "../src/views/sidebar/useSessionContentSearch";
import { testCaps, testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";

beforeEach(() => {
  stubMatchMedia(false);
  vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
  resetMeshState({
    hubId: "h1",
    hubName: "主机A",
    hubs: [testHub("h1", "主机A"), testHub("h2", "主机B")],
    connection: testConnectedState("h1", "主机A"),
    sessions: [testSession({ id: "s1", title: "会话一", updated_at: 5_000 })],
    activeId: "s1",
    mode: "chat",
    pendingVersion: 0,
    quotas: [],
    toasts: [],
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("侧栏 BiDi、QuickSwitcher、HubMenu、InboxMenu 与 QuotaStrip", () => {
  it("QuickSwitcher 与 SessionRow 转义 RLO 并在 <bdi> 内隔离渲染", () => {
    const tricky = testSession({
      id: "bidi",
      title: "report_\u202Efdp.exe",
      cwd: "/tmp/dir_\u202Eabc",
      updated_at: 5_000,
    });
    useMesh.setState({ sessions: [tricky], activeId: "bidi" });

    render(
      <>
        <QuickSwitcher open onClose={() => {}} />
        <SessionRow
          session={tricky}
          active
          unread={false}
          pinned={false}
          runStartedAt={null}
          project="dir_\u202Eabc"
          onSelect={() => {}}
        />
      </>,
    );
    expect(screen.getAllByText(/report_\[U\+202E\]fdp\.exe/).length).toBeGreaterThanOrEqual(2);
    expect(document.body.textContent).not.toContain("\u202E");
    expect(document.querySelectorAll("bdi").length).toBeGreaterThanOrEqual(3);
  });

  it("QuickSwitcher 具备完整 ARIA、IME Escape 保护、遮罩防误关、切 Hub 重置并响应返回键", () => {
    const s1 = testSession({ id: "s1", title: "会话甲", updated_at: 5_000 });
    const s2 = testSession({ id: "s2", title: "会话乙", updated_at: 4_000 });
    useMesh.setState({ sessions: [s1, s2], activeId: "s1" });

    const onClose = vi.fn();
    render(<QuickSwitcher open onClose={onClose} />);
    const combo = screen.getByRole("combobox", { name: "搜索会话" }) as HTMLInputElement;
    expect(combo.getAttribute("aria-controls")).toBeTruthy();
    expect(screen.getByRole("listbox", { name: "会话列表" })).toBeTruthy();
    expect(screen.getAllByRole("option")[0]?.getAttribute("tabindex")).toBe("-1");

    // IME compositionend 后伴随 Escape 不误关弹层
    fireEvent.compositionStart(combo);
    fireEvent.compositionEnd(combo);
    fireEvent.keyDown(combo, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();

    // 面板内 pointerDown 后拖到遮罩 click 不关闭弹层
    fireEvent.pointerDown(combo);
    const ovl = document.querySelector("[role='dialog']")!.parentElement!;
    fireEvent.click(ovl);
    expect(onClose).not.toHaveBeenCalled();

    // 切 Hub 重置搜索词
    fireEvent.change(combo, { target: { value: "甲" } });
    expect(combo.value).toBe("甲");
    act(() => useMesh.setState({ hubId: "h2", sessions: [s1] }));
    expect(combo.value).toBe("");

    // 独立响应移动端返回键 dispatchBack
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("HubMenu 与 QuotaStrip 暴露 aria-controls、支持方向键导航且 switchHub 防连点", async () => {
    let resolveSwitch!: () => void;
    const switchSpy = vi.spyOn(hubActionsMod, "switchHub").mockImplementation(
      () =>
        new Promise<void>((res) => {
          resolveSwitch = res;
        }),
    );
    const s1 = testSession({ id: "s1", title: "测试会话", updated_at: 5_000 });
    render(
      <>
        <HubMenu />
        <SessionRow
          session={s1}
          active
          unread={false}
          pinned={false}
          runStartedAt={null}
          onSelect={() => {}}
          onPin={() => {}}
          onArchive={() => {}}
        />
        <QuotaStrip />
      </>,
    );

    const hubBtn = screen.getByRole("button", { name: /切换 Hub/ });
    fireEvent.click(hubBtn);
    expect(hubBtn.getAttribute("aria-controls")).toBeTruthy();
    const pop = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    fireEvent.keyDown(pop, { key: "ArrowDown" });
    expect(document.activeElement?.getAttribute("role")).toBe("menuitemcheckbox");

    const hubB = screen.getByRole("menuitem", { name: /主机B/ });
    fireEvent.click(hubB);
    fireEvent.click(hubB);
    expect(switchSpy).toHaveBeenCalledTimes(1);
    await act(async () => resolveSwitch());

    const quotaBtn = screen.getByTitle("查看三家厂商官方剩余额度明细");
    expect(quotaBtn.getAttribute("aria-haspopup")).toBe("dialog");
    fireEvent.click(quotaBtn);
    expect(quotaBtn.getAttribute("aria-controls")).toBeTruthy();
  });

  it("InboxMenu 空列表复位 open，且按 sessionId:id 隔离锁并防重复提交", async () => {
    const loadSpy = vi.spyOn(hubActionsMod, "loadPending").mockResolvedValue([
      {
        kind: "approval",
        sessionId: "s1",
        id: "dup",
        tool: "bash",
        command: "ls",
        reason: null,
        ts: Date.now(),
      },
      {
        kind: "approval",
        sessionId: "s2",
        id: "dup",
        tool: "bash",
        command: "pwd",
        reason: null,
        ts: Date.now(),
      },
    ]);
    useMesh.setState({
      sessions: [
        testSession({ id: "s1", status: "waiting_approval", updated_at: 5_000 }),
        testSession({ id: "s2", status: "waiting_approval", updated_at: 4_000 }),
      ],
      pendingVersion: 1,
    });
    render(<InboxMenu />);
    fireEvent.click(await screen.findByRole("button", { name: /待处理/ }));
    const allowButtons = screen.getAllByRole("button", { name: "允许" });
    expect(allowButtons.length).toBe(2);

    let resolveFirst!: (ok: boolean) => void;
    const decideSpy = vi.spyOn(actionsMod, "decide").mockImplementation(
      () =>
        new Promise<boolean>((res) => {
          resolveFirst = res;
        }),
    );
    fireEvent.click(allowButtons[0]!);
    expect(allowButtons[0]!.hasAttribute("disabled")).toBe(true);
    expect(allowButtons[1]!.hasAttribute("disabled")).toBe(false);
    await act(async () => resolveFirst(true));
    expect(allowButtons[0]!.hasAttribute("disabled")).toBe(true);
    fireEvent.click(allowButtons[0]!);
    expect(decideSpy).toHaveBeenCalledTimes(1);

    loadSpy.mockResolvedValueOnce([]);
    act(() => useMesh.setState({ pendingVersion: 2 }));
    await waitFor(() => expect(screen.queryByRole("button", { name: /待处理/ })).toBeNull());

    loadSpy.mockResolvedValueOnce([
      {
        kind: "approval",
        sessionId: "s1",
        id: "new1",
        tool: "bash",
        command: "echo ok",
        reason: null,
        ts: Date.now(),
      },
    ]);
    act(() => useMesh.setState({ pendingVersion: 3 }));
    const btn2 = await screen.findByRole("button", { name: /待处理/ });
    expect(btn2.getAttribute("aria-expanded")).toBe("false");
  });
});

describe("Sidebar、SessionList、SessionGroupCard、搜索与 PinnedList", () => {
  it("归档会话仅自动展开一次、子会话激活展开并高亮父行，且设置按钮暴露 aria-current", async () => {
    useMesh.setState({
      mode: "settings",
      activeId: "arch1",
      sessions: [testSession({ id: "arch1", title: "归档项", archived: true, updated_at: 2_000 })],
    });
    const first = render(<Sidebar narrow={false} onCollapse={() => {}} />);
    expect(screen.getByRole("button", { name: "设置" }).getAttribute("aria-current")).toBe("page");

    act(() => useMesh.setState({ mode: "chat", activeId: "arch1" }));
    const toggle = screen.getByRole("button", { name: /已归档/ });
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    first.unmount();

    // 归档子会话激活时展开已归档区并呈现父会话
    const parent = testSession({ id: "p1", title: "归档父会话", archived: true });
    const child = testSession({ id: "c1", title: "归档子会话", parent_id: "p1", archived: true });
    useMesh.setState({ mode: "chat", activeId: "c1", sessions: [parent, child] });
    render(<Sidebar narrow={false} onCollapse={() => {}} />);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /已归档/ }).getAttribute("aria-expanded")).toBe(
        "true",
      );
    });
    expect(screen.getByText("归档父会话")).toBeTruthy();
  });

  it("清空搜索不强开已手动折叠分组，断连复位整组归档 armed，大分组离屏活跃会话可折叠不回弹", () => {
    const s1 = testSession({ id: "s1", title: "项一", cwd: "/repo/a", updated_at: 5_000 });
    useMesh.setState({ sessions: [s1], activeId: "s1" });
    const view = render(<SessionList query="" narrow={false} />);
    const groupBtn = screen.getByRole("button", { name: "a" });
    fireEvent.click(groupBtn);
    expect(groupBtn.getAttribute("aria-expanded")).toBe("false");

    view.rerender(<SessionList query="项" narrow={false} />);
    view.rerender(<SessionList query="" narrow={false} />);
    expect(screen.getByRole("button", { name: "a" }).getAttribute("aria-expanded")).toBe("false");

    fireEvent.click(screen.getByTitle(/归档「a」全部 1 个会话/));
    expect(screen.getByRole("button", { name: "归档 1" })).toBeTruthy();
    act(() => useMesh.setState({ connection: { state: "disconnected", reason: null } }));
    act(() => useMesh.setState({ connection: testConnectedState("h1", "主机A") }));
    expect(screen.queryByRole("button", { name: "归档 1" })).toBeNull();
    view.unmount();

    // 虚拟化大分组活跃会话离屏时仍可手动折叠不回弹
    const many = Array.from({ length: 45 }, (_, i) =>
      testSession({ id: `v${i}`, title: `会话${i}`, cwd: "/repo/big", updated_at: 10_000 - i }),
    );
    useMesh.setState({ sessions: many, activeId: "v44" });
    const scrollRef = { current: document.createElement("div") };
    render(<SessionList query="" narrow={false} scrollRef={scrollRef} />);
    const bigBtn = screen.getByRole("button", { name: "big" });
    expect(bigBtn.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(bigBtn);
    expect(bigBtn.getAttribute("aria-expanded")).toBe("false");
  });

  it("归档确认框打开期锁住旁路归档，剔除远端已归档会话，epoch 变更提示用户", async () => {
    const s1 = testSession({ id: "a1", title: "活跃一", cwd: "/repo/a", status: "running" });
    const s2 = testSession({ id: "a2", title: "活跃二", cwd: "/repo/a", status: "running" });
    useMesh.setState({ sessions: [s1, s2], activeId: "a1" });
    vi.spyOn(workspaceMod, "listBgTasks").mockResolvedValue([]);
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);

    render(<SessionList query="" narrow={false} />);
    fireEvent.click(screen.getByTitle(/归档「a」全部 2 个会话/));
    fireEvent.click(screen.getByRole("button", { name: "归档 2" }));
    const confirmBtn = await screen.findByRole("button", { name: "确认停止并归档" });

    for (const btn of screen.getAllByTitle("归档")) {
      expect(btn.hasAttribute("disabled")).toBe(true);
    }

    act(() => useMesh.setState({ sessions: [{ ...s1, archived: true }, s2] }));
    fireEvent.click(confirmBtn);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledTimes(1));
    expect(archiveSpy).toHaveBeenCalledWith("a2", true);
    expect(archiveSpy).not.toHaveBeenCalledWith("a1", true);

    useMesh.setState({ sessions: [s1], activeId: "a1", toasts: [] });
    fireEvent.click(screen.getByTitle(/归档「a」全部 1 个会话/));
    fireEvent.click(screen.getByRole("button", { name: "归档 1" }));
    const confirmBtn2 = await screen.findByRole("button", { name: "确认停止并归档" });
    vi.spyOn(connectionMod, "isHubEpoch").mockReturnValueOnce(false);
    fireEvent.click(confirmBtn2);
    expect(useMesh.getState().toasts.some((t) => t.text.includes("归档确认已失效"))).toBe(true);
  });

  it("SessionGroupCard 无嵌套 button 且支持待审备注行虚拟化、PinnedList 放行键盘点击、全文搜索透出错误", async () => {
    const s = testSession({
      id: "w0",
      title: "待审",
      cwd: "/repo/a",
      status: "waiting_approval",
      pending_summary: "需要审批",
    });
    const scrollRef = { current: document.createElement("div") };
    const { container } = render(
      <SessionGroupCard
        group={{
          key: "/repo/a",
          name: "a",
          dir: "/repo/a",
          sessions: Array.from({ length: 45 }, (_, i) => ({ ...s, id: `w${i}` })),
        }}
        closed={false}
        expanded
        narrow={false}
        online
        checkingArchive={false}
        armed={false}
        activeId={null}
        waitingCollabParents={new Set()}
        busyCollabParents={new Set()}
        scrollRef={scrollRef}
        onToggleClosed={() => {}}
        onToggleExpanded={() => {}}
        onTriggerArchive={() => {}}
        renderRow={(x) => <div key={x.id}>{x.id}</div>}
      />,
    );
    expect(screen.getByRole("button", { name: "a" }).querySelector("button")).toBeNull();
    expect(container.textContent).toContain("w0");

    // PinnedList 拖拽后豁免键盘 detail=0 激活
    const onSelect = vi.fn();
    render(
      <PinnedList
        items={[
          testSession({ id: "p1", title: "一", pinned_at: 2 }),
          testSession({ id: "p2", title: "二", pinned_at: 1 }),
        ]}
        enabled
        onReorder={() => {}}
        renderItem={(item) => (
          <button type="button" onClick={onSelect}>
            {item.title}
          </button>
        )}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "一" }), { detail: 0 });
    expect(onSelect).toHaveBeenCalledTimes(1);

    // useSessionContentSearch 透出非连接错误而非伪装空结果
    vi.useFakeTimers();
    const reportSpy = vi.spyOn(errorsMod, "reportError").mockImplementation(() => {});
    vi.spyOn(sessionOpsMod, "searchSessionsFullText").mockRejectedValue({
      code: "unknown",
      detail: "storage denied",
    });
    renderHook(() => useSessionContentSearch("abc", true));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(reportSpy).toHaveBeenCalledTimes(1);
  });

  it("SessionList 搜索首帧无空态闪烁、放行单字 CJK 检索并显示上限提示", async () => {
    vi.useFakeTimers();
    const s1 = testSession({ id: "cjk-1", title: "普通会话" });
    useMesh.setState({ sessions: [s1], activeId: s1.id });
    const searchSpy = vi
      .spyOn(sessionOpsMod, "searchSessionsFullText")
      .mockImplementation(async () =>
        Array.from({ length: 16 }, (_, i) => ({
          session_id: i === 0 ? "cjk-1" : `hit-${i}`,
          title: i === 0 ? "普通会话" : `无关标题${i}`,
          cwd: null,
          archived: false,
          snippet: `命中 ${i}`,
          updated_at: 1000 - i,
        })),
      );
    useMesh.setState({
      sessions: [
        s1,
        ...Array.from({ length: 15 }, (_, i) =>
          testSession({ id: `hit-${i + 1}`, title: `无关标题${i + 1}` }),
        ),
      ],
    });

    const view = render(<SessionList query="" narrow={false} />);
    // 输入单个中文字符首帧即显示「正在检索对话内容…」，不得闪现「没有匹配的会话」。
    view.rerender(<SessionList query="龙" narrow={false} />);
    expect(screen.queryByText("没有匹配的会话")).toBeNull();
    expect(screen.getByText("正在检索对话内容…")).toBeTruthy();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(searchSpy).toHaveBeenCalledWith("龙", true, 16);
    expect(screen.getByText("仅显示前 16 条对话命中，请输入更精确的关键词")).toBeTruthy();

    // 查询变为无结果新词时同样首帧无空态闪烁，落定后再展示空态。
    searchSpy.mockResolvedValueOnce([]);
    view.rerender(<SessionList query="凤" narrow={false} />);
    expect(screen.queryByText("没有匹配的会话")).toBeNull();
    expect(screen.getByText("正在检索对话内容…")).toBeTruthy();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(screen.getByText("没有匹配的会话")).toBeTruthy();
  });

  it("Sidebar 归档抽屉在 reconnectGrace 期间与主列表一致禁用变更操作", () => {
    const active = testSession({ id: "act-1", title: "活跃会话" });
    const arch = testSession({ id: "arch-1", title: "归档会话", archived: true });
    useMesh.setState({
      sessions: [active, arch],
      activeId: active.id,
      connection: { state: "reconnecting", attempt: 1 },
      reconnectGrace: { via: "lan", meta: "局域网 · 4ms" },
    });
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    render(<Sidebar narrow={false} onCollapse={() => {}} />);

    fireEvent.click(screen.getByRole("button", { name: /已归档/ }));
    const restoreBtn = screen.getByTitle("恢复") as HTMLButtonElement;
    expect(restoreBtn.disabled).toBe(true);
    fireEvent.click(restoreBtn);
    expect(archiveSpy).not.toHaveBeenCalled();

    // 恢复 connected 后立即可还原。
    act(() => {
      useMesh.setState({
        connection: testConnectedState("hub-a", "Hub A"),
        reconnectGrace: null,
      });
    });
    expect(restoreBtn.disabled).toBe(false);
  });

  it("useSessionContentSearch 过滤零宽/组合音标、按参数区分 settled，并在同 Hub seqRolledBack 后重发不卡死", async () => {
    vi.useFakeTimers();
    expect(isSearchableContentQuery("\u200b\u200b")).toBe(false);
    expect(isSearchableContentQuery("e\u0301")).toBe(false);
    expect(isSearchableContentQuery("e\u0301\u0302")).toBe(false);
    expect(isSearchableContentQuery(" a ")).toBe(false);
    expect(isSearchableContentQuery("ab")).toBe(true);
    expect(isSearchableContentQuery(" \u200b龙\u200b ")).toBe(true);
    expect(isSearchableContentQuery("か\u3099")).toBe(true);
    // 与后端 search_tokens.rs 精确对齐：放行印地/泰短词、is_emoji 范围 Emoji、中点/长音/半角浊音与 ß/ẞ；拦截 VS/IVS、⭐ 与康熙部首。
    const allowed = [
      ...["का", "कि", "है", "ดี", "นี้"],
      ...["🚀", "❤", "❤️", "☀", "☀️", "・", "ー", "ｰ", "ﾞ", "ﾟ", "ß", "ẞ"],
    ];
    for (const word of allowed) {
      expect(isSearchableContentQuery(word), word).toBe(true);
    }
    for (const blocked of ["a\uFE0F", "1\uFE0F", "⭐", "⺀", "\u{E0100}\u{E0101}"]) {
      expect(isSearchableContentQuery(blocked), blocked).toBe(false);
    }

    let resolveFirst!: (
      hits: {
        session_id: string;
        title: string;
        cwd: null;
        archived: boolean;
        snippet: string;
        updated_at: number;
      }[],
    ) => void;
    const searchSpy = vi
      .spyOn(sessionOpsMod, "searchSessionsFullText")
      .mockImplementationOnce(() => new Promise((r) => (resolveFirst = r)))
      .mockResolvedValueOnce([
        {
          session_id: "s-fresh",
          title: "新库",
          cwd: null,
          archived: false,
          snippet: "新命中",
          updated_at: 2,
        },
      ])
      .mockResolvedValueOnce([
        {
          session_id: "s-lim",
          title: "限额",
          cwd: null,
          archived: false,
          snippet: "限额命中",
          updated_at: 3,
        },
      ]);

    const { result, rerender } = renderHook(
      (p: { q: string; inc: boolean; lim: number }) =>
        useSessionContentSearch(p.q, true, p.inc, p.lim),
      { initialProps: { q: "alpha", inc: true, lim: 1 } },
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(searchSpy).toHaveBeenCalledTimes(1);
    expect(result.current.loading).toBe(true);

    // 模拟同 Hub seqRolledBack 递增 hubEpoch：旧响应被丢弃并自动按新代际重发，绝不卡死 loading。
    act(() => {
      rpcMod.bumpHubEpoch();
    });
    expect(result.current.loading).toBe(true);
    await act(async () => {
      resolveFirst([
        {
          session_id: "s-old",
          title: "旧库",
          cwd: null,
          archived: false,
          snippet: "旧命中",
          updated_at: 1,
        },
      ]);
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(searchSpy).toHaveBeenCalledTimes(2);
    expect(result.current.loading).toBe(false);
    expect(result.current.hits.map((h) => h.session_id)).toEqual(["s-fresh"]);
    expect(result.current.truncated).toBe(true);

    // 切换 includeArchived / limit 时立即失效旧结果并重算 truncated。
    rerender({ q: "alpha", inc: false, lim: 10 });
    expect(result.current.loading).toBe(true);
    expect(result.current.hits).toHaveLength(0);
    expect(result.current.truncated).toBe(false);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(searchSpy).toHaveBeenCalledWith("alpha", false, 10);
    expect(result.current.loading).toBe(false);
    expect(result.current.hits.map((h) => h.session_id)).toEqual(["s-lim"]);
    expect(result.current.truncated).toBe(false);
  });
});

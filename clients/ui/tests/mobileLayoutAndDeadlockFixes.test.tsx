// 窄屏死锁、软键盘底栏裁切、StrictMode 输入舱自增高、@ 弹层顶栏净空、孤儿子会话返回与平板旋屏回归测试。

import { StrictMode } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import {
  bumpWebSyncGen,
  clearWebTargetSyncState,
  getWebSyncGen,
  syncWebTabs,
  togglePanel,
} from "../src/state/ui";
import { AppShell } from "../src/views/AppShell";
import { TopBar } from "../src/views/chat/TopBar";
import { Composer } from "../src/views/composer/Composer";
import { FileMentionPopover } from "../src/views/composer/FileMentionPopover";
import { Workspace } from "../src/views/workspace/Workspace";
import { testCaps, testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";
import { stubMatchMedia, testWebTarget } from "./fixtures/stubs";

function readSrcCss(relPath: string): string {
  return readFileSync(resolve(process.cwd(), "src", relPath), "utf8");
}

beforeEach(() => {
  window.localStorage.clear();
  stubMatchMedia(false);
  vi.spyOn(connection, "capabilities").mockReturnValue(testCaps());
  vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
  usePrefs.setState({
    sideCollapsed: false,
    panelExpanded: false,
    panelMaximized: false,
    sendKey: "enter",
  });
  resetMeshState({
    hubId: "hub-w1-08",
    connection: testConnectedState("hub-w1-08", "Hub W1-08", { latestSeq: 1, latencyMs: 1 }),
    providers: PROVIDERS,
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("BUG-588：窄屏活跃会话归零防白屏死锁", () => {
  it("AppShell 在 narrowView=panel 且 activeId 归零时立即降级为 list 并同步复位 store", async () => {
    stubMatchMedia(true);
    const s1 = testSession({ id: "s1", title: "会话一" });
    useMesh.setState({
      sessions: [s1],
      activeId: "s1",
      narrowView: "panel",
      panels: { s1: { open: true, tab: "files", tabs: [] } },
    });

    const view = render(<AppShell />);
    const app = view.container.firstElementChild as HTMLElement;
    expect(app.getAttribute("data-narrow")).toBe("true");
    expect(app.getAttribute("data-view")).toBe("panel");

    // 活跃会话被删除/归零后，不得将 .side/.main 全设 inert 锁死在空面板。
    act(() => {
      useMesh.setState({ activeId: null, sessions: [] });
    });

    expect(app.getAttribute("data-view")).toBe("list");
    const side = view.container.querySelector("aside:first-of-type") as HTMLElement;
    const panel = view.container.querySelector("[data-workspace-panel]") as HTMLElement;
    expect(side.hasAttribute("inert")).toBe(false);
    expect(panel.hasAttribute("inert")).toBe(true);
    await waitFor(() => expect(useMesh.getState().narrowView).toBe("list"));
  });

  it("独立渲染 Workspace 在窄屏空会话面板态下自动将 narrowView 复位为 list", async () => {
    useMesh.setState({
      sessions: [],
      activeId: null,
      narrowView: "panel",
    });

    const view = render(<Workspace narrow />);
    expect(view.container.firstChild).toBeNull();
    await waitFor(() => expect(useMesh.getState().narrowView).toBe("list"));
  });
});

describe("BUG-931：StrictMode 下输入舱自适应高度不死锁", () => {
  it("StrictMode 双次挂载取消首帧 rAF 后，清空引用且多行输入持续更新 --ta-h", () => {
    let nextRafId = 1;
    const rafMap = new Map<number, FrameRequestCallback>();
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      const id = nextRafId++;
      rafMap.set(id, cb);
      return id;
    });
    vi.stubGlobal("cancelAnimationFrame", (id: number) => {
      rafMap.delete(id);
    });
    const flushRaf = () => {
      act(() => {
        const entries = [...rafMap.entries()];
        rafMap.clear();
        for (const [, cb] of entries) cb(16);
      });
    };

    const s1 = testSession({ id: "s-strict", title: "StrictMode 测试" });
    useMesh.setState({
      sessions: [s1],
      activeId: s1.id,
      drafts: { [s1.id]: { text: "初始第一行\n初始第二行", images: [] } },
    });

    render(
      <StrictMode>
        <Composer session={s1} />
      </StrictMode>,
    );

    const textarea = screen.getByRole<HTMLTextAreaElement>("textbox");
    let mockScrollH = 74;
    Object.defineProperty(textarea, "clientHeight", { configurable: true, get: () => 37 });
    Object.defineProperty(textarea, "scrollHeight", { configurable: true, get: () => mockScrollH });

    // StrictMode 取消首帧 rAF 后，重挂载应重新调度并完成初始多行测量。
    flushRaf();
    expect(textarea.style.getPropertyValue("--ta-h")).toBe("74px");

    // 继续输入更多行，scheduleResize 绝不早退死锁。
    mockScrollH = 112;
    fireEvent.change(textarea, {
      target: { value: "初始第一行\n初始第二行\n第三行\n第四行" },
    });
    flushRaf();
    expect(textarea.style.getPropertyValue("--ta-h")).toBe("112px");
  });
});

describe("BUG-932：FileMentionPopover 扣除顶栏净空且抬升层叠避免被 TopBar 压盖", () => {
  it("按 TopBar 与搜索栏底边动态钳位 --mention-max-h，并在父容器变高时重算", () => {
    let roCb: ResizeObserverCallback | null = null;
    vi.stubGlobal(
      "ResizeObserver",
      class {
        constructor(cb: ResizeObserverCallback) {
          roCb = cb;
        }
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    );

    let boxTop = 200;
    const view = render(
      <section>
        <header data-testid="topbar" />
        <div role="search" data-testid="searchbar" />
        <div data-testid="box">
          <FileMentionPopover
            query="src"
            matches={[{ path: "src/app.ts", line: null, preview: null }]}
            loading={false}
            activeIndex={0}
            onHoverIndex={() => undefined}
            onSelect={() => undefined}
          />
        </div>
      </section>,
    );

    const topbar = view.getByTestId("topbar");
    const searchbar = view.getByTestId("searchbar");
    const box = view.getByTestId("box");
    const popover = view.getByRole("listbox", { name: "提及工作区文件" });

    vi.spyOn(topbar, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 375, 52));
    vi.spyOn(searchbar, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 0, 0));
    vi.spyOn(box, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, boxTop, 375, 160),
    );

    // 仅存在 TopBar(bottom=52)：200 - 52 - 12 = 136px
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    expect(popover.style.getPropertyValue("--mention-max-h")).toBe("136px");

    // 叠加搜索栏(bottom=88)：200 - 88 - 12 = 100px
    vi.spyOn(searchbar, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 52, 375, 36));
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    expect(popover.style.getPropertyValue("--mention-max-h")).toBe("100px");

    // 多行输入导致输入框上沿抬高(boxTop=172)，ResizeObserver 立即收窄至 172 - 88 - 12 = 72px
    boxTop = 172;
    act(() => {
      roCb?.([], {} as ResizeObserver);
    });
    expect(popover.style.getPropertyValue("--mention-max-h")).toBe("72px");

    // ChatView.module.css 抬升 .dock 层叠上下文至 --z-side（高于 TopBar --z-top 且低于 Dialog --z-modal）
    const chatCss = readSrcCss("views/chat/ChatView.module.css");
    expect(chatCss).toMatch(
      /\.dock:has\(\[data-file-mention="true"\]\)\s*\{[^}]*z-index:\s*var\(--z-side\)/s,
    );
  });
});

describe("BUG-935：孤儿子会话点击顶栏返回安全回退列表", () => {
  it("父会话已删除时，窄屏返回退回 list 且宽屏不展示失效的返回主会话按钮", () => {
    const orphan = testSession({
      id: "child-orphan",
      parent_id: "missing-parent",
      title: "孤儿子会话",
    });
    useMesh.setState({
      sessions: [orphan],
      activeId: orphan.id,
      narrowView: "chat",
    });

    const narrowView = render(
      <TopBar session={orphan} narrow collapsed={false} onExpand={() => undefined} />,
    );
    const backBtn = screen.getByRole("button", { name: "返回" });
    fireEvent.click(backBtn);
    expect(useMesh.getState().narrowView).toBe("list");
    expect(useMesh.getState().activeId).toBe(orphan.id);
    narrowView.unmount();

    render(<TopBar session={orphan} narrow={false} collapsed={false} onExpand={() => undefined} />);
    expect(screen.queryByRole("button", { name: "返回主会话" })).toBeNull();
  });

  it("父会话仍存在时，窄屏与宽屏返回按钮均可跳回父会话", () => {
    const parent = testSession({ id: "parent-live", title: "存活主会话" });
    const child = testSession({ id: "child-live", parent_id: parent.id, title: "子会话" });
    useMesh.setState({
      sessions: [parent, child],
      activeId: child.id,
      narrowView: "chat",
    });

    const narrowView = render(
      <TopBar session={child} narrow collapsed={false} onExpand={() => undefined} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "返回主会话" }));
    expect(useMesh.getState().activeId).toBe(parent.id);
    narrowView.unmount();

    useMesh.setState({ activeId: child.id });
    render(<TopBar session={child} narrow={false} collapsed={false} onExpand={() => undefined} />);
    fireEvent.click(screen.getByRole("button", { name: "返回主会话" }));
    expect(useMesh.getState().activeId).toBe(parent.id);
  });
});

describe("BUG-936 与 BUG-979：旋屏防复活与跨 Hub 网页同步代际单调递增", () => {
  it("BUG-936：竖屏开工作区 -> 横屏收起 -> 旋回竖屏时工作区保持关闭且主对话不被 inert 锁死", () => {
    const s1 = testSession({ id: "s-tablet", title: "平板会话" });
    useMesh.setState({ sessions: [s1], activeId: s1.id, narrowView: "chat" });

    // 1) 竖屏打开工作区
    togglePanel(s1.id, true);
    expect(useMesh.getState().panels[s1.id]?.open).toBe(true);
    expect(useMesh.getState().narrowView).toBe("panel");

    // 2) 旋转到横屏后手动收起工作区：同步清理 narrowView === "panel" -> "chat"
    togglePanel(s1.id, false);
    expect(useMesh.getState().panels[s1.id]?.open).toBe(false);
    expect(useMesh.getState().narrowView).toBe("chat");

    // 3) 旋回竖屏渲染 AppShell：主对话可见且工作区保持收起
    stubMatchMedia(true);
    const view = render(<AppShell />);
    const app = view.container.firstElementChild as HTMLElement;
    const main = view.container.querySelector("main") as HTMLElement;
    const panel = view.container.querySelector("[data-workspace-panel]") as HTMLElement;
    expect(app.getAttribute("data-view")).toBe("chat");
    expect(main.hasAttribute("inert")).toBe(false);
    expect(panel.hasAttribute("inert")).toBe(true);
  });

  it("BUG-979：clearWebTargetSyncState 推进单调基线不归零，旧 Hub 迟到回包无法串写新 Hub panels", () => {
    const tOld = testWebTarget("t-old", "旧 Hub 页面", "https://old.example.test");
    const tNew = testWebTarget("t-new", "新 Hub 页面", "https://new.example.test");

    const oldHubGen = getWebSyncGen("s1");
    expect(oldHubGen).toBeGreaterThan(0);
    const bumpedGen = bumpWebSyncGen("s1");
    expect(bumpedGen).toBe(oldHubGen + 1);

    // 切换 Hub：清空面板与同步状态，但代际基线单调递增永不归零。
    clearWebTargetSyncState();
    useMesh.setState({ hubId: "hub-b", panels: {} });

    const newHubGen = getWebSyncGen("s1");
    expect(newHubGen).toBeGreaterThan(bumpedGen);

    // 旧 Hub 的 0、oldHubGen、bumpedGen 迟到回包均被拦截。
    syncWebTabs("s1", 9222, [tOld], tOld.id, 0);
    syncWebTabs("s1", 9222, [tOld], tOld.id, oldHubGen);
    syncWebTabs("s1", 9222, [tOld], tOld.id, bumpedGen);
    expect(useMesh.getState().panels.s1).toBeUndefined();

    // 新 Hub 使用当前代际正常写入。
    syncWebTabs("s1", 9222, [tNew], tNew.id, newHubGen);
    expect(useMesh.getState().panels.s1?.tabs.map((t) => t.cdpTarget?.id)).toEqual(["t-new"]);
  });
});

describe("BUG-930 / BUG-933 / BUG-937：短视口软键盘底栏、回底胶囊与停靠决策卡样式契约", () => {
  it("ChatView.module.css 对短视口提供 .dock 上限、输入舱不裁切保护及 .jump 顶栏安全净空", () => {
    const css = readSrcCss("views/chat/ChatView.module.css");
    expect(css).toContain("max-height: calc(100% - 52px);");
    expect(css).toContain("@media (max-height: 560px)");
    expect(css).toContain("max-height: calc(100% - 48px);");
    expect(css).toContain("overflow-y: auto;");
    expect(css).toContain(".dockIn > [data-decision-dock]");
    expect(css).toContain(".dockIn > [data-empty]");
    expect(css).toContain("@media (max-height: 300px)");
  });

  it("DecisionCards.module.css 与 QuestionStepper.module.css 在 max-height: 520px 下提供紧凑操作栏（审批卡避免吸底遮盖命令）", () => {
    const decisionCss = readSrcCss("components/DecisionCards.module.css");
    expect(decisionCss).toContain("@media (max-height: 520px)");
    expect(decisionCss).toContain("max-height: min(48dvh, 230px);");
    expect(decisionCss).toContain(".docked .actionsDocked");
    expect(decisionCss).toContain("flex-direction: row;");
    expect(decisionCss).toContain("position: static;");

    const stepperCss = readSrcCss("components/QuestionStepper.module.css");
    expect(stepperCss).toContain("@media (max-height: 520px)");
    expect(stepperCss).toContain("[data-docked] .footer");
    expect(stepperCss).toContain("position: sticky;");
    expect(stepperCss).toContain("@media (pointer: coarse) and (max-height: 520px)");
  });
});

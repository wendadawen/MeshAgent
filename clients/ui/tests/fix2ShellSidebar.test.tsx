// AppShell、ConnBanner、UpdateBanner 与 useUpdateAction 回归单测（V50 第二轮并行修复）。

import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { Session } from "../src/protocol";
import * as actionsMod from "../src/state/actions";
import { dispatchBack } from "../src/state/back";
import * as connectionMod from "../src/state/connection";
import * as hubActionsMod from "../src/state/hubActions";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { resetMruSessions } from "../src/state/triage";
import { useUpdater } from "../src/state/updater";
import { AppShell } from "../src/views/AppShell";
import { ConnBanner } from "../src/views/ConnBanner";
import { UpdateBanner } from "../src/views/UpdateBanner";
import { useUpdateAction } from "../src/views/useUpdateAction";
import { testCaps, testConnectedState, testHub } from "./fixtures/bridge";

const uiRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

const testSession = (patch: Partial<Session> & { id: string }): Session =>
  makeSession({
    title: "测试会话",
    provider: "codex",
    model: "gpt-5",
    ...patch,
  });

function mockMatchMedia(narrow: boolean) {
  window.matchMedia = vi.fn().mockImplementation((query: string) => ({
    matches: query.includes("max-width") ? narrow : false,
    media: query,
    onchange: null,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    addListener: vi.fn(),
    removeListener: vi.fn(),
    dispatchEvent: vi.fn(),
  }));
}

beforeEach(() => {
  mockMatchMedia(false);
  resetMruSessions();
  vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
  usePrefs.setState({
    sideCollapsed: false,
    sideWidth: 268,
    panelWidth: 420,
    panelExpanded: false,
    panelMaximized: false,
  });
  useMesh.setState({
    hubId: "h1",
    hubName: "主控主机",
    hubs: [testHub("h1", "主控主机", { networkMode: "auto" })],
    connection: testConnectedState("h1", "主控主机"),
    sessions: [
      testSession({ id: "s1", title: "会话一", updated_at: 5_000 }),
      testSession({ id: "s2", title: "会话二", unread: true, updated_at: 4_000 }),
    ],
    activeId: "s1",
    mode: "chat",
    narrowView: "chat",
    dialog: null,
    lightbox: null,
    panels: { s1: { open: true, tab: "files", tabs: [] } },
    toasts: [],
  });
  useUpdater.setState({
    supported: true,
    state: { status: "idle", current: "0.8.50" },
    config: { mode: "auto", customUrl: "", autoCheck: false },
    dismissedVersion: null,
    checking: false,
    installing: false,
    actionPhase: null,
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("AppShell 快捷键守卫、焦点管理与窄屏返回", () => {
  it("V50-034 / S2-102: 存在 [data-mesh-popover] 时阻断全部全局快捷键，且 Mod+B 跳过输入框", () => {
    const newChatSpy = vi.spyOn(actionsMod, "openNewChat").mockImplementation(() => {});
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    render(<AppShell />);
    act(() => useMesh.setState({ activeId: "s1" }));

    const pop = document.createElement("div");
    pop.setAttribute("data-mesh-popover", "");
    document.body.appendChild(pop);
    try {
      fireEvent.keyDown(window, { key: "b", metaKey: true });
      fireEvent.keyDown(window, { key: "k", metaKey: true });
      fireEvent.keyDown(window, { key: "n", metaKey: true });
      fireEvent.keyDown(window, { key: "j", metaKey: true, shiftKey: true });
      fireEvent.keyDown(window, { key: "e", code: "KeyE", metaKey: true, altKey: true });
      fireEvent.keyDown(window, { key: "Tab", ctrlKey: true });
      fireEvent.keyDown(window, { key: ",", metaKey: true });
      expect(usePrefs.getState().sideCollapsed).toBe(false);
      expect(screen.queryByRole("dialog", { name: "快速切换会话" })).toBeNull();
      expect(usePrefs.getState().panelMaximized).toBe(false);
      expect(useMesh.getState().mode).toBe("chat");
      expect(newChatSpy).not.toHaveBeenCalled();
      expect(selectSpy).not.toHaveBeenCalled();
    } finally {
      pop.remove();
    }

    const input = document.createElement("input");
    document.body.appendChild(input);
    try {
      fireEvent.keyDown(input, { key: "b", metaKey: true });
      expect(usePrefs.getState().sideCollapsed).toBe(false);
    } finally {
      input.remove();
    }
  });

  it("V50-662 / V50-039 / V50-668 / S2-102: 放行 AltGr+E、设置页禁最大化、忽略 repeat、Mod+, 打开设置", () => {
    vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ platform: "windows" }));
    render(<AppShell />);

    // Windows AltGr+E (ctrlKey + altKey) 不得最大化工作区或 preventDefault。
    const ev = new KeyboardEvent("keydown", {
      key: "e",
      code: "KeyE",
      ctrlKey: true,
      altKey: true,
      cancelable: true,
    });
    window.dispatchEvent(ev);
    expect(ev.defaultPrevented).toBe(false);
    expect(usePrefs.getState().panelMaximized).toBe(false);

    // e.repeat 长按不得触发快捷键。
    fireEvent.keyDown(window, { key: "b", ctrlKey: true, repeat: true });
    expect(usePrefs.getState().sideCollapsed).toBe(false);
    fireEvent.keyDown(window, { key: "k", ctrlKey: true, repeat: true });
    expect(screen.queryByRole("dialog", { name: "快速切换会话" })).toBeNull();

    // Mod+, 打开设置页。
    fireEvent.keyDown(window, { key: ",", ctrlKey: true });
    expect(useMesh.getState().mode).toBe("settings");

    // 设置页中即使在 macOS 按 Mod+Alt+E 也不得最大化后台工作区。
    vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
    fireEvent.keyDown(window, { key: "e", code: "KeyE", metaKey: true, altKey: true });
    expect(usePrefs.getState().panelMaximized).toBe(false);
  });

  it("V50-037: 切换 Hub 时自动关闭 QuickSwitcher", () => {
    render(<AppShell />);
    fireEvent.keyDown(window, { key: "k", metaKey: true });
    expect(screen.getByRole("dialog", { name: "快速切换会话" })).toBeTruthy();

    act(() => useMesh.setState({ hubId: "h2" }));
    expect(screen.queryByRole("dialog", { name: "快速切换会话" })).toBeNull();
  });

  it("V50-038: 窄屏设置页处于 narrowView=panel 时按返回直接退出设置", () => {
    mockMatchMedia(true);
    useMesh.setState({ mode: "settings", narrowView: "panel" });
    render(<AppShell />);

    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(useMesh.getState().mode).toBe("chat");
    expect(useMesh.getState().narrowView).toBe("list");
  });

  it("V50-036: 折叠侧栏与最大化工作区时将焦点移出 inert 子树，展开后归还至侧栏", () => {
    const { container } = render(<AppShell />);
    const side = container.querySelector("aside")!;
    const main = container.querySelector("main")!;
    const panel = container.querySelector('[data-workspace-panel="true"]')!;

    const collapseBtn = side.querySelector<HTMLButtonElement>('button[title="收起侧栏"]')!;
    collapseBtn.focus();
    expect(side.contains(document.activeElement)).toBe(true);

    fireEvent.click(collapseBtn);
    expect(side.hasAttribute("inert")).toBe(true);
    expect(side.contains(document.activeElement)).toBe(false);
    expect(main.contains(document.activeElement)).toBe(true);

    const expandBtn = main.querySelector<HTMLButtonElement>(
      'button[title*="展开侧栏"], button[aria-label*="展开侧栏"]',
    );
    if (expandBtn) {
      expandBtn.focus();
      fireEvent.click(expandBtn);
      expect(side.contains(document.activeElement)).toBe(true);
    }

    main.focus();
    fireEvent.keyDown(window, { key: "e", code: "KeyE", metaKey: true, altKey: true });
    expect(main.hasAttribute("inert")).toBe(true);
    expect(main.contains(document.activeElement)).toBe(false);
    expect(panel.contains(document.activeElement)).toBe(true);
  });

  it("V50-903: AppShell 复用 state/prefs 导出的 PANEL_WIDTH_MAX = 1600 单一真源", () => {
    const prefsSrc = readFileSync(resolve(uiRoot, "src/state/prefs.ts"), "utf8");
    const src = readFileSync(resolve(uiRoot, "src/views/AppShell.tsx"), "utf8");
    expect(prefsSrc).toContain("export const PANEL_WIDTH_MAX = 1600;");
    expect(src).toContain('import { PANEL_WIDTH_MAX, SIZE, usePrefs } from "../state/prefs";');
    expect(src).toContain("Math.min(\n        PANEL_WIDTH_MAX,");
  });
});

describe("UpdateBanner、useUpdateAction 与 ConnBanner", () => {
  it("V50-406 / V50-427: 错误态 checking=true 时禁用重试确认条与稍后按钮", () => {
    useMesh.setState({
      sessions: [testSession({ id: "s1", status: "running", updated_at: 5_000 })],
    });
    useUpdater.setState({
      state: { status: "error", current: "0.8.50", message: "下载安装包失败" },
      actionPhase: "download",
      checking: false,
      installing: false,
    });
    render(<UpdateBanner />);

    expect(screen.getByRole("button", { name: "稍后" }).hasAttribute("disabled")).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "重试更新" }));
    expect(screen.getByRole("button", { name: "确认重启更新" })).toBeTruthy();

    act(() => useUpdater.setState({ checking: true }));
    expect(screen.getByRole("button", { name: "确认重启更新" }).hasAttribute("disabled")).toBe(
      true,
    );
    expect(screen.getByRole("button", { name: "取消" }).hasAttribute("disabled")).toBe(true);
  });

  it("V50-427: 错误态非确认态下 checking=true 时禁用稍后按钮", () => {
    useUpdater.setState({
      state: { status: "error", current: "0.8.50", message: "timeout" },
      actionPhase: "check",
      checking: true,
    });
    render(<UpdateBanner />);
    expect(screen.getByRole("button", { name: "稍后" }).hasAttribute("disabled")).toBe(true);
  });

  it("V50-011: formatUpdateError 不重复拼接同类失败前缀", () => {
    useUpdater.setState({
      state: { status: "error", current: "0.8.50", message: "检查更新失败" },
      actionPhase: "check",
    });
    const r1 = renderHook(() => useUpdateAction());
    expect(r1.result.current.errorMessage).toBe("检查更新失败");

    act(() =>
      useUpdater.setState({
        state: { status: "error", current: "0.8.50", message: "下载安装更新失败：磁盘已满" },
        actionPhase: "download",
      }),
    );
    expect(r1.result.current.errorMessage).toBe("下载安装更新失败：磁盘已满");
  });

  it("V50-625: Banner.module.css 具备窄屏图标对齐与更新说明滚动渐隐", () => {
    const css = readFileSync(resolve(uiRoot, "src/views/Banner.module.css"), "utf8");
    expect(css).toContain(".msg > svg");
    expect(css).toContain(".acts");
    expect(css).toContain(".notesWrap::after");
  });

  it("V50-428: 显式断连且 networkMode=auto 时渲染重新连接按钮并触发 switchHub", () => {
    const switchSpy = vi.spyOn(hubActionsMod, "switchHub").mockResolvedValue(undefined);
    useMesh.setState({
      hubId: "h1",
      hubName: "办公机",
      hubs: [testHub("h1", "办公机", { networkMode: "auto" })],
      connection: { state: "disconnected", reason: { code: "disconnected", detail: "offline" } },
    });
    render(<ConnBanner />);
    const btn = screen.getByRole("button", { name: "重新连接" });
    fireEvent.click(btn);
    expect(switchSpy).toHaveBeenCalledWith("h1");
  });
});

// 跨文件阅读位置历史（⌃- / ⌃⇧-、Alt+←/→、鼠标侧键）与「在 VS Code 中打开」精确带行号测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useCodeReader } from "../src/state/codeReader";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import type { FileEntry, Session } from "../src/state/types";
import { openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { FilePreviewHeader } from "../src/views/workspace/FilePreviewHeader";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { FilesEmptyEditor } from "../src/views/workspace/fileReviewHelpers";
import {
  createNavHistory,
  isMacPlatform,
  matchNavShortcut,
  MAX_NAV_HISTORY,
  pushNavLocation,
  stepNavHistory,
} from "../src/views/workspace/useNavHistory";
import { testFile } from "./fixtures/domain";
import { bootMockBridge } from "./fixtures/stubs";

function makeEntry(path: string): FileEntry {
  return { name: path.split("/").pop() ?? path, path, is_dir: false, size: 64 };
}

describe("useNavHistory 纯栈状态机与快捷键匹配", () => {
  it("支持连续去重、分叉截断、50 条容量上限与边界保护", () => {
    let st = createNavHistory();
    st = pushNavLocation(st, { path: "a.ts", line: 10 });
    st = pushNavLocation(st, { path: "a.ts", line: 10 }); // 连续相同去重
    expect(st.entries).toHaveLength(1);

    st = pushNavLocation(st, { path: "b.ts", line: 20 });
    st = pushNavLocation(st, { path: "c.ts" });
    expect(st.index).toBe(2);

    const back1 = stepNavHistory(st, -1);
    expect(back1.target).toEqual({ path: "b.ts", line: 20 });
    // 回退后打开新文件应截断前方分叉 c.ts
    const branched = pushNavLocation(back1.state, { path: "d.ts" });
    expect(branched.entries).toEqual([
      { path: "a.ts", line: 10 },
      { path: "b.ts", line: 20 },
      { path: "d.ts" },
    ]);
    expect(stepNavHistory(branched, 1).target).toBeNull();

    // 超过上限 50 条时丢弃最早条目
    let capped = createNavHistory();
    for (let i = 1; i <= MAX_NAV_HISTORY + 10; i += 1) {
      capped = pushNavLocation(capped, { path: `f${i}.ts` });
    }
    expect(capped.entries).toHaveLength(MAX_NAV_HISTORY);
    expect(capped.entries[0]!.path).toBe("f11.ts");
    expect(capped.entries[MAX_NAV_HISTORY - 1]!.path).toBe(`f${MAX_NAV_HISTORY + 10}.ts`);
  });

  it("按平台精确区分 macOS Ctrl+- / Ctrl+Shift+- 与非 macOS Alt+ArrowLeft / Alt+ArrowRight", () => {
    expect(matchNavShortcut(new KeyboardEvent("keydown", { key: "-", ctrlKey: true }), true)).toBe(
      -1,
    );
    expect(
      matchNavShortcut(
        new KeyboardEvent("keydown", { key: "_", code: "Minus", ctrlKey: true, shiftKey: true }),
        true,
      ),
    ).toBe(1);
    expect(
      matchNavShortcut(new KeyboardEvent("keydown", { key: "ArrowLeft", altKey: true }), true),
    ).toBeNull();

    expect(
      matchNavShortcut(new KeyboardEvent("keydown", { key: "ArrowLeft", altKey: true }), false),
    ).toBe(-1);
    expect(
      matchNavShortcut(new KeyboardEvent("keydown", { key: "ArrowRight", altKey: true }), false),
    ).toBe(1);
    expect(
      matchNavShortcut(new KeyboardEvent("keydown", { key: "-", ctrlKey: true }), false),
    ).toBeNull();
  });

  it("isMacPlatform 严格以 capabilities().platform 为单一真源，不被死属性或 iPadOS 桌面 UA 误导", () => {
    const baseCaps = connection.capabilities();
    const capsSpy = vi.spyOn(connection, "capabilities");
    const origPlatform = document.documentElement.dataset.platform;
    const origNavPlatform = navigator.platform;
    try {
      // 模拟 iPadOS 桌面模式（navigator.platform 为 MacIntel）且根元素挂着遗留 data-platform="macos"
      document.documentElement.dataset.platform = "macos";
      Object.defineProperty(navigator, "platform", { value: "MacIntel", configurable: true });

      capsSpy.mockReturnValue({ ...baseCaps, platform: "macos" });
      expect(isMacPlatform()).toBe(true);

      for (const platform of ["windows", "linux", "ios", "android", "web"] as const) {
        capsSpy.mockReturnValue({ ...baseCaps, platform });
        expect(isMacPlatform()).toBe(false);
      }
    } finally {
      if (origPlatform === undefined) delete document.documentElement.dataset.platform;
      else document.documentElement.dataset.platform = origPlatform;
      Object.defineProperty(navigator, "platform", {
        value: origNavPlatform,
        configurable: true,
      });
      capsSpy.mockRestore();
    }
  });

  it("FilesEmptyEditor 按宿主平台渲染 ⌘P 或 Ctrl+P", () => {
    const baseCaps = connection.capabilities();
    const capsSpy = vi.spyOn(connection, "capabilities");
    try {
      capsSpy.mockReturnValue({ ...baseCaps, platform: "macos" });
      const macView = render(
        <FilesEmptyEditor loading={false} treePinned onToggleTree={vi.fn()} />,
      );
      expect(macView.getByText("⌘P")).toBeTruthy();
      macView.unmount();

      capsSpy.mockReturnValue({ ...baseCaps, platform: "windows" });
      const winView = render(
        <FilesEmptyEditor loading={false} treePinned onToggleTree={vi.fn()} />,
      );
      expect(winView.getByText("Ctrl+P")).toBeTruthy();
      expect(winView.queryByText("⌘P")).toBeNull();
      winView.unmount();
    } finally {
      capsSpy.mockRestore();
    }
  });
});

describe("FilesTab 跨文件阅读历史快捷键、鼠标侧键与 VS Code 精准行号打开", () => {
  let stopBoot: (() => void) | null = null;
  let session: Session;
  let openEditorSpy: ReturnType<
    typeof vi.fn<
      (hubId: string, sessionId: string, filePath?: string, line?: number) => Promise<void>
    >
  >;

  beforeEach(async () => {
    useCodeReader.setState({ scopes: Object.create(null), scopeOrder: [] });
    usePrefs.getState().set({ filesTreePinned: true });
    openEditorSpy = vi
      .fn<(hubId: string, sessionId: string, filePath?: string, line?: number) => Promise<void>>()
      .mockResolvedValue(undefined);
    const boot = await bootMockBridge({
      wrapBridge: (b) => {
        b.openWorkspaceEditor = openEditorSpy;
      },
      mesh: { panels: {}, mode: "chat", toasts: [], fileOpenRequest: null },
    });
    stopBoot = boot.stop;
    session = boot.sessions[0]!;
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("macOS 下支持 Ctrl+- / Ctrl+Shift+- 与鼠标侧键跨文件前后跳转，输入控件聚焦或非激活时不误触，且零多余顶栏按钮", async () => {
    vi.spyOn(connection, "capabilities").mockReturnValue({
      ...connection.capabilities(),
      platform: "macos",
    });
    const rectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(() => ({
        width: 960,
        height: 600,
        top: 0,
        left: 0,
        right: 960,
        bottom: 600,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      }));

    try {
      vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
        path: "",
        entries: [makeEntry("a.ts"), makeEntry("b.ts"), makeEntry("c.ts")],
      });
      vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, path) =>
        testFile(path, `// file ${path}\nexport function fn_${path[0]}() {}\n`),
      );

      const view = render(
        <div data-workspace-panel="true">
          <FilesTab session={session} active />
        </div>,
      );
      const panelEl = view.container.querySelector("[data-workspace-panel]")!;
      fireEvent.click(await view.findByText("a.ts"));
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "// file a.ts",
        ),
      );

      // 历史栈为空时在面板内按后退不调用 preventDefault / stopPropagation
      const emptyBack = new KeyboardEvent("keydown", {
        key: "-",
        code: "Minus",
        ctrlKey: true,
        bubbles: true,
        cancelable: true,
      });
      panelEl.dispatchEvent(emptyBack);
      expect(emptyBack.defaultPrevented).toBe(false);

      // 不在顶栏新增前进/后退历史按钮
      expect(screen.queryByRole("button", { name: /前进/ })).toBeNull();
      expect(screen.queryByRole("button", { name: /后退/ })).toBeNull();

      // 点击目录树打开 b.ts，再模拟 ⌘P 快速打开 c.ts:2
      fireEvent.click(view.getByText("b.ts"));
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "// file b.ts",
        ),
      );
      act(() => {
        openWorkspaceFile(session.id, "c.ts", 2);
      });
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "// file c.ts",
        ),
      );

      // 事件来自 [data-workspace-panel] 外部（如对话区/侧栏）时不劫持
      const outsideEvt = new KeyboardEvent("keydown", {
        key: "-",
        code: "Minus",
        ctrlKey: true,
        bubbles: true,
        cancelable: true,
      });
      window.dispatchEvent(outsideEvt);
      expect(outsideEvt.defaultPrevented).toBe(false);
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
        "// file c.ts",
      );

      // 输入框聚焦时 Ctrl+- 不触发历史回退
      const filterInput = view.getByPlaceholderText("搜索文件或内容…");
      filterInput.focus();
      fireEvent.keyDown(filterInput, { key: "-", ctrlKey: true });
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
        "// file c.ts",
      );
      filterInput.blur();

      // Ctrl+- 回退 c.ts -> b.ts -> a.ts
      fireEvent.keyDown(panelEl, { key: "-", code: "Minus", ctrlKey: true });
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "// file b.ts",
        ),
      );
      fireEvent.keyDown(panelEl, { key: "-", code: "Minus", ctrlKey: true });
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "// file a.ts",
        ),
      );

      // Ctrl+Shift+- 前进 a.ts -> b.ts
      fireEvent.keyDown(panelEl, { key: "_", code: "Minus", ctrlKey: true, shiftKey: true });
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "// file b.ts",
        ),
      );

      // 鼠标侧键来自面板外时不劫持
      const outsideSide = new MouseEvent("auxclick", {
        bubbles: true,
        cancelable: true,
        button: 4,
      });
      window.dispatchEvent(outsideSide);
      expect(outsideSide.defaultPrevented).toBe(false);

      // 鼠标侧键 button=4 前进 b.ts -> c.ts（同次 mouseup + auxclick 不重复跳两次，且 preventDefault）
      const upFwd = new MouseEvent("mouseup", { bubbles: true, cancelable: true, button: 4 });
      const auxFwd = new MouseEvent("auxclick", { bubbles: true, cancelable: true, button: 4 });
      panelEl.dispatchEvent(upFwd);
      panelEl.dispatchEvent(auxFwd);
      expect(upFwd.defaultPrevented).toBe(true);
      expect(auxFwd.defaultPrevented).toBe(true);
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "// file c.ts",
        ),
      );

      // 鼠标侧键 button=3 后退 c.ts -> b.ts
      const backEvt = new MouseEvent("auxclick", { bubbles: true, cancelable: true, button: 3 });
      panelEl.dispatchEvent(backEvt);
      expect(backEvt.defaultPrevented).toBe(true);
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "// file b.ts",
        ),
      );

      // FilesTab 非激活时快捷键不触发
      view.rerender(
        <div data-workspace-panel="true">
          <FilesTab session={session} active={false} />
        </div>,
      );
      fireEvent.keyDown(panelEl, { key: "-", code: "Minus", ctrlKey: true });
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
        "// file b.ts",
      );

      // 切会话后历史栈重置
      const otherSession: Session = { ...session, id: "s-other", title: "另一会话" };
      view.rerender(
        <div data-workspace-panel="true">
          <FilesTab session={otherSession} active />
        </div>,
      );
      fireEvent.keyDown(panelEl, { key: "-", code: "Minus", ctrlKey: true });
      expect(view.queryByText(/file a\.ts/)).toBeNull();
    } finally {
      rectSpy.mockRestore();
    }
  });

  it("非 macOS 下支持 Alt+ArrowLeft / Alt+ArrowRight 跨文件后退与前进", async () => {
    vi.spyOn(connection, "capabilities").mockReturnValue({
      ...connection.capabilities(),
      platform: "linux",
    });
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [makeEntry("one.ts"), makeEntry("two.ts")],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, path) =>
      testFile(path, `const x = "${path}";`),
    );

    const view = render(
      <div data-workspace-panel="true">
        <FilesTab session={session} active />
      </div>,
    );
    const panelEl = view.container.querySelector("[data-workspace-panel]")!;
    fireEvent.click(await view.findByText("one.ts"));
    await waitFor(() =>
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain("one.ts"),
    );

    act(() => {
      openWorkspaceFile(session.id, "two.ts");
    });
    await waitFor(() =>
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain("two.ts"),
    );

    fireEvent.keyDown(panelEl, { key: "ArrowLeft", altKey: true });
    await waitFor(() =>
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain("one.ts"),
    );

    fireEvent.keyDown(panelEl, { key: "ArrowRight", altKey: true });
    await waitFor(() =>
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain("two.ts"),
    );
  });

  it("FilePreviewHeader 点击「在 VS Code 中打开」精确传入当前阅读行号 targetLine", async () => {
    const hubId = useMesh.getState().hubId!;
    useMesh.setState((s) => ({
      hubs: s.hubs.map((h) => (h.hubId === hubId ? { ...h, lanUrls: ["ws://127.0.0.1:9000"] } : h)),
    }));
    render(
      <FilePreviewHeader
        sessionId={session.id}
        filePath="src/main.rs"
        binary={false}
        truncated={false}
        isExternal={false}
        canDiff={false}
        hasRichPreview={false}
        isJson={false}
        prettyJson={false}
        viewMode="source"
        searchOpen={false}
        isFullscreen={false}
        targetLine={42}
        displayedSource="fn main() {}"
        onBack={vi.fn()}
        onExitFullscreen={vi.fn()}
        onEnterFullscreen={vi.fn()}
        onSetViewMode={vi.fn()}
        onTogglePrettyJson={vi.fn()}
        onToggleSearch={vi.fn()}
        onRefresh={vi.fn()}
        onDownload={vi.fn()}
      />,
    );

    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "在 VS Code 中打开" }));
    expect(openEditorSpy).toHaveBeenCalledWith(hubId, session.id, "src/main.rs", 42);
  });
});

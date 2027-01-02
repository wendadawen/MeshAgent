// 平台快捷键、AppShell 局部 ErrorBoundary 隔离与 key 自动重置、useSmoothText 节流与 Lightbox data URL 回归测试。

import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import * as hubActions from "../src/state/hubActions";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { ReadOnlyEntry } from "../src/views/chat/CollabTurnBody";
import { collectTurnFileChanges } from "../src/views/chat/TurnChangesBar";
import { useSmoothText } from "../src/views/hooks";
import { LinksPage } from "../src/views/settings/HubPages";
import { useShellShortcuts } from "../src/views/useShellShortcuts";
import { testCaps, testConnectedState, testHub, testLink } from "./fixtures/bridge";
import { resetMeshState, testSession, testTurn } from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";

const crashFlags = vi.hoisted(() => ({
  sidebar: false,
  quickSwitch: false,
  quickFile: false,
  lightbox: false,
  workspace: false,
  settings: false,
  dialogs: false,
}));

vi.mock("../src/views/sidebar/Sidebar", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/views/sidebar/Sidebar")>();
  return {
    ...actual,
    Sidebar: (props: Parameters<typeof actual.Sidebar>[0]) => {
      if (crashFlags.sidebar) throw new Error("sidebar boom");
      return <actual.Sidebar {...props} />;
    },
  };
});

vi.mock("../src/views/sidebar/QuickSwitcher", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/views/sidebar/QuickSwitcher")>();
  return {
    ...actual,
    QuickSwitcher: (props: Parameters<typeof actual.QuickSwitcher>[0]) => {
      if (crashFlags.quickSwitch) throw new Error("quick-switch boom");
      return <actual.QuickSwitcher {...props} />;
    },
  };
});

vi.mock("../src/views/workspace/QuickFileOpen", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/views/workspace/QuickFileOpen")>();
  return {
    ...actual,
    QuickFileOpen: (props: Parameters<typeof actual.QuickFileOpen>[0]) => {
      if (crashFlags.quickFile) throw new Error("quick-file boom");
      return <actual.QuickFileOpen {...props} />;
    },
  };
});

vi.mock("../src/views/workspace/Workspace", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/views/workspace/Workspace")>();
  return {
    ...actual,
    Workspace: (props: Parameters<typeof actual.Workspace>[0]) => {
      if (crashFlags.workspace) throw new Error("workspace boom");
      return <actual.Workspace {...props} />;
    },
  };
});

vi.mock("../src/views/settings/SettingsView", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/views/settings/SettingsView")>();
  return {
    ...actual,
    SettingsView: (props: Parameters<typeof actual.SettingsView>[0]) => {
      if (crashFlags.settings) throw new Error("settings boom");
      return <actual.SettingsView {...props} />;
    },
  };
});

vi.mock("../src/views/dialogs/AddHubDialog", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/views/dialogs/AddHubDialog")>();
  return {
    ...actual,
    Dialogs: () => {
      if (crashFlags.dialogs) throw new Error("dialog boom");
      return <actual.Dialogs />;
    },
  };
});

vi.mock("../src/components/overlays", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/components/overlays")>();
  return {
    ...actual,
    Lightbox: (props: Parameters<typeof actual.Lightbox>[0]) => {
      if (crashFlags.lightbox) throw new Error("lightbox boom");
      return <actual.Lightbox {...props} />;
    },
  };
});

import { AppShell, parseImageDataUrl } from "../src/views/AppShell";
import { stubInvoke } from "./fixtures/invoke";

beforeEach(() => {
  window.localStorage.clear();
  stubMatchMedia(false);
  Object.assign(crashFlags, {
    sidebar: false,
    quickSwitch: false,
    quickFile: false,
    lightbox: false,
    workspace: false,
    settings: false,
    dialogs: false,
  });
  vi.spyOn(connection, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
  stubInvoke().mockResolvedValue({ type: "ok" });
  usePrefs.setState({ sideCollapsed: false, panelExpanded: false, panelMaximized: false });
  resetMeshState({
    hubId: "h1",
    hubName: "Hub 1",
    hubs: [testHub("h1", "Hub 1"), testHub("h2", "Hub 2")],
    connection: testConnectedState("h1", "Hub 1"),
    providers: PROVIDERS,
    sessions: [
      testSession({ id: "s1", title: "会话一", cwd: "/repo" }),
      testSession({ id: "s2", title: "会话二", cwd: "/repo" }),
    ],
    activeId: "s1",
    mode: "chat",
    narrowView: "chat",
    panels: { s1: { open: true, tab: "files" } },
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("useShellShortcuts 平台键位修复", () => {
  it("macOS 下放行 Ctrl+P 不误弹 QuickFileOpen，Cmd+P 正常触发", () => {
    const setQuickFileOpen = vi.fn();
    renderHook(() =>
      useShellShortcuts({
        narrow: false,
        quickOpen: false,
        quickFileOpen: false,
        setQuickOpen: vi.fn(),
        setQuickFileOpen,
        setCollapsed: vi.fn(),
      }),
    );

    const ctrlP = new KeyboardEvent("keydown", { key: "p", ctrlKey: true, cancelable: true });
    window.dispatchEvent(ctrlP);
    expect(ctrlP.defaultPrevented).toBe(false);
    expect(setQuickFileOpen).not.toHaveBeenCalled();

    const cmdP = new KeyboardEvent("keydown", { key: "p", metaKey: true, cancelable: true });
    window.dispatchEvent(cmdP);
    expect(cmdP.defaultPrevented).toBe(true);
    expect(setQuickFileOpen).toHaveBeenCalledTimes(1);
  });

  it("Windows 下 Ctrl+Alt+E 正常切换最大化，AltGr+E / € 字符被放行", () => {
    vi.spyOn(connection, "capabilities").mockReturnValue(testCaps({ platform: "windows" }));
    renderHook(() =>
      useShellShortcuts({
        narrow: false,
        quickOpen: false,
        quickFileOpen: false,
        setQuickOpen: vi.fn(),
        setQuickFileOpen: vi.fn(),
        setCollapsed: vi.fn(),
      }),
    );

    const altGr = new KeyboardEvent("keydown", {
      key: "€",
      code: "KeyE",
      ctrlKey: true,
      altKey: true,
      modifierAltGraph: true,
      cancelable: true,
    });
    window.dispatchEvent(altGr);
    expect(altGr.defaultPrevented).toBe(false);
    expect(usePrefs.getState().panelMaximized).toBe(false);

    const winShortcut = new KeyboardEvent("keydown", {
      key: "e",
      code: "KeyE",
      ctrlKey: true,
      altKey: true,
      cancelable: true,
    });
    window.dispatchEvent(winShortcut);
    expect(winShortcut.defaultPrevented).toBe(true);
    expect(usePrefs.getState().panelMaximized).toBe(true);
  });
});

describe("AppShell 局部 ErrorBoundary 隔离与作用域 key 自动重置", () => {
  it("Sidebar / QuickSwitcher / QuickFileOpen / Lightbox 抛错均被局部隔离且不清空 sessions", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});

    crashFlags.sidebar = true;
    const v1 = render(<AppShell />);
    expect(screen.getByText("sidebar boom")).toBeTruthy();
    expect(useMesh.getState().sessions).toHaveLength(2);
    v1.unmount();

    crashFlags.sidebar = false;
    crashFlags.quickSwitch = true;
    const v2 = render(<AppShell />);
    expect(screen.getByText("quick-switch boom")).toBeTruthy();
    expect(useMesh.getState().sessions).toHaveLength(2);
    v2.unmount();

    crashFlags.quickSwitch = false;
    crashFlags.quickFile = true;
    const v3 = render(<AppShell />);
    expect(screen.getByText("quick-file boom")).toBeTruthy();
    expect(useMesh.getState().sessions).toHaveLength(2);
    v3.unmount();

    crashFlags.quickFile = false;
    crashFlags.lightbox = true;
    useMesh.setState({ lightbox: "data:image/png;base64,AA==" });
    const v4 = render(<AppShell />);
    expect(screen.getByText("lightbox boom")).toBeTruthy();
    expect(useMesh.getState().sessions).toHaveLength(2);
    fireEvent.click(screen.getByRole("button", { name: "重试恢复" }));
    expect(useMesh.getState().lightbox).toBeNull();
    v4.unmount();

    expect(errSpy).toHaveBeenCalled();
  });

  it("Workspace / SettingsView / Dialogs 在切换作用域 key 后自动脱离报错态", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});

    crashFlags.workspace = true;
    const ws = render(<AppShell />);
    expect(await screen.findByText("workspace boom")).toBeTruthy();
    crashFlags.workspace = false;
    act(() => {
      useMesh.setState({ activeId: "s2" });
    });
    expect(screen.queryByText("workspace boom")).toBeNull();
    ws.unmount();

    crashFlags.settings = true;
    useMesh.setState({ mode: "settings", settingsPage: "general" });
    const st = render(<AppShell />);
    expect(await screen.findByText("settings boom")).toBeTruthy();
    crashFlags.settings = false;
    act(() => {
      useMesh.setState({ settingsPage: "about" });
    });
    expect(screen.queryByText("settings boom")).toBeNull();
    st.unmount();

    crashFlags.dialogs = true;
    useMesh.setState({ mode: "chat", dialog: { kind: "addHub" } });
    const dlg = render(<AppShell />);
    expect(screen.getByText("dialog boom")).toBeTruthy();
    crashFlags.dialogs = false;
    act(() => {
      useMesh.setState({ dialog: null });
    });
    expect(screen.queryByText("dialog boom")).toBeNull();
    dlg.unmount();
  });
});

describe("useSmoothText 流式渲染节流", () => {
  it("常规文本按 32ms 节流、超 4000 字长文本按 48ms 节流，跳过中间帧避免高频全量重解析", () => {
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    // 1) 常规文本：16ms 推进首帧 -> 32ms（Δ16ms < 32ms）跳过 -> 48ms（Δ32ms）再次推进。
    const shortHook = renderHook(({ text }) => useSmoothText(text, true), {
      initialProps: { text: "" },
    });
    shortHook.rerender({ text: "a".repeat(200) });
    act(() => rafQueue.shift()?.(16));
    const afterFirst = shortHook.result.current.length;
    expect(afterFirst).toBeGreaterThan(0);

    act(() => rafQueue.shift()?.(32));
    expect(shortHook.result.current.length).toBe(afterFirst);

    act(() => rafQueue.shift()?.(48));
    expect(shortHook.result.current.length).toBeGreaterThan(afterFirst);
    shortHook.unmount();
    rafQueue.length = 0;

    // 2) 长文本（>= 4000 字）：16ms 推进首帧 -> 48ms（Δ32ms < 48ms）跳过 -> 64ms（Δ48ms）再次推进。
    const longHook = renderHook(({ text }) => useSmoothText(text, true), {
      initialProps: { text: "" },
    });
    longHook.rerender({ text: "x".repeat(4500) });
    act(() => rafQueue.shift()?.(16));
    const longAfterFirst = longHook.result.current.length;
    expect(longAfterFirst).toBeGreaterThan(0);

    act(() => rafQueue.shift()?.(48));
    expect(longHook.result.current.length).toBe(longAfterFirst);

    act(() => rafQueue.shift()?.(64));
    expect(longHook.result.current.length).toBeGreaterThan(longAfterFirst);
    longHook.unmount();
  });
});

describe("AppShell Lightbox data URL 解析", () => {
  it("支持带 MIME 参数的 base64 图片并用显式映射表输出扩展名（ico/svg/webp/avif/jpg/png/gif 等）", () => {
    expect(parseImageDataUrl("data:image/png;charset=utf-8;base64,QUJD")).toEqual({
      mimeType: "image/png",
      ext: "png",
      base64: "QUJD",
    });
    expect(parseImageDataUrl("DATA:IMAGE/X-ICON;base64,AAAB")).toEqual({
      mimeType: "image/x-icon",
      ext: "ico",
      base64: "AAAB",
    });
    expect(parseImageDataUrl("data:image/vnd.microsoft.icon;charset=binary;base64,AAAC")).toEqual({
      mimeType: "image/vnd.microsoft.icon",
      ext: "ico",
      base64: "AAAC",
    });
    expect(parseImageDataUrl("data:image/svg+xml;charset=utf-8;base64,PHN2Zz4=")).toEqual({
      mimeType: "image/svg+xml",
      ext: "svg",
      base64: "PHN2Zz4=",
    });
    expect(parseImageDataUrl("data:image/jpeg;base64,/9j/")).toEqual({
      mimeType: "image/jpeg",
      ext: "jpg",
      base64: "/9j/",
    });
    expect(parseImageDataUrl("data:image/webp;base64,UklGRg==")).toEqual({
      mimeType: "image/webp",
      ext: "webp",
      base64: "UklGRg==",
    });
    expect(parseImageDataUrl("data:image/avif;base64,AAAA")).toEqual({
      mimeType: "image/avif",
      ext: "avif",
      base64: "AAAA",
    });
    expect(parseImageDataUrl("data:image/gif;base64,R0lG")).toEqual({
      mimeType: "image/gif",
      ext: "gif",
      base64: "R0lG",
    });
    expect(parseImageDataUrl("data:image/unknown;base64,AA==")).toEqual({
      mimeType: "image/unknown",
      ext: "bin",
      base64: "AA==",
    });
    expect(parseImageDataUrl("data:image/svg+xml;utf8,<svg/>")).toBeNull();
    expect(parseImageDataUrl("https://example.com/a.png")).toBeNull();
  });

  it("AppShell 对带参数 data:image URL 正常挂载保存按钮并按映射扩展名调用 downloadFile", async () => {
    const downloads = await import("../src/state/downloads");
    const dlSpy = vi.spyOn(downloads, "downloadFile").mockResolvedValue(undefined);
    useMesh.setState({
      lightbox: "data:image/vnd.microsoft.icon;charset=utf-8;base64,AAAB",
    });
    render(<AppShell />);
    fireEvent.click(screen.getByRole("button", { name: "保存图片" }));
    expect(dlSpy).toHaveBeenCalledTimes(1);
    const arg = dlSpy.mock.calls[0]?.[0];
    expect(arg?.mimeType).toBe("image/vnd.microsoft.icon");
    expect(arg?.base64).toBe("AAAB");
    expect(arg?.fileName).toMatch(/^image-\d+\.ico$/);
  });

  it("Lightbox 报错后切换为另一张图片时，递增短序号 key 自动脱离报错态", () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    crashFlags.lightbox = true;
    useMesh.setState({ lightbox: `data:image/png;base64,${"A".repeat(4096)}` });
    const view = render(<AppShell />);
    expect(screen.getByText("lightbox boom")).toBeTruthy();

    crashFlags.lightbox = false;
    act(() => {
      useMesh.setState({ lightbox: `data:image/png;base64,${"B".repeat(4096)}` });
    });
    expect(screen.queryByText("lightbox boom")).toBeNull();
    view.unmount();
  });
});

describe("TurnChangesBar、CollabTurnBody 与 LinksPage 边界回归", () => {
  it("TurnChangesBar 对反复出现的 Applied 1 edit 长对抗输入无回溯且输出准确", () => {
    const adversarial = "Applied 1 edit ".repeat(2200);
    const res = collectTurnFileChanges(
      [
        {
          kind: "tool",
          id: "t-redos",
          name: "edit_file",
          input: "",
          output: adversarial,
          ok: true,
          startedAt: 1,
          durationMs: 1,
        },
      ],
      "/repo",
    );
    expect(res.files).toEqual([]);

    const normal = collectTurnFileChanges(
      [
        {
          kind: "tool",
          id: "t-ok",
          name: "edit_file",
          input: "",
          output: "Applied 2 edits (2 replacements) in src/demo.ts",
          ok: true,
          startedAt: 1,
          durationMs: 1,
        },
      ],
      "/repo",
    );
    expect(normal.files.map((f) => f.path)).toEqual(["src/demo.ts"]);
  });

  it("CollabTurnBody 渲染用户/插话纯图片附件并校验 tool.durationMs 为有限非负数", () => {
    const img = { name: "shot.png", mime_type: "image/png", data_base64: "QUJD" };
    const userView = render(
      <ReadOnlyEntry
        parentId="p1"
        entry={{ kind: "user", key: "u1", ts: 1, text: "", images: [img] }}
      />,
    );
    expect(userView.container.querySelector("img")).not.toBeNull();
    userView.unmount();

    const turn = testTurn({
      key: "t1",
      parts: [
        { kind: "steer", id: "st1", ts: 2, text: "", images: [img] },
        {
          kind: "tool",
          id: "tl1",
          name: "bash",
          input: "echo ok",
          output: "ok",
          ok: true,
          startedAt: 3,
          durationMs: Number.NaN,
        },
        {
          kind: "tool",
          id: "tl2",
          name: "bash",
          input: "echo neg",
          output: "neg",
          ok: true,
          startedAt: 4,
          durationMs: -50,
        },
      ],
    });
    const turnView = render(<ReadOnlyEntry parentId="p1" entry={turn} />);
    expect(turnView.container.querySelector("img")).not.toBeNull();
    expect(turnView.container.textContent).toContain("补充图片");
    expect(turnView.container.textContent).not.toContain("NaN");
    expect(turnView.container.textContent).not.toContain("-0.");
    turnView.unmount();
  });

  it("LinksPage 配对码超过二维码容量时先降级 L 级，仍超限则渲染明确提示文案", async () => {
    // 约 2500 字符介于 M 级上限（~2331）与 L 级上限（~2953）之间，应降级 L 级成功渲染；
    // 4500 字符超出所有版本容量上限，应渲染占位提示文字。
    const midCode = `ma1-${"a".repeat(2500)}`;
    const hugeCode = `ma1-${"b".repeat(4500)}`;
    vi.spyOn(hubActions, "createPairingCode")
      .mockResolvedValueOnce({ code: midCode, expiresAt: Date.now() + 60_000 })
      .mockResolvedValueOnce({ code: hugeCode, expiresAt: Date.now() + 60_000 });
    useMesh.setState({
      hubId: "h1",
      connection: testConnectedState("h1", "Hub 1"),
      currentLink: testLink("l-1", "Self"),
      links: [testLink("l-1", "Self")],
    });

    render(<LinksPage />);
    fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
    expect(await screen.findByRole("img", { name: "Hub 配对二维码" })).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "关闭" }));
    fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
    expect(await screen.findByText("配对码过长，请直接复制")).toBeTruthy();
  });
});

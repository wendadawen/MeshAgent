// ChatView 24ms 组词 Escape 防护、TurnFooter 归档禁重试、StorageCard online 抖动不解锁、McpPage env 属性、
// useConfirmAction 同步防双击、useShellShortcuts 非 macOS metaKey 与 Mod+B 守卫。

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
import type { HubStorageStats } from "../src/protocol";
import * as actions from "../src/state/actions";
import { dispatchBack } from "../src/state/back";

import * as connection from "../src/state/connection";
import * as hubActions from "../src/state/hubActions";
import * as hubStorage from "../src/state/workspace";
import { useMesh } from "../src/state/store";
import * as ui from "../src/state/ui";
import { ChatView } from "../src/views/chat/ChatView";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { useConfirmAction } from "../src/views/hooks";
import { McpPage } from "../src/views/settings/McpPage";
import { StorageCard } from "../src/views/settings/HubServicePage";
import { useShellShortcuts } from "../src/views/useShellShortcuts";
import { testCaps, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession, testTimeline, testTurn } from "./fixtures/domain";

function makeStats(): HubStorageStats {
  return {
    total_bytes: 1024,
    db_bytes: 512,
    browser_cache_bytes: 256,
    browser_output_bytes: 128,
    logs_bytes: 64,
    other_bytes: 64,
  };
}

beforeEach(() => {
  vi.spyOn(connection, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
  resetMeshState({
    hubId: "h1",
    hubName: "Hub 1",
    hubs: [testHub("h1", "Hub 1"), testHub("h2", "Hub 2")],
    connection: testConnectedState("h1", "Hub 1"),
    sessions: [],
    collabs: {},
    collabDirty: {},
    collabTurnEvents: {},
    externalMcps: [],
    dialog: null,
    lightbox: null,
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("AddHubDialog busy 关闭守卫与重试", () => {
  it("配对期间禁用关闭、拦截返回键与 Escape；原生失败后才可重试", async () => {
    vi.useFakeTimers();
    const first = deferred<boolean>();
    const second = deferred<boolean>();
    const closeSpy = vi.spyOn(ui, "closeDialog").mockImplementation(() => {});
    const addSpy = vi
      .spyOn(hubActions, "addHub")
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);

    render(<AddHubDialog />);
    fireEvent.change(screen.getByPlaceholderText("输入 ma1-… 配对码"), {
      target: { value: "ma1-abc" },
    });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect(addSpy).toHaveBeenCalledTimes(1);

    expect((screen.getByRole("button", { name: "取消" }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole("button", { name: "关闭" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(closeSpy).not.toHaveBeenCalled();
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(closeSpy).not.toHaveBeenCalled();

    await act(async () => vi.advanceTimersByTimeAsync(20_001));
    expect(screen.queryByRole("alert")).toBeNull();
    fireEvent.keyDown(screen.getByPlaceholderText("输入 ma1-… 配对码"), { key: "Enter" });
    expect(addSpy).toHaveBeenCalledTimes(1);
    await act(async () => first.resolve(false));
    expect(screen.getByRole("alert").textContent).toContain("配对失败");
    expect(closeSpy).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect(addSpy).toHaveBeenCalledTimes(2);

    await act(async () => {
      second.resolve(true);
      await Promise.resolve();
    });
    expect(closeSpy).toHaveBeenCalledTimes(1);
  });
});

describe("ChatView onSearchEscCapture 24ms 组词 Escape 防护", () => {
  it("compositionend 后 24ms 内伴随的 Escape 不关闭搜索栏，超过 24ms 正常关闭", () => {
    const s1 = testSession({ id: "s1", title: "会话1" });
    useMesh.setState({
      activeId: "s1",
      sessions: [s1],
      timelines: { s1: testTimeline() },
    });
    render(<ChatView narrow={false} collapsed={false} onExpand={vi.fn()} />);
    fireEvent.keyDown(window, { key: "f", metaKey: true });
    const searchInput = screen.getByLabelText("搜索当前会话");

    act(() => {
      const compEnd = new Event("compositionend", { bubbles: true, cancelable: false });
      Object.defineProperty(compEnd, "timeStamp", { value: 1000 });
      searchInput.dispatchEvent(compEnd);

      const earlyEsc = new KeyboardEvent("keydown", {
        key: "Escape",
        bubbles: true,
        cancelable: true,
      });
      Object.defineProperty(earlyEsc, "timeStamp", { value: 1012 });
      searchInput.dispatchEvent(earlyEsc);
    });
    expect(screen.getByLabelText("搜索当前会话")).toBeTruthy();

    act(() => {
      const lateEsc = new KeyboardEvent("keydown", {
        key: "Escape",
        bubbles: true,
        cancelable: true,
      });
      Object.defineProperty(lateEsc, "timeStamp", { value: 1060 });
      searchInput.dispatchEvent(lateEsc);
    });
    expect(screen.queryByLabelText("搜索当前会话")).toBeNull();
  });
});

describe("TurnFooter / StorageCard / McpPage / useConfirmAction / useShellShortcuts", () => {
  it("TurnFooter 已归档会话禁用末条失败回合的重试与继续上轮按钮", () => {
    const sendSpy = vi.spyOn(actions, "send").mockResolvedValue(false);
    const archived = testSession({ id: "s-arch", archived: true });
    useMesh.setState({ sessions: [archived] });
    const errTurn = testTurn({
      key: "t-err",
      parts: [],
      state: "error",
      finishedAt: Date.now(),
      durationMs: 100,
      error: { code: "unknown", detail: "boom" },
      retry: { text: "retry me", images: [] },
    });
    render(<TurnFooter sessionId="s-arch" turn={errTurn} isLast />);
    const btn = screen.getByRole("button", { name: "重试" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
    fireEvent.click(btn);
    expect(sendSpy).not.toHaveBeenCalled();
  });

  it("StorageCard online 抖动不复位在途 cleanupLock，切换 Hub 才复位", async () => {
    const gate = deferred<{
      reclaimed_bytes: number;
      storage: HubStorageStats;
    }>();
    vi.spyOn(hubStorage, "loadHubStorage").mockResolvedValue(makeStats());
    vi.spyOn(hubStorage, "cleanupHubStorage").mockReturnValue(gate.promise);

    const view = render(<StorageCard online />);
    await waitFor(() => expect(screen.getByText("1.0 KB")).toBeTruthy());
    fireEvent.click(screen.getByRole("button", { name: "清理" }));
    expect(screen.getByRole("button", { name: "清理中…" })).toBeTruthy();

    view.rerender(<StorageCard online={false} />);
    view.rerender(<StorageCard online />);
    expect((screen.getByRole("button", { name: "清理中…" }) as HTMLButtonElement).disabled).toBe(
      true,
    );

    act(() => {
      useMesh.setState({ hubId: "h2" });
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "清理" })).toBeTruthy());
    gate.resolve({ reclaimed_bytes: 0, storage: makeStats() });
  });

  it("McpPage 环境变量 textarea 禁用自动填充与拼写检查", () => {
    vi.spyOn(hubActions, "loadExternalMcps").mockResolvedValue(true);
    render(<McpPage />);
    const ta = screen.getByPlaceholderText("每行一条 KEY=VALUE") as HTMLTextAreaElement;
    expect(ta.getAttribute("autocomplete")).toBe("off");
    expect(ta.getAttribute("autocorrect")).toBe("off");
    expect(ta.getAttribute("autocapitalize")).toBe("none");
    expect(ta.getAttribute("spellcheck")).toBe("false");
  });

  it("useConfirmAction 同步防双击：同帧多次调用仅触发一次 action", () => {
    const action = vi.fn();
    const { result } = renderHook(() => useConfirmAction());
    act(() => {
      result.current.trigger("del", action);
      result.current.trigger("del", action);
      result.current.trigger("del", action);
    });
    expect(action).toHaveBeenCalledTimes(1);
  });

  it("useShellShortcuts 非 macOS mod 排除 metaKey 且 Mod+B 守卫 dialog/lightbox", () => {
    vi.spyOn(connection, "capabilities").mockReturnValue(testCaps({ platform: "linux" }));
    const setQuickOpen = vi.fn();
    const setCollapsed = vi.fn();
    renderHook(() =>
      useShellShortcuts({
        narrow: false,
        quickOpen: false,
        quickFileOpen: false,
        setQuickOpen,
        setQuickFileOpen: vi.fn(),
        setCollapsed,
      }),
    );

    fireEvent.keyDown(window, { key: "k", ctrlKey: true, metaKey: true });
    expect(setQuickOpen).not.toHaveBeenCalled();

    useMesh.setState({ dialog: { kind: "addHub" } });
    fireEvent.keyDown(window, { key: "b", ctrlKey: true });
    expect(setCollapsed).not.toHaveBeenCalled();

    useMesh.setState({ dialog: null, lightbox: "data:image/png;base64,AA==" });
    fireEvent.keyDown(window, { key: "b", ctrlKey: true });
    expect(setCollapsed).not.toHaveBeenCalled();

    useMesh.setState({ dialog: null, lightbox: null });
    fireEvent.keyDown(window, { key: "b", ctrlKey: true });
    expect(setCollapsed).toHaveBeenCalledTimes(1);
  });
});

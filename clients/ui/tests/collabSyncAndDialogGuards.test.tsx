// CollabRows stale 自动补拉、AddHubDialog busy 守卫、NetworkPage hash 截断与交互细节回归测试。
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
import type { CollabChild, HubStorageStats } from "../src/protocol";
import * as actions from "../src/state/actions";
import { dispatchBack } from "../src/state/back";
import { collabTurnKey } from "../src/state/collabModel";
import * as collaboration from "../src/state/collaboration";
import * as connection from "../src/state/connection";
import * as hubActions from "../src/state/hubActions";
import * as hubStorage from "../src/state/workspace";
import { useMesh } from "../src/state/store";
import * as ui from "../src/state/ui";
import { ChatView } from "../src/views/chat/ChatView";
import { ChildRow } from "../src/views/chat/CollabRows";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { useConfirmAction } from "../src/views/hooks";
import { NetworkPage } from "../src/views/settings/HubPages";
import { McpPage } from "../src/views/settings/McpPage";
import { StorageCard } from "../src/views/settings/HubServicePage";
import { useShellShortcuts } from "../src/views/useShellShortcuts";
import { testCaps, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession, testTimeline, testTurn } from "./fixtures/domain";

function makeChild(): CollabChild {
  return {
    child_id: "c-1",
    title: "子任务",
    provider: "codex",
    model: "gpt-5",
    status: "running",
    archived: false,
    active_bg_tasks: 0,
    turns: [
      {
        turn_id: "t-1",
        parent_id: "p1",
        child_id: "c-1",
        round: 1,
        status: "running",
        start_seq: 1,
        end_seq: null,
        summary: "摘要",
        error: null,
        handled_at: null,
        created_at: Date.now() - 1000,
        finished_at: null,
      },
    ],
  };
}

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

describe("CollabRows loading 期间标 stale 后自动补拉，真正 error 不死循环", () => {
  it("未 loaded 且 stale 无 error 时 loading 结束自动补拉；已 loaded 亦强刷；真正 error 截停", async () => {
    const loadTurnSpy = vi
      .spyOn(collaboration, "loadCollabTurnEvents")
      .mockResolvedValue(undefined);
    const parent = testSession({ id: "p1" });
    const turnKey = collabTurnKey("h1", "p1", "c-1", "t-1");
    useMesh.setState({
      collabTurnEvents: {
        [turnKey]: {
          events: [],
          hasMore: false,
          loading: true,
          loaded: false,
          error: null,
          reqId: 1,
          stale: true,
        },
      },
    });
    const view = render(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={makeChild()}
          open
          openTurns={{ "t-1": true }}
          connected
          stopping={false}
          canOpen
          pageActive
          onToggleChild={vi.fn()}
          onToggleTurn={vi.fn()}
          onStopChild={vi.fn()}
          onOpenChild={vi.fn()}
        />
      </ul>,
    );
    expect(loadTurnSpy).not.toHaveBeenCalled();

    // loading 结束且仍 stale（无 error）：必须自动补拉，不永久卡死。
    act(() => {
      useMesh.setState({
        collabTurnEvents: {
          [turnKey]: {
            events: [],
            hasMore: false,
            loading: false,
            loaded: false,
            error: null,
            reqId: 1,
            stale: true,
          },
        },
      });
    });
    await waitFor(() => expect(loadTurnSpy).toHaveBeenCalledWith("p1", "c-1", "t-1"));

    // 已 loaded 且 stale 无 error：loading 结束后强刷。
    loadTurnSpy.mockClear();
    act(() => {
      useMesh.setState({
        collabTurnEvents: {
          [turnKey]: {
            events: [],
            hasMore: false,
            loading: true,
            loaded: true,
            error: null,
            reqId: 2,
            stale: true,
          },
        },
      });
    });
    act(() => {
      useMesh.setState({
        collabTurnEvents: {
          [turnKey]: {
            events: [],
            hasMore: false,
            loading: false,
            loaded: true,
            error: null,
            reqId: 2,
            stale: true,
          },
        },
      });
    });
    await waitFor(() =>
      expect(loadTurnSpy).toHaveBeenCalledWith("p1", "c-1", "t-1", { force: true }),
    );

    // 真正 error 即使带 stale 也绝不自动死循环重试。
    loadTurnSpy.mockClear();
    act(() => {
      useMesh.setState({
        collabTurnEvents: {
          [turnKey]: {
            events: [],
            hasMore: false,
            loading: true,
            loaded: false,
            error: null,
            reqId: 3,
            stale: true,
          },
        },
      });
    });
    act(() => {
      useMesh.setState({
        collabTurnEvents: {
          [turnKey]: {
            events: [],
            hasMore: false,
            loading: false,
            loaded: false,
            error: "network failed",
            reqId: 3,
            stale: true,
          },
        },
      });
    });
    expect(loadTurnSpy).not.toHaveBeenCalled();
    view.unmount();
  });

  it("stream_lagged 恢复（stale:false/error:null）自动补拉并限次 3 次；key 切换重置 prevLoading 与计数", async () => {
    const loadTurnSpy = vi
      .spyOn(collaboration, "loadCollabTurnEvents")
      .mockResolvedValue(undefined);
    const parent = testSession({ id: "p1" });
    const turnKey1 = collabTurnKey("h1", "p1", "c-1", "t-1");
    const turnKey2 = collabTurnKey("h2", "p1", "c-1", "t-1");
    useMesh.setState({
      collabTurnEvents: {
        [turnKey1]: {
          events: [],
          hasMore: false,
          loading: true,
          loaded: false,
          error: null,
          reqId: 1,
          stale: false,
        },
      },
    });
    const view = render(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={makeChild()}
          open
          openTurns={{ "t-1": true }}
          connected
          stopping={false}
          canOpen
          pageActive
          onToggleChild={vi.fn()}
          onToggleTurn={vi.fn()}
          onStopChild={vi.fn()}
          onOpenChild={vi.fn()}
        />
      </ul>,
    );
    expect(loadTurnSpy).not.toHaveBeenCalled();

    // 连续 4 次 stream_lagged 复位（loading: true -> { loading: false, loaded: false, stale: false, error: null }）：
    // 最多连续自动补拉 3 次，第 4 次截停不无限打 RPC。
    for (let i = 1; i <= 4; i += 1) {
      act(() => {
        useMesh.setState({
          collabTurnEvents: {
            [turnKey1]: {
              events: [],
              hasMore: false,
              loading: false,
              loaded: false,
              error: null,
              reqId: i,
              stale: false,
            },
          },
        });
      });
      if (i < 4) {
        act(() => {
          useMesh.setState({
            collabTurnEvents: {
              [turnKey1]: {
                events: [],
                hasMore: false,
                loading: true,
                loaded: false,
                error: null,
                reqId: i + 1,
                stale: false,
              },
            },
          });
        });
      }
    }
    expect(loadTurnSpy).toHaveBeenCalledTimes(3);

    // 切换 hubId 产生新 key：重置 prevLoadingRef 与重试计数，新轮次立即正常发起拉取。
    loadTurnSpy.mockClear();
    useMesh.setState({
      collabTurnEvents: {
        [turnKey1]: {
          events: [],
          hasMore: false,
          loading: true,
          loaded: false,
          error: null,
          reqId: 9,
          stale: false,
        },
        [turnKey2]: {
          events: [],
          hasMore: false,
          loading: false,
          loaded: false,
          error: null,
          reqId: 1,
          stale: false,
        },
      },
    });
    view.rerender(
      <ul>
        <ChildRow
          hubId="h2"
          parent={parent}
          child={makeChild()}
          open
          openTurns={{ "t-1": true }}
          connected
          stopping={false}
          canOpen
          pageActive
          onToggleChild={vi.fn()}
          onToggleTurn={vi.fn()}
          onStopChild={vi.fn()}
          onOpenChild={vi.fn()}
        />
      </ul>,
    );
    await waitFor(() => expect(loadTurnSpy).toHaveBeenCalledWith("p1", "c-1", "t-1"));
    expect(loadTurnSpy).toHaveBeenCalledTimes(1);
    view.unmount();
  });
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

describe("HubPages hasRelayToken 非法 URL 截断 # 片段", () => {
  it("忽略 # 后的伪 token 参数，仍识别 ?TOKEN= 等真实参数", () => {
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: { state: "disconnected", reason: null },
    });
    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com");

    fireEvent.change(input, { target: { value: "bad-url#?token=secret" } });
    expect(screen.queryByRole("note")).toBeNull();

    fireEvent.change(input, { target: { value: "ws://[::1?TOKEN=secret#frag" } });
    expect(screen.getByRole("note").textContent).toContain("?token=");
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
      purged_zombie_sessions: number;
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
    gate.resolve({ reclaimed_bytes: 0, purged_zombie_sessions: 0, storage: makeStats() });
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

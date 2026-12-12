// 移除会话级编组后的负向检查，以及 Hub 配对弹窗与移动端返回顺序回归测试。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import * as actionsMod from "../src/state/actions";
import { dispatchBack } from "../src/state/back";
import * as connection from "../src/state/connection";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import { openDialog } from "../src/state/ui";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { Dialogs } from "../src/views/dialogs/Dialogs";

describe("移除旧会话编组并保留 Hub 配对", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    useMesh.setState({
      sessions: [],
      providers: [],
      timelines: {},
      processes: [],
      dialog: null,
      toasts: [],
      connection: { state: "disconnected", reason: null },
    });
  });

  it("旧顶层与子会话信息不再呈现编组、并发上限、无输出唤醒和隔离分支，且无编组保存接口", () => {
    const parent = makeSession({
      id: "legacy-parent",
      title: "历史主会话",
      provider: "cursor",
      model: "grok-4.7",
      roster: {
        silent_wake_minutes: 5,
        rows: [
          {
            id: "row-1",
            provider: "cursor",
            model: "grok-4.7",
            effort: "high",
            fast: false,
            thinking: false,
            permission: null,
            count: 3,
          },
        ],
      },
    });
    const child = makeSession({
      id: "legacy-child",
      title: "历史子会话",
      provider: "cursor",
      model: "grok-4.7",
      parent_id: parent.id,
      worktree_branch: "mesh/legacy-wt",
      worktree_base_branch: "main",
      roster_row_id: "row-1",
    });

    useMesh.setState({
      providers: PROVIDERS,
      sessions: [parent, child],
      timelines: {
        [parent.id]: { ...EMPTY_TIMELINE, loaded: true },
        [child.id]: { ...EMPTY_TIMELINE, loaded: true },
      },
    });

    const topView = render(<SessionInfo session={parent} />);
    expect(topView.container.textContent).toContain("Cursor");
    expect(topView.container.textContent).not.toContain("子会话编组");
    expect(topView.container.textContent).not.toContain("模板 / 并发");
    expect(topView.container.textContent).not.toContain("无输出唤醒");
    expect(topView.queryByRole("button", { name: "编辑" })).toBeNull();
    expect(topView.queryByRole("button", { name: "配置" })).toBeNull();
    topView.unmount();

    const childView = render(<SessionInfo session={child} />);
    expect(childView.container.textContent).toContain("来源");
    expect(childView.container.textContent).toContain("历史主会话");
    expect(childView.container.textContent).not.toContain("隔离分支");
    expect(childView.container.textContent).not.toContain("mesh/legacy-wt");
    expect(childView.container.textContent).not.toContain("子会话编组");
    childView.unmount();

    expect("setSessionRoster" in actionsMod).toBe(false);
  });

  it("AddHubDialog 配对提交正常，扫码返回顺序先退出扫码再关闭弹窗", async () => {
    vi.spyOn(connection, "capabilities").mockReturnValue({
      platform: "android",
      canStartLocalHub: false,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: true,
      hasHardwareKeyboard: false,
    });
    vi.spyOn(connection, "requestCamera").mockResolvedValue(false);
    const addHubSpy = vi.spyOn(hubActions, "addHub").mockResolvedValue(true);

    openDialog({ kind: "addHub" });
    const view = render(<Dialogs />);
    expect(view.container.textContent).toContain("添加 Hub");

    // 进入扫码后，第一次返回先退出扫码并保留添加 Hub 弹窗
    fireEvent.click(view.getByRole("button", { name: "扫码" }));
    expect(view.getByRole("dialog", { name: "扫码配对" })).toBeTruthy();
    act(() => expect(dispatchBack()).toBe(true));
    expect(view.queryByRole("dialog", { name: "扫码配对" })).toBeNull();
    expect(view.container.textContent).toContain("添加 Hub");
    expect(useMesh.getState().dialog).toEqual({ kind: "addHub" });

    // 空提交就地报错且不弹 Toast
    fireEvent.click(view.getByRole("button", { name: "连接" }));
    expect(view.getByRole("alert").textContent).toBe("请输入配对码");
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 填写配对码正常提交并关闭弹窗
    fireEvent.change(view.getByPlaceholderText(/ma1-/), { target: { value: "ma1-test-code" } });
    fireEvent.click(view.getByRole("button", { name: "连接" }));
    await waitFor(() => expect(addHubSpy).toHaveBeenCalledWith("ma1-test-code"));
    expect(useMesh.getState().dialog).toBeNull();

    // 再次打开弹窗并按返回应直接关闭
    act(() => openDialog({ kind: "addHub" }));
    expect(view.container.textContent).toContain("添加 Hub");
    act(() => expect(dispatchBack()).toBe(true));
    expect(useMesh.getState().dialog).toBeNull();
  });

  it("模拟桥创建会话忽略旧编组字段，保留空协议占位且不阻断正常创建", async () => {
    const bridge = createMockBridge();
    await bridge.connect(MOCK_HUB_ID);

    const reply = await bridge.invoke(MOCK_HUB_ID, {
      type: "create_session",
      provider: "cursor",
      model: "grok-4.7",
      effort: null,
      fast: false,
      thinking: false,
      cwd: null,
      title: null,
      permission: "auto",
      roster: {
        silent_wake_minutes: 15,
        rows: [
          {
            id: "r1",
            provider: "cursor",
            model: "grok-4.7",
            effort: null,
            fast: false,
            thinking: false,
            permission: null,
            count: 2,
          },
        ],
      },
    });
    expect(reply.type).toBe("session");
    if (reply.type === "session") {
      expect(reply.roster).toEqual({ rows: [], silent_wake_minutes: 0 });
    }
  });
});

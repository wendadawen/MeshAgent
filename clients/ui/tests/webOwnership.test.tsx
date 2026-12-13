// 网页观察、已有页面选择、窄屏输入与跨会话/跨 Hub/断线隔离回归测试。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import type { CdpTargetInfo, Command } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import { selectTab, syncWebTabs, webTabIdForTarget } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import { WebStage } from "../src/views/workspace/WebStage";
import { WebTab } from "../src/views/workspace/WebTab";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeTarget(id: string, title: string, url: string): CdpTargetInfo {
  return { id, title, url, ws_url: `ws://127.0.0.1:9222/devtools/page/${id}` };
}

function emitFrame(sessionId: string, tabId: string, url: string, b64 = "iVBORw0KGgo=") {
  emitWorkspaceEvent({
    seq: 0,
    ts: Date.now(),
    session_id: sessionId,
    event: {
      type: "web_screencast_frame",
      tab_id: tabId,
      target_url: url,
      title: url,
      image_base64: b64,
      width: 800,
      height: 600,
    },
  });
}

describe("WebTab 观察接管与会话/Hub/断线隔离", () => {
  let stopConnection: (() => void) | null = null;
  let bridge: ReturnType<typeof createMockBridge>;
  let baseSession: Session;

  beforeEach(async () => {
    useMesh.setState({ panels: {}, mode: "chat", toasts: [] });
    bridge = createMockBridge();
    stopConnection = startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(0);
    });
    baseSession = useMesh.getState().sessions[0]!;
  });

  afterEach(() => {
    cleanup();
    stopConnection?.();
    stopConnection = null;
    vi.restoreAllMocks();
  });

  it("支持地址栏导航、多标签切换接管与窄屏输入，移除冗余下拉/正文/宽屏按钮", async () => {
    Object.defineProperty(bridge, "capabilities", {
      value: { ...bridge.capabilities, hasHardwareKeyboard: false },
      configurable: true,
    });
    const rawInvoke = bridge.invoke.bind(bridge);
    const cmds: Command[] = [];
    const attachedIds: string[] = [];
    vi.spyOn(bridge, "invoke").mockImplementation(async (hubId, command) => {
      cmds.push(command);
      if (command.type === "web_cdp_attach") attachedIds.push(command.tab_id);
      return rawInvoke(hubId, command);
    });

    const t1 = makeTarget("page-1", "仪表盘", "https://dash.example.com/overview");
    const t2 = makeTarget("page-2", "登录页", "https://auth.example.com/login");
    syncWebTabs(baseSession.id, 9222, [t1, t2], t1.id);

    const view = render(<WebTab session={baseSession} />);
    await waitFor(() => expect(attachedIds).toHaveLength(1));
    expect(view.queryByRole("button", { name: /已打开页面/ })).toBeNull();
    expect(view.queryByTitle(/提取页面正文/)).toBeNull();
    expect(view.queryByTitle(/桌面宽屏/)).toBeNull();

    // 在地址栏输入域名后回车，自动补全 https:// 并导航当前目标。
    const addr = view.getByPlaceholderText("输入网址后按回车…") as HTMLInputElement;
    expect(addr.value).toBe("https://dash.example.com/overview");
    fireEvent.focus(addr);
    fireEvent.change(addr, { target: { value: "mesh.example.com/app" } });
    fireEvent.keyDown(addr, { key: "Enter" });
    await waitFor(() => {
      expect(cmds).toContainEqual({
        type: "web_cdp_navigate",
        tab_id: attachedIds[0],
        action: { kind: "goto", url: "https://mesh.example.com/app" },
      });
    });

    // 通过工作区标签切换至第二页，应释放旧附着并切到新目标。
    act(() => selectTab(baseSession.id, webTabIdForTarget(t2.id)));
    await waitFor(() => expect(attachedIds).toHaveLength(2));
    const [tab1, tab2] = attachedIds;
    expect(cmds).toContainEqual({ type: "web_cdp_detach", tab_id: tab1 });

    // 新页面收帧后，画布点击与窄屏键盘输入只控制第二页。
    act(() => emitFrame(baseSession.id, tab2!, t2.url));
    const canvas = await view.findByLabelText("浏览器实况");
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 400, 300));
    fireEvent.pointerDown(canvas, {
      pointerId: 1,
      pointerType: "mouse",
      button: 0,
      clientX: 200,
      clientY: 150,
    });
    fireEvent.click(view.getByTitle("输入键盘"));
    const input = view.getByPlaceholderText("输入文字到页面焦点…");
    fireEvent.change(input, { target: { value: "otp-42" } });
    fireEvent.click(view.getByRole("button", { name: "输入" }));

    await waitFor(() => {
      expect(cmds).toContainEqual(
        expect.objectContaining({
          type: "web_cdp_input",
          tab_id: tab2,
          input: { kind: "text", text: "otp-42" },
        }),
      );
    });
    expect(cmds.filter((c) => c.type === "web_cdp_input" && c.tab_id === tab1)).toHaveLength(0);
  });

  it("切换会话时清理旧画面、旧地址与迟到回包，且不能误控制上一会话", async () => {
    const sessA: Session = { ...baseSession, id: "sess-a", title: "会话 A", parent_id: null };
    const sessB: Session = { ...baseSession, id: "sess-b", title: "会话 B", parent_id: null };
    useMesh.setState({ sessions: [sessA, sessB] });
    const targetA = makeTarget("t-a", "页面 A", "https://a.example.com/");
    const targetB = makeTarget("t-b", "页面 B", "https://b.example.com/");
    syncWebTabs(sessA.id, 9222, [targetA], targetA.id);
    syncWebTabs(sessB.id, 9222, [targetB], targetB.id);

    const rawInvoke = bridge.invoke.bind(bridge);
    const cmds: Command[] = [];
    const bySession = new Map<string, string>();
    vi.spyOn(bridge, "invoke").mockImplementation(async (hubId, command) => {
      cmds.push(command);
      if (command.type === "web_cdp_attach") bySession.set(command.session_id, command.tab_id);
      return rawInvoke(hubId, command);
    });

    const view = render(<WebTab session={sessA} />);
    await waitFor(() => expect(bySession.get(sessA.id)).toBeTruthy());
    const tabA = bySession.get(sessA.id)!;

    act(() => emitFrame(sessA.id, tabA, "https://a.example.com/secret"));
    await view.findByLabelText("浏览器实况");
    expect((view.getByPlaceholderText("输入网址后按回车…") as HTMLInputElement).value).toBe(
      "https://a.example.com/secret",
    );

    // 切到会话 B：旧画面、旧地址与附着句柄立刻清理。
    view.rerender(<WebTab session={sessB} />);
    await waitFor(() => expect(bySession.get(sessB.id)).toBeTruthy());
    const tabB = bySession.get(sessB.id)!;
    expect(view.queryByLabelText("浏览器实况")).toBeNull();
    expect(cmds).toContainEqual({ type: "web_cdp_detach", tab_id: tabA });

    // 会话 A 迟到的帧和失败事件均不得污染会话 B。
    await act(async () => {
      emitFrame(sessA.id, tabA, "https://a.example.com/late");
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: sessA.id,
        event: { type: "web_preview_failed", tab_id: tabA, detail: "旧会话失败" },
      });
    });
    expect(view.queryByLabelText("浏览器实况")).toBeNull();
    expect(view.queryByText("旧会话失败")).toBeNull();
    expect((view.getByPlaceholderText("输入网址后按回车…") as HTMLInputElement).value).toBe(
      "https://b.example.com/",
    );

    // 会话 B 收到画面后的交互只发往 tabB，绝不触及 tabA。
    act(() => emitFrame(sessB.id, tabB, "https://b.example.com/"));
    const canvasB = await view.findByLabelText("浏览器实况");
    vi.spyOn(canvasB, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 400, 300));
    fireEvent.pointerDown(canvasB, {
      pointerId: 2,
      pointerType: "mouse",
      button: 0,
      clientX: 80,
      clientY: 60,
    });
    await waitFor(() => {
      expect(cmds).toContainEqual(expect.objectContaining({ type: "web_cdp_input", tab_id: tabB }));
    });
    expect(cmds.filter((c) => c.type === "web_cdp_input" && c.tab_id === tabA)).toHaveLength(0);
  });

  it("断线和切换 Hub 时清理旧状态、停止控制，且不向新 Hub 误发旧 detach", async () => {
    const rawInvoke = bridge.invoke.bind(bridge);
    const invocations: Array<{ hubId: string; command: Command }> = [];
    const slowAttach = deferred<void>();
    let firstAttach = true;
    let tabHub1 = "";
    vi.spyOn(bridge, "invoke").mockImplementation(async (hubId, command) => {
      invocations.push({ hubId, command });
      if (command.type === "web_cdp_attach" && firstAttach) {
        firstAttach = false;
        tabHub1 = command.tab_id;
        await slowAttach.promise;
      }
      return rawInvoke(hubId, command);
    });

    const target = makeTarget("shared-id", "页面", "https://hub1.example.com/");
    syncWebTabs(baseSession.id, 9222, [target], target.id);
    const view = render(<WebTab session={baseSession} />);
    await waitFor(() => expect(tabHub1).toBeTruthy());

    // 在途 attach 未完成时直接切换 Hub，随后旧 attach 迟到完成，不得向 hub-2 发送旧 detach 或附着。
    act(() => {
      useMesh.setState({
        hubId: "hub-2",
        connection: {
          state: "connected",
          server: {
            node_id: "hub-2",
            name: "Hub 2",
            version: "1",
            platform: "macos",
            data_dir: "/tmp/hub2",
            log_path: "/tmp/hub2/hub.log",
          },
          latestSeq: 1,
          latencyMs: 5,
          via: "lan",
        },
      });
    });
    await act(async () => {
      slowAttach.resolve();
    });
    expect(
      invocations.filter(
        (item) =>
          item.hubId === "hub-2" &&
          item.command.type === "web_cdp_detach" &&
          item.command.tab_id === tabHub1,
      ),
    ).toHaveLength(0);

    // Hub 2 建立新附着后断线：画面立即清空，断线期间迟到帧被丢弃。
    const tabHub2 = invocations.find(
      (i) => i.hubId === "hub-2" && i.command.type === "web_cdp_attach",
    )?.command;
    expect(tabHub2 && tabHub2.type === "web_cdp_attach").toBe(true);
    const tab2Id = tabHub2 && tabHub2.type === "web_cdp_attach" ? tabHub2.tab_id : "";
    act(() => emitFrame(baseSession.id, tab2Id, "https://hub2.example.com/"));
    await view.findByLabelText("浏览器实况");

    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    expect(view.queryByLabelText("浏览器实况")).toBeNull();
    expect(view.getByText("连接已断开，重连后恢复页面")).toBeTruthy();

    act(() => emitFrame(baseSession.id, tab2Id, "https://hub2.example.com/late"));
    expect(view.queryByLabelText("浏览器实况")).toBeNull();
  });

  it("WebStage 切走上下文后作废在途剪切回包与滚轮帧，不再向旧页面发输入", async () => {
    const cutText = deferred<string>();
    const extractSpy = vi
      .spyOn(workspace, "extractCdpText")
      .mockImplementation(() => cutText.promise);
    const inputSpy = vi.spyOn(workspace, "sendCdpInput").mockResolvedValue(undefined);
    let rafCallback: FrameRequestCallback | null = null;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallback = cb;
      return 1;
    });
    const cancelRaf = vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {
      rafCallback = null;
    });

    const stageRef = { current: null };
    const attachedTabRef: { current: string | null } = { current: "old-tab" };
    const view = render(
      <WebStage
        stageRef={stageRef}
        attachedTabRef={attachedTabRef}
        frameSrc="data:image/png;base64,iVBORw0KGgo="
        frameSize={{ width: 800, height: 600 }}
        scopeKey="hub-1:sess-a:t-a:1"
      />,
    );
    const canvas = view.getByLabelText("浏览器实况");
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 400, 300));

    // 触发滚轮 rAF 和 Cmd+X 挂起提取。
    fireEvent.wheel(canvas, { clientX: 100, clientY: 100, deltaY: 120 });
    const ime = view.container.querySelector("input")!;
    fireEvent.keyDown(ime, { key: "x", metaKey: true });
    expect(extractSpy).toHaveBeenCalledWith("old-tab", true);

    // 立即切换会话并切走附着句柄。
    attachedTabRef.current = "new-tab";
    view.rerender(
      <WebStage
        stageRef={stageRef}
        attachedTabRef={attachedTabRef}
        frameSrc={null}
        frameSize={{ width: 800, height: 600 }}
        scopeKey="hub-1:sess-b:t-b:1"
      />,
    );
    expect(cancelRaf).toHaveBeenCalled();

    await act(async () => {
      cutText.resolve("旧页面选中文本");
      rafCallback?.(16);
    });
    expect(inputSpy).not.toHaveBeenCalled();
  });
});

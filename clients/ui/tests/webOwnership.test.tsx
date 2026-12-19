// 网页观察、已有页面选择、窄屏输入与跨会话/跨 Hub/断线隔离回归测试。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import type { CdpTargetInfo, Command } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import {
  bumpWebSyncGen,
  getWebSyncGen,
  selectTab,
  syncWebTabs,
  webTabIdForTarget,
} from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import * as viewport from "../src/views/workspace/webViewport";
import { WebStage } from "../src/views/workspace/WebStage";
import { WebTab, closeSessionWebBrowser } from "../src/views/workspace/WebTab";
import { Workspace } from "../src/views/workspace/Workspace";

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

function BoundWebTab(props: { session: Session }) {
  const tabs = useMesh((s) => s.panels[props.session.id]?.tabs);
  const activeId = useMesh((s) => s.panels[props.session.id]?.tab);
  const tab = tabs?.find((t) => t.id === activeId) ?? tabs?.[0];
  return tab ? <WebTab session={props.session} tab={tab} /> : null;
}

describe("WebTab 观察接管与会话/Hub/断线隔离", () => {
  let stopConnection: (() => void) | null = null;
  let bridge: ReturnType<typeof createMockBridge>;
  let baseSession: Session;

  beforeEach(async () => {
    vi.stubGlobal(
      "Image",
      class {
        decode() {
          return Promise.resolve();
        }
      },
    );
    vi.spyOn(viewport, "paintStageCanvas").mockImplementation((_canvas, _img, zoom) => zoom);
    vi.spyOn(viewport, "clearStageCanvas").mockImplementation(() => undefined);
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
    vi.unstubAllGlobals();
  });

  it("支持多标签切换接管与窄屏键盘输入，且只控制当前激活目标", async () => {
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

    const view = render(<BoundWebTab session={baseSession} />);
    await waitFor(() => expect(attachedIds).toHaveLength(1));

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
    const hubId = useMesh.getState().hubId!;
    const createSess = async (title: string): Promise<Session> => {
      const reply = await bridge.invoke(hubId, {
        type: "create_session",
        provider: "mock",
        cwd: baseSession.cwd,
        title,
        permission: null,
        model: null,
        effort: null,
        fast: false,
        thinking: false,
      });
      if (reply.type !== "session") throw new Error("expected session reply");
      const { type: _type, ...session } = reply;
      return session;
    };
    const sessA = await createSess("会话 A");
    const sessB = await createSess("会话 B");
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

    const view = render(<BoundWebTab session={sessA} />);
    await waitFor(() => expect(bySession.get(sessA.id)).toBeTruthy());
    const tabA = bySession.get(sessA.id)!;

    act(() => emitFrame(sessA.id, tabA, "https://a.example.com/secret"));
    await view.findByLabelText("浏览器实况");
    expect((view.getByPlaceholderText("输入网址后按回车…") as HTMLInputElement).value).toBe(
      "https://a.example.com/secret",
    );

    // 切到会话 B：旧画面、旧地址与附着句柄立刻清理。
    view.rerender(<BoundWebTab session={sessB} />);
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
    const view = render(<BoundWebTab session={baseSession} />);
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
          link: null,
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

  it("排队导航失败后保留附着句柄，刷新复用且卸载正常回收", async () => {
    const target = makeTarget("queued", "初始页", "https://a.example.com/");
    syncWebTabs(baseSession.id, 9222, [target], target.id);
    const gate = deferred<void>();
    const attach = vi.spyOn(workspace, "attachCdp").mockImplementation(() => gate.promise);
    const detach = vi.spyOn(workspace, "detachCdp").mockResolvedValue(undefined);
    const navigate = vi
      .spyOn(workspace, "navigateCdp")
      .mockRejectedValueOnce(new Error("无效网址"))
      .mockResolvedValue(undefined);
    const view = render(<BoundWebTab session={baseSession} />);
    await waitFor(() => expect(attach).toHaveBeenCalledOnce());
    const id = attach.mock.calls[0]![1];
    const address = view.getByLabelText("网址");
    fireEvent.change(address, { target: { value: "https://new.example.com/" } });
    fireEvent.keyDown(address, { key: "Enter" });
    await act(async () => gate.resolve());
    expect(navigate).toHaveBeenCalledWith(id, { kind: "goto", url: "https://new.example.com/" });
    fireEvent.click(view.getByTitle("刷新"));
    await waitFor(() => expect(navigate).toHaveBeenCalledWith(id, { kind: "reload" }));
    expect(attach).toHaveBeenCalledOnce();
    expect(detach).not.toHaveBeenCalled();
    view.unmount();
    expect(detach).toHaveBeenCalledWith(id);
  });

  it("已解码但暂不可绘制的帧不误断连接", async () => {
    const target = makeTarget("unpainted", "坏帧", "https://bad.example.com/");
    syncWebTabs(baseSession.id, 9222, [target], target.id);
    vi.mocked(viewport.paintStageCanvas).mockReturnValue(null);
    const attach = vi.spyOn(workspace, "attachCdp").mockResolvedValue(undefined);
    const detach = vi.spyOn(workspace, "detachCdp").mockResolvedValue(undefined);
    vi.useFakeTimers();
    try {
      const view = render(<BoundWebTab session={baseSession} />);
      await act(async () => vi.advanceTimersByTimeAsync(0).then(() => undefined));
      const id = attach.mock.calls[0]![1];
      await act(async () => emitFrame(baseSession.id, id, target.url));
      expect(view.queryByLabelText("浏览器实况")).toBeNull();
      await act(async () => vi.advanceTimersByTimeAsync(12000).then(() => undefined));
      expect(detach).not.toHaveBeenCalled();
      expect(view.queryByRole("alert")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("剪切必须等非空选区成功写入本地剪贴板", async () => {
    vi.stubGlobal("ClipboardItem", undefined);
    const gate = deferred<boolean>();
    const write = vi
      .fn()
      .mockResolvedValueOnce(false)
      .mockImplementationOnce(() => gate.promise);
    Object.defineProperty(bridge, "writeClipboard", { value: write, configurable: true });
    vi.spyOn(workspace, "extractCdpSelection")
      .mockRejectedValueOnce(new Error("提取失败"))
      .mockResolvedValueOnce("")
      .mockResolvedValue("选区");
    const input = vi.spyOn(workspace, "sendCdpInput").mockResolvedValue(undefined);
    const view = render(
      <WebStage
        stageRef={{ current: null }}
        attachedTabRef={{ current: "tab" }}
        frameSinkRef={{ current: null }}
      />,
    );
    const ime = view.baseElement.querySelector("input")!;
    const cut = () =>
      act(async () => {
        fireEvent.keyDown(ime, { key: "x", ctrlKey: true });
      });
    await cut();
    await cut();
    expect(write).not.toHaveBeenCalled();
    await cut();
    expect(write).toHaveBeenCalledWith("选区");
    expect(input).not.toHaveBeenCalled();
    await cut();
    expect(input).not.toHaveBeenCalled();
    await act(async () => gate.resolve(true));
    expect(input).toHaveBeenCalledExactlyOnceWith("tab", {
      kind: "shortcut",
      key: "x",
      modifiers: 2,
    });
  });

  it("剪贴板确认时标签已切走，不向新旧标签发送剪切", async () => {
    const gate = deferred<boolean>();
    const write = vi.fn(() => gate.promise);
    vi.stubGlobal("ClipboardItem", undefined);
    Object.defineProperty(bridge, "writeClipboard", { value: write, configurable: true });
    vi.spyOn(workspace, "extractCdpSelection").mockResolvedValue("文本");
    const input = vi.spyOn(workspace, "sendCdpInput").mockResolvedValue(undefined);
    const attachedTabRef = { current: "tab-a" };
    const view = render(
      <WebStage
        stageRef={{ current: null }}
        attachedTabRef={attachedTabRef}
        frameSinkRef={{ current: null }}
      />,
    );
    await act(async () => {
      fireEvent.keyDown(view.baseElement.querySelector("input")!, { key: "x", metaKey: true });
    });
    expect(write).toHaveBeenCalledWith("文本");
    attachedTabRef.current = "tab-b";
    await act(async () => gate.resolve(true));
    expect(input).not.toHaveBeenCalled();
  });

  it("WebStage 切走上下文后作废在途剪切回包与滚轮帧，不再向旧页面发输入", async () => {
    const cutText = deferred<string>();
    const extractSpy = vi
      .spyOn(workspace, "extractCdpSelection")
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
    const frameSinkRef: { current: viewport.StageFrameSink | null } = { current: null };
    const view = render(
      <WebStage
        stageRef={stageRef}
        attachedTabRef={attachedTabRef}
        frameSinkRef={frameSinkRef}
        scopeKey="hub-1:sess-a:t-a:1"
      />,
    );
    await act(async () =>
      frameSinkRef.current?.({
        src: "data:image/png;base64,iVBORw0KGgo=",
        width: 800,
        height: 600,
      }),
    );
    const canvas = view.getByLabelText("浏览器实况");
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 400, 300));

    // 触发滚轮 rAF 和 Cmd+X 挂起提取。
    fireEvent.wheel(canvas, { clientX: 100, clientY: 100, deltaY: 120 });
    const ime = view.baseElement.querySelector("input")!;
    fireEvent.keyDown(ime, { key: "x", metaKey: true });
    expect(extractSpy).toHaveBeenCalledWith("old-tab");

    // 立即切换会话并切走附着句柄。
    attachedTabRef.current = "new-tab";
    view.rerender(
      <WebStage
        stageRef={stageRef}
        attachedTabRef={attachedTabRef}
        frameSinkRef={frameSinkRef}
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

  it("handleNewWebTab 锁定 startGen 防关闭后复活、合并并发标签且创建期间禁用关闭全部按钮", async () => {
    const session = useMesh.getState().sessions[0]!;
    const tExisting = makeTarget("t-existing", "已有页", "https://existing.example.com/");
    const tCreated = makeTarget("t-created", "新建页", "https://created.example.com/");
    const createD = deferred<CdpTargetInfo>();

    vi.spyOn(workspace, "getWebBrowserStatus").mockResolvedValue({
      port: 9222,
      headed: false,
      targets: [],
    });
    vi.spyOn(workspace, "ensureWebBrowser").mockResolvedValue({
      port: 9222,
      headed: false,
      targets: [],
    });
    vi.spyOn(workspace, "listCdpTargets")
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce([])
      .mockResolvedValue([tCreated]);
    vi.spyOn(workspace, "createWebTab").mockReturnValue(createD.promise);

    useMesh.setState({
      activeId: session.id,
      mode: "chat",
      panels: {
        [session.id]: { open: true, tab: "files", tabs: [] },
      },
    });
    const view = render(<Workspace narrow={false} />);
    await waitFor(() => expect(workspace.getWebBrowserStatus).toHaveBeenCalled());

    // 1. 首建标签期间并发同步入已有页，createWebTab 返回后应合并而非覆盖。
    fireEvent.click(view.getByTitle("新建网页标签"));
    await waitFor(() => expect(workspace.createWebTab).toHaveBeenCalledTimes(1));
    act(() => {
      syncWebTabs(session.id, 9222, [tExisting], tExisting.id);
    });
    // creatingWeb 期间「关闭全部网页并退出浏览器」按钮必须禁用。
    const closeAllBtn = view.getByTitle("关闭全部网页并退出浏览器") as HTMLButtonElement;
    expect(closeAllBtn.disabled).toBe(true);

    await act(async () => {
      createD.resolve(tCreated);
      await createD.promise;
    });
    await waitFor(() => {
      const ids = (useMesh.getState().panels[session.id]?.tabs ?? []).map((t) => t.cdpTarget?.id);
      expect(ids).toContain("t-existing");
      expect(ids).toContain("t-created");
    });

    // 2. 新建标签在途时若收到关闭/递增代际，迟到的 createWebTab 回包不得复活网页标签。
    const staleCreate = deferred<CdpTargetInfo>();
    vi.spyOn(workspace, "createWebTab").mockReturnValueOnce(staleCreate.promise);
    fireEvent.click(view.getByTitle("新建网页标签"));
    await waitFor(() => expect(workspace.createWebTab).toHaveBeenCalledTimes(2));
    const genBefore = getWebSyncGen(session.id);
    act(() => {
      bumpWebSyncGen(session.id);
      syncWebTabs(session.id, 0, []);
    });
    expect(getWebSyncGen(session.id)).toBe(genBefore + 1);
    await act(async () => {
      staleCreate.resolve(makeTarget("t-zombie", "僵尸页", "https://zombie.example.com/"));
      await staleCreate.promise;
    });
    expect(useMesh.getState().panels[session.id]?.tabs).toEqual([]);

    // 3. closeSessionWebBrowser 统一递增代际、立即清空顶栏并通知后端关闭。
    const closeSpy = vi.spyOn(workspace, "closeWebBrowser").mockResolvedValue();
    syncWebTabs(session.id, 9222, [tCreated], tCreated.id);
    const genBeforeClose = getWebSyncGen(session.id);
    await closeSessionWebBrowser(session.id);
    expect(getWebSyncGen(session.id)).toBe(genBeforeClose + 1);
    expect(useMesh.getState().panels[session.id]?.tabs).toEqual([]);
    expect(closeSpy).toHaveBeenCalledWith(session.id);
  });
});

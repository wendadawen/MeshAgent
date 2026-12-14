// 会话重新进入、视口调整与异步解码的网页画布回归测试。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import type { Command } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { PanelTabItem } from "../src/state/types";
import { WebStage } from "../src/views/workspace/WebStage";
import { WebTab } from "../src/views/workspace/WebTab";
import { createContinuousInputQueue } from "../src/views/workspace/webViewport";

describe("网页视口恢复", () => {
  let stopConnection: (() => void) | undefined;

  afterEach(() => {
    cleanup();
    stopConnection?.();
    stopConnection = undefined;
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("连接完成后补同步最终视口，调整期间的最新尺寸不会丢失", async () => {
    const bridge = createMockBridge();
    const invoke = bridge.invoke.bind(bridge);
    const received = vi.fn<(command: Command) => void>();
    let finishAttach: () => void = () => {};
    let finishResize: () => void = () => {};
    const attachGate = new Promise<void>((resolve) => {
      finishAttach = resolve;
    });
    const resizeGate = new Promise<void>((resolve) => {
      finishResize = resolve;
    });
    vi.spyOn(bridge, "invoke").mockImplementation(async (hubId, command) => {
      if (command.type === "web_cdp_attach") {
        received(command);
        await attachGate;
      } else if (command.type === "web_cdp_resize") {
        received(command);
        if (command.width === 895) await resizeGate;
      }
      return invoke(hubId, command);
    });
    stopConnection = startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(0);
    });

    let stageWidth = 280;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 0, stageWidth, 900),
    );
    const tab: PanelTabItem = {
      id: "existing-web",
      title: "已有网页",
      cdpPort: 9222,
      cdpTarget: {
        id: "existing-target",
        title: "已有网页",
        url: "https://example.com/",
        ws_url: "ws://127.0.0.1:9222/devtools/page/existing-target",
      },
    };
    render(<WebTab session={useMesh.getState().sessions[0]!} tab={tab} />);
    await waitFor(() => {
      expect(received).toHaveBeenCalledWith(
        expect.objectContaining({ type: "web_cdp_attach", max_width: 320, max_height: 900 }),
      );
    });

    // 连接尚未完成时工作区已经展开，此后没有新的 ResizeObserver 回调。
    stageWidth = 895;
    await act(async () => finishAttach());
    await waitFor(() => {
      expect(received).toHaveBeenCalledWith(
        expect.objectContaining({ type: "web_cdp_resize", width: 895, height: 900 }),
      );
    });
    // 上一次调整仍在等待确认时，尺寸再次改变。
    stageWidth = 960;
    await act(async () => finishResize());
    await waitFor(() => {
      expect(received).toHaveBeenCalledWith(
        expect.objectContaining({ type: "web_cdp_resize", width: 960, height: 900 }),
      );
    });
  });

  it("等待新画面解码时继续使用上一帧的逻辑尺寸", async () => {
    const decoders: Array<() => void> = [];
    class DeferredImage {
      decoding = "async";
      src = "";
      decode() {
        return new Promise<void>((resolve) => decoders.push(resolve));
      }
    }
    vi.stubGlobal("Image", DeferredImage);
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
    const stageRef = { current: null };
    const attachedTabRef = { current: null };
    const view = render(
      <WebStage
        stageRef={stageRef}
        attachedTabRef={attachedTabRef}
        frameSrc="data:image/png;base64,old"
        frameSize={{ width: 320, height: 900 }}
      />,
    );
    const canvas = view.getByLabelText("浏览器实况");
    await act(async () => decoders.shift()?.());
    expect(canvas.style.getPropertyValue("--frame-w")).toBe("320");
    expect(canvas.style.getPropertyValue("--frame-h")).toBe("900");

    view.rerender(
      <WebStage
        stageRef={stageRef}
        attachedTabRef={attachedTabRef}
        frameSrc="data:image/png;base64,new"
        frameSize={{ width: 895, height: 920 }}
      />,
    );
    expect(canvas.style.getPropertyValue("--frame-w")).toBe("320");
    expect(canvas.style.getPropertyValue("--frame-h")).toBe("900");
    await act(async () => decoders.shift()?.());
    expect(canvas.style.getPropertyValue("--frame-w")).toBe("895");
    expect(canvas.style.getPropertyValue("--frame-h")).toBe("920");
  });

  it("网页附着失败时显示准确错误并允许重新连接", async () => {
    const bridge = createMockBridge();
    const invoke = bridge.invoke.bind(bridge);
    let attempts = 0;
    const refresh = vi.fn();
    vi.spyOn(bridge, "invoke").mockImplementation(async (hubId, command) => {
      if (command.type === "web_cdp_attach" && ++attempts === 1) {
        throw { code: "browser_connection", detail: "HTTP 500" };
      }
      if (command.type === "web_cdp_targets") refresh();
      return invoke(hubId, command);
    });
    stopConnection = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    const view = render(
      <WebTab
        session={useMesh.getState().sessions[0]!}
        tab={{
          id: "test-web",
          title: "测试网页",
          cdpPort: 9222,
          cdpTarget: {
            id: "target-a",
            title: "测试网页",
            url: "https://example.com/",
            ws_url: "ws://127.0.0.1:9222/devtools/page/target-a",
          },
        }}
      />,
    );
    await view.findByText(/网页连接失败/);
    await waitFor(() => expect(refresh).toHaveBeenCalled());
    expect(attempts).toBe(1);
    fireEvent.click(view.getByText("重试连接"));
    await waitFor(() => expect(attempts).toBe(2));
    await waitFor(() => expect(view.queryByText(/网页连接失败/)).toBeNull());
  });

  it("连续滚轮与指针移动在上一笔 RPC 在途期间自动合并，绝不堆叠并发请求", async () => {
    const sent: Array<{ tabId: string; input: unknown }> = [];
    const gates: Array<() => void> = [];
    const queue = createContinuousInputQueue(
      (tabId, input) =>
        new Promise<void>((resolve) => {
          sent.push({ tabId, input });
          gates.push(resolve);
        }),
    );

    queue.pushWheel("tab-1", 10, 20, 0, 100);
    queue.pushWheel("tab-1", 10, 30, 5, 80);
    queue.pushWheel("tab-1", 10, 40, -2, 60);
    // 第 1 笔在途时，后续两笔累计成 1 笔待发，不会同时发出 3 个并发 RPC。
    expect(sent).toHaveLength(1);
    expect(sent[0]?.input).toMatchObject({ kind: "wheel", delta_x: 0, delta_y: 100 });

    gates.shift()?.();
    await waitFor(() => expect(sent).toHaveLength(2));
    expect(sent[1]?.input).toMatchObject({ kind: "wheel", x: 10, y: 40, delta_x: 3, delta_y: 140 });
  });
});

describe("网页地址导航与错误恢复", () => {
  let stop: (() => void) | undefined;
  afterEach(() => {
    cleanup();
    stop?.();
    stop = undefined;
    vi.restoreAllMocks();
  });

  it("收到预览失败事件后展示错误提示并支持点击重试重新附着", async () => {
    const bridge = createMockBridge();
    const external = vi.spyOn(bridge, "openExternal").mockResolvedValue(undefined);
    const invoke = bridge.invoke.bind(bridge);
    let attached = "";
    bridge.invoke = async (hubId, command) => {
      if (command.type === "web_cdp_attach") attached = command.tab_id;
      return invoke(hubId, command);
    };
    stop = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    const session = useMesh.getState().sessions[0]!;
    const tab: PanelTabItem = {
      id: "web",
      title: "页面",
      cdpPort: 9222,
      cdpTarget: {
        id: "t",
        title: "页面",
        url: "https://example.com/docs",
        ws_url: "ws://127.0.0.1:9222/devtools/page/t",
      },
    };
    const view = render(<WebTab session={session} tab={tab} />);
    await waitFor(() => expect(attached).toBeTruthy());

    const { emitWorkspaceEvent } = await import("../src/state/workspaceEvents");
    act(() =>
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_preview_failed",
          tab_id: attached,
          detail: "当前网页未返回画面，请重试连接",
        },
      }),
    );
    expect(external).not.toHaveBeenCalled();
    const previous = attached;
    fireEvent.click(view.getByText("重试连接"));
    await waitFor(() => expect(attached).not.toBe(previous));
  });
});

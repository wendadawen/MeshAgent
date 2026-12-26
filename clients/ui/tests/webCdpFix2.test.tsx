// 第二轮修复回归测试（Cluster 2）：Web CDP URL 校验、同源锁、去重 detach、回滚与浮层 FIFO/Esc/ARIA/光斑 NaN 防护。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Dialog } from "../src/components/overlays";
import { BACK_PRIORITY, dispatchBack, registerBackHandler } from "../src/state/back";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import { paintAiCursorPulse } from "../src/views/workspace/webFrameDecoder";
import { WebOverlayDialogs } from "../src/views/workspace/WebOverlayDialogs";
import { WebTab } from "../src/views/workspace/WebTab";
import { matchesNavGoalUrl, normalizeWebUrl } from "../src/views/workspace/webViewport";
import { testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";
import { testWebTarget } from "./fixtures/stubs";

describe("fix2 Cluster 2: webViewport URL 安全与导航同源判定", () => {
  it("V50-582/583/584: 拦截危险协议伪装端口、BiDi/零宽、凭据钓鱼与超长 URL", () => {
    expect(normalizeWebUrl("javascript:123")).toBeNull();
    expect(normalizeWebUrl("data:80")).toBeNull();
    expect(normalizeWebUrl("file:999")).toBeNull();
    expect(normalizeWebUrl("https://example.com/\u202eabc")).toBeNull();
    expect(normalizeWebUrl("https://example.com/\u200babc")).toBeNull();
    expect(normalizeWebUrl("https://trusted.com@evil.com/login")).toBeNull();
    expect(normalizeWebUrl("https://user:pass@example.com/")).toBeNull();
    expect(normalizeWebUrl(`https://example.com/${"a".repeat(2050)}`)).toBeNull();
    expect(normalizeWebUrl("localhost:5173")).toBe("http://localhost:5173");
    expect(normalizeWebUrl("example.com:8443/app")).toBe("https://example.com:8443/app");
  });

  it("V50-585: matchesNavGoalUrl 拒绝同前缀钓鱼域", () => {
    expect(matchesNavGoalUrl("https://example.com.evil.com/phish", "https://example.com")).toBe(
      false,
    );
    expect(matchesNavGoalUrl("https://example.com/login", "https://example.com/")).toBe(true);
    expect(matchesNavGoalUrl("https://example.com/app?tab=2", "https://example.com/app")).toBe(
      true,
    );
  });
});

describe("fix2 Cluster 2: webFrameDecoder NaN 防护", () => {
  it("S2-111 #11: 非有限 rect/frameSize/pulse 坐标时不调用 ctx.arc", () => {
    const arc = vi.fn();
    const canvas = document.createElement("canvas");
    vi.spyOn(canvas, "getContext").mockReturnValue({
      save: vi.fn(),
      restore: vi.fn(),
      beginPath: vi.fn(),
      arc,
      stroke: vi.fn(),
      fill: vi.fn(),
      globalAlpha: 1,
      strokeStyle: "",
      fillStyle: "",
      lineWidth: 1,
    } as unknown as CanvasRenderingContext2D);

    expect(
      paintAiCursorPulse(
        canvas,
        { x: 10, y: 10, action: "click", startedAt: 100 },
        { width: Number.NaN, height: 100 },
        { width: 100, height: 100 },
        120,
      ),
    ).toBe(false);
    expect(
      paintAiCursorPulse(
        canvas,
        { x: 10, y: 10, action: "click", startedAt: 100 },
        { width: 100, height: 100 },
        { width: Number.NaN, height: 100 },
        120,
      ),
    ).toBe(false);
    expect(arc).not.toHaveBeenCalled();
  });
});

describe("fix2 Cluster 2: WebOverlayDialogs Esc/Back/多选 ARIA/Enter 防护", () => {
  afterEach(() => {
    cleanup();
  });

  it("V50-667: 前景 Dialog 打开时 Esc 优先关闭前景 Dialog 而非后台 selectMenu", () => {
    const onCloseSelect = vi.fn();
    const onCloseDialog = vi.fn();
    render(
      <>
        <WebOverlayDialogs
          dialog={null}
          selectMenu={{
            tabId: "t1",
            selectorId: "s1",
            multiple: false,
            options: [{ index: 0, label: "One", value: "1", selected: false, disabled: false }],
          }}
          fileChooser={null}
          onRespondDialog={vi.fn()}
          onSubmitSelect={vi.fn()}
          onCloseSelect={onCloseSelect}
          onSubmitFiles={vi.fn()}
          onCancelFiles={vi.fn()}
        />
        <Dialog title="前景弹窗" onClose={onCloseDialog}>
          内容
        </Dialog>
      </>,
    );
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onCloseDialog).toHaveBeenCalledTimes(1);
    expect(onCloseSelect).not.toHaveBeenCalled();
  });

  it("V50-995: 模态 dialog 返回键优先级为 modal，不穿透底层 modal", () => {
    const lowerModalBack = vi.fn(() => true);
    const off = registerBackHandler(lowerModalBack, BACK_PRIORITY.modal);
    const onRespond = vi.fn();
    try {
      render(
        <WebOverlayDialogs
          dialog={{ tabId: "t1", dialogType: "confirm", message: "确认?", defaultPrompt: "" }}
          selectMenu={null}
          fileChooser={null}
          onRespondDialog={onRespond}
          onSubmitSelect={vi.fn()}
          onCloseSelect={vi.fn()}
          onSubmitFiles={vi.fn()}
          onCancelFiles={vi.fn()}
        />,
      );
      expect(dispatchBack()).toBe(true);
      expect(onRespond).toHaveBeenCalledWith(false);
      expect(lowerModalBack).not.toHaveBeenCalled();
    } finally {
      off();
    }
  });

  it("V50-282 & V50-675: 多选 listbox 语义纯净支持方向键导航；prompt Enter 拦 repeat", () => {
    const onRespond = vi.fn();
    const { rerender, getByRole, getAllByRole, getByLabelText } = render(
      <WebOverlayDialogs
        dialog={null}
        selectMenu={{
          tabId: "t1",
          selectorId: "s1",
          multiple: true,
          options: [
            { index: 0, label: "Alpha", value: "a", selected: false, disabled: false },
            { index: 1, label: "Beta", value: "b", selected: false, disabled: false },
          ],
        }}
        fileChooser={null}
        onRespondDialog={onRespond}
        onSubmitSelect={vi.fn()}
        onCloseSelect={vi.fn()}
        onSubmitFiles={vi.fn()}
        onCancelFiles={vi.fn()}
      />,
    );
    const listbox = getByRole("listbox", { name: "下拉选项" });
    expect(listbox.getAttribute("aria-multiselectable")).toBe("true");
    expect(listbox.querySelector("button:not([role='option'])")).toBeNull();
    const opts = getAllByRole("option");
    opts[0]!.focus();
    fireEvent.keyDown(listbox, { key: "ArrowDown" });
    expect(document.activeElement).toBe(opts[1]);

    rerender(
      <WebOverlayDialogs
        dialog={{ tabId: "t1", dialogType: "prompt", message: "输入", defaultPrompt: "abc" }}
        selectMenu={null}
        fileChooser={null}
        onRespondDialog={onRespond}
        onSubmitSelect={vi.fn()}
        onCloseSelect={vi.fn()}
        onSubmitFiles={vi.fn()}
        onCancelFiles={vi.fn()}
      />,
    );
    const input = getByLabelText("弹窗输入内容");
    fireEvent.keyDown(input, { key: "Enter", repeat: true });
    expect(onRespond).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onRespond).toHaveBeenCalledWith(true, "abc");
  });
});

describe("fix2 Cluster 2: useWebCdpSession / useWebOverlays 会话防护", () => {
  beforeEach(() => {
    resetMeshState({
      hubId: "hub-web",
      connection: testConnectedState("hub-web", "HubWeb"),
      toasts: [],
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
  });

  it("V50-313: attachCdp 挂起时卸载只发送 1 次 detachCdp", async () => {
    const attachDef = deferred<void>();
    vi.spyOn(workspace, "attachCdp").mockReturnValue(attachDef.promise);
    const detachSpy = vi.spyOn(workspace, "detachCdp").mockResolvedValue(undefined);
    vi.spyOn(workspace, "resizeCdp").mockResolvedValue(undefined);

    const session = testSession({ id: "s1" });
    const target = testWebTarget("t1", "Example", "https://example.com");
    const { unmount } = render(
      <WebTab
        session={session}
        tab={{ id: "web-1", title: "Web", cdpTarget: target, cdpPort: 9222 }}
      />,
    );
    await waitFor(() => expect(workspace.attachCdp).toHaveBeenCalledTimes(1));
    unmount();
    await act(async () => {
      attachDef.resolve(undefined);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(detachSpy).toHaveBeenCalledTimes(1);
  });

  it("V50-590/602 & V50-592 & S2-111 #3: 导航失败回滚、非法协议提示、FIFO 弹窗队列", async () => {
    let attachedTabId = "";
    vi.spyOn(workspace, "attachCdp").mockImplementation(async (_sid, tabId) => {
      attachedTabId = tabId;
    });
    vi.spyOn(workspace, "detachCdp").mockResolvedValue(undefined);
    vi.spyOn(workspace, "resizeCdp").mockResolvedValue(undefined);
    vi.spyOn(workspace, "navigateCdp").mockRejectedValue(new Error("nav boom"));
    vi.spyOn(workspace, "handleCdpDialog").mockResolvedValue(undefined);

    const session = testSession({ id: "s1" });
    const target = testWebTarget("t1", "OK", "https://ok.example.com");
    const view = render(
      <WebTab
        session={session}
        tab={{ id: "web-1", title: "Web", cdpTarget: target, cdpPort: 9222 }}
      />,
    );
    await waitFor(() => expect(attachedTabId).not.toBe(""));

    const input = view.getByLabelText("网址") as HTMLInputElement;
    // V50-602: 被拦截协议提示错误 toast 而非静默
    fireEvent.change(input, { target: { value: "file:///etc/passwd" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(useMesh.getState().toasts.some((t) => t.text.includes("http://"))).toBe(true);

    // V50-590: navigateCdp 失败回滚地址栏
    fireEvent.change(input, { target: { value: "https://fail.example.com" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(workspace.navigateCdp).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(input.value).toBe("https://ok.example.com"));

    // S2-111 #3: 并发 JS 弹窗按 FIFO 排队，先到 confirm 不被后到 alert 覆盖
    await act(async () => {
      emitWorkspaceEvent({
        ts: 1,
        session_id: "s1",
        seq: 1,
        event: {
          type: "web_dialog_opening",
          tab_id: attachedTabId,
          dialog_type: "confirm",
          message: "Delete DB?",
          url: "https://ok.example.com",
        },
      });
      emitWorkspaceEvent({
        ts: 2,
        session_id: "s1",
        seq: 2,
        event: {
          type: "web_dialog_opening",
          tab_id: attachedTabId,
          dialog_type: "alert",
          message: "Background notice",
          url: "https://ok.example.com",
        },
      });
    });
    expect(view.getByText("Delete DB?")).toBeTruthy();
    fireEvent.click(view.getByRole("button", { name: "取消" }));
    await waitFor(() => expect(view.getByText("Background notice")).toBeTruthy());
  });

  it("V50-589 & S2-111 #9: attachCdp 失败后清理 pendingNavRef，重试不再执行陈旧跳转", async () => {
    const firstAttach = deferred<void>();
    const attachSpy = vi
      .spyOn(workspace, "attachCdp")
      .mockReturnValueOnce(firstAttach.promise)
      .mockResolvedValueOnce(undefined);
    const navSpy = vi.spyOn(workspace, "navigateCdp").mockResolvedValue(undefined);
    vi.spyOn(workspace, "detachCdp").mockResolvedValue(undefined);
    vi.spyOn(workspace, "resizeCdp").mockResolvedValue(undefined);

    const session = testSession({ id: "s1" });
    const target = testWebTarget("t1", "OK", "https://ok.example.com");
    const view = render(
      <WebTab
        session={session}
        tab={{ id: "web-1", title: "Web", cdpTarget: target, cdpPort: 9222 }}
      />,
    );
    await waitFor(() => expect(attachSpy).toHaveBeenCalledTimes(1));

    // 在首次 attachCdp 挂起期间排队跳转，随后首次 attach 失败
    const input = view.getByLabelText("网址") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "https://stale.example.com" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await act(async () => {
      firstAttach.reject(new Error("attach fail"));
      await Promise.resolve();
      await Promise.resolve();
    });
    const retryBtn = await view.findByRole("button", { name: "重试连接" });
    fireEvent.click(retryBtn);
    await waitFor(() => expect(attachSpy).toHaveBeenCalledTimes(2));
    expect(navSpy).not.toHaveBeenCalled();
  });

  it("V50-592: web_agent_pointer 缺 session_id 或 target_id 时不跨会话/跨标签串台", async () => {
    const { renderHook } = await import("@testing-library/react");
    const { useWebOverlays } = await import("../src/views/workspace/useWebOverlays");
    const sink = vi.fn();
    const { result } = renderHook(() =>
      useWebOverlays({
        sessionId: "s1",
        rootOwnerId: "s1",
        connected: true,
        hubId: "hub-web",
        attachedTabRef: { current: "tab-1" },
        targetId: "t1",
        agentPointerSinkRef: { current: sink },
      }),
    );
    result.current.handleOverlayEvent({
      ts: 1,
      session_id: null,
      seq: 1,
      event: {
        type: "web_agent_pointer",
        tab_id: "tab-1",
        target_id: "t1",
        x: 1,
        y: 2,
        action: "click",
      },
    });
    result.current.handleOverlayEvent({
      ts: 2,
      session_id: "s1",
      seq: 2,
      event: {
        type: "web_agent_pointer",
        tab_id: "tab-1",
        target_id: "",
        x: 1,
        y: 2,
        action: "click",
      },
    });
    expect(sink).not.toHaveBeenCalled();
    result.current.handleOverlayEvent({
      ts: 3,
      session_id: "s1",
      seq: 3,
      event: {
        type: "web_agent_pointer",
        tab_id: "tab-1",
        target_id: "t1",
        x: 10,
        y: 20,
        action: "click",
      },
    });
    expect(sink).toHaveBeenCalledTimes(1);
  });
});

// Phase 5-D1 网页实况升级单测：人机控制锁切换、弹窗/<select>/文件选择代理、离屏解码回落与 AI 光标波纹。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Command } from "../src/protocol";
import { dispatchBack } from "../src/state/back";
import { useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import { syncWebTabs } from "../src/state/ui";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import {
  AI_CURSOR_DURATION_MS,
  decodeStageFrame,
  disposeStageImage,
  paintAiCursorPulse,
} from "../src/views/workspace/webFrameDecoder";
import { WebTab } from "../src/views/workspace/WebTab";
import { bootMockBridge, stubWebStage, testWebTarget as makeTarget } from "./fixtures/stubs";

function BoundWebTab(props: { session: Session }) {
  const tabs = useMesh((s) => s.panels[props.session.id]?.tabs);
  const activeId = useMesh((s) => s.panels[props.session.id]?.tab);
  const tab = tabs?.find((t) => t.id === activeId) ?? tabs?.[0];
  return tab ? <WebTab session={props.session} tab={tab} /> : null;
}

describe("Phase 5-D1 网页实况控制锁、无头代理浮层、离屏解码与 AI 光标", () => {
  let stopConnection: (() => void) | null = null;
  let session: Session;
  let cmds: Command[] = [];
  let attachedTabId = "";

  beforeEach(async () => {
    cmds = [];
    attachedTabId = "";
    stubWebStage();
    const boot = await bootMockBridge({
      mesh: { panels: {}, mode: "chat", toasts: [] },
      wrapBridge: (b) => {
        const rawInvoke = b.invoke.bind(b);
        vi.spyOn(b, "invoke").mockImplementation(async (hubId, command) => {
          cmds.push(command);
          if (command.type === "web_cdp_attach") attachedTabId = command.tab_id;
          return rawInvoke(hubId, command);
        });
      },
    });
    stopConnection = boot.stop;
    session = boot.sessions[0]!;
  });

  afterEach(() => {
    cleanup();
    stopConnection?.();
    stopConnection = null;
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("顶栏不常驻「我来接管」按钮，收到人工接管态事件时展示横幅并支持一键交还", async () => {
    const target = makeTarget("page-lock", "控制锁测试页", "https://example.com");
    syncWebTabs(session.id, 9222, [target], target.id);
    const view = render(<BoundWebTab session={session} />);
    await waitFor(() => expect(attachedTabId).not.toBe(""));

    expect(view.queryByRole("button", { name: "我来接管" })).toBeNull();

    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_control_changed",
          state: { session_id: session.id, holder: "human", updated_at: Date.now() },
        },
      });
    });
    expect((await view.findByRole("status")).textContent).toContain("AI 写操作已暂停");

    fireEvent.click(await view.findByRole("button", { name: "一键交还" }));
    await waitFor(() => {
      expect(cmds).toContainEqual({
        type: "web_control_set",
        session_id: session.id,
        holder: "ai",
      });
    });
  });

  it("代理无头 JS prompt/confirm 弹窗并回传结果", async () => {
    const target = makeTarget("page-dlg", "弹窗页", "https://example.com");
    syncWebTabs(session.id, 9222, [target], target.id);
    const view = render(<BoundWebTab session={session} />);
    await waitFor(() => expect(attachedTabId).not.toBe(""));

    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_dialog_opening",
          tab_id: attachedTabId,
          dialog_type: "prompt",
          message: "请输入新标题",
          default_prompt: "旧标题",
          url: target.url,
        },
      });
    });

    const input = await view.findByLabelText("弹窗输入内容");
    fireEvent.change(input, { target: { value: "新标题" } });
    fireEvent.click(view.getByRole("button", { name: "确定" }));
    await waitFor(() => {
      expect(cmds).toContainEqual({
        type: "web_cdp_handle_dialog",
        tab_id: attachedTabId,
        accept: true,
        prompt_text: "新标题",
      });
    });

    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_dialog_opening",
          tab_id: attachedTabId,
          dialog_type: "confirm",
          message: "确认删除？",
          url: target.url,
        },
      });
    });
    fireEvent.click(await view.findByRole("button", { name: "取消" }));
    await waitFor(() => {
      expect(cmds).toContainEqual({
        type: "web_cdp_handle_dialog",
        tab_id: attachedTabId,
        accept: false,
      });
    });
  });

  it("代理无头 <select> 下拉选择与文件选择器回填", async () => {
    const target = makeTarget("page-sel", "表单页", "https://example.com");
    syncWebTabs(session.id, 9222, [target], target.id);
    const view = render(<BoundWebTab session={session} />);
    await waitFor(() => expect(attachedTabId).not.toBe(""));

    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_select_menu",
          tab_id: attachedTabId,
          selector_id: "mesh-sel-9",
          x: 100,
          y: 200,
          multiple: false,
          options: [
            { label: "北京", value: "bj", index: 0, selected: true, disabled: false },
            { label: "上海", value: "sh", index: 1, selected: false, disabled: false },
          ],
        },
      });
    });
    fireEvent.click(await view.findByRole("option", { name: "上海" }));
    await waitFor(() => {
      expect(cmds).toContainEqual({
        type: "web_cdp_select_option",
        tab_id: attachedTabId,
        selector_id: "mesh-sel-9",
        indices: [1],
      });
    });

    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_file_chooser",
          tab_id: attachedTabId,
          backend_node_id: 77,
          mode: "single",
          accept: [".png"],
        },
      });
    });
    fireEvent.change(await view.findByLabelText("上传文件路径"), {
      target: { value: "docs/demo.png" },
    });
    fireEvent.click(view.getByRole("button", { name: "提交文件" }));
    await waitFor(() => {
      expect(cmds).toContainEqual({
        type: "web_cdp_set_file_input",
        tab_id: attachedTabId,
        session_id: session.id,
        backend_node_id: 77,
        paths: ["docs/demo.png"],
      });
    });
  });

  it("解码帧携带 frame_id 时自动回传 web_cdp_frame_ack 并支持 createImageBitmap / Image 回落", async () => {
    const closeSpy = vi.fn();
    const createBitmapSpy = vi.fn().mockResolvedValue({ close: closeSpy });
    vi.stubGlobal("createImageBitmap", createBitmapSpy);

    const decoded = await decodeStageFrame({
      src: "data:image/png;base64,iVBORw0KGgo=",
      width: 800,
      height: 600,
      frameId: 11,
    });
    expect(createBitmapSpy).toHaveBeenCalledTimes(1);
    expect(decoded).not.toBeNull();
    disposeStageImage(decoded);
    expect(closeSpy).toHaveBeenCalledTimes(1);

    // 移除 createImageBitmap 后应平滑回落 Image。
    vi.stubGlobal("createImageBitmap", undefined);
    const fallback = await decodeStageFrame({
      src: "data:image/png;base64,iVBORw0KGgo=",
      width: 640,
      height: 480,
    });
    expect(fallback).not.toBeNull();

    const target = makeTarget("page-ack", "帧确认页", "https://example.com");
    syncWebTabs(session.id, 9222, [target], target.id);
    render(<BoundWebTab session={session} />);
    await waitFor(() => expect(attachedTabId).not.toBe(""));
    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_screencast_frame",
          tab_id: attachedTabId,
          target_url: target.url,
          title: "",
          image_base64: "iVBORw0KGgo=",
          width: 800,
          height: 600,
          frame_id: 19,
        },
      });
    });
    await waitFor(() => {
      expect(cmds).toContainEqual({
        type: "web_cdp_frame_ack",
        tab_id: attachedTabId,
        frame_id: 19,
      });
    });
  });

  it("paintAiCursorPulse 仅在 160ms 窗口内绘制波纹并自动停用", () => {
    const ctx = {
      save: vi.fn(),
      restore: vi.fn(),
      beginPath: vi.fn(),
      arc: vi.fn(),
      stroke: vi.fn(),
      fill: vi.fn(),
      globalAlpha: 1,
      strokeStyle: "",
      fillStyle: "",
      lineWidth: 1,
    };
    const canvas = document.createElement("canvas");
    vi.spyOn(canvas, "getContext").mockReturnValue(ctx as unknown as CanvasRenderingContext2D);
    const pulse = { x: 200, y: 100, action: "click" as const, startedAt: 1000 };

    expect(
      paintAiCursorPulse(
        canvas,
        pulse,
        { width: 400, height: 200 },
        { width: 800, height: 400 },
        1080,
      ),
    ).toBe(true);
    expect(ctx.stroke).toHaveBeenCalledTimes(1);
    expect(ctx.fill).toHaveBeenCalledTimes(1);

    expect(
      paintAiCursorPulse(
        canvas,
        pulse,
        { width: 400, height: 200 },
        { width: 800, height: 400 },
        1000 + AI_CURSOR_DURATION_MS + 1,
      ),
    ).toBe(false);
  });

  it("无感切链递增 connGen 时 WebTab 自动重新附着新 conn_id", async () => {
    const target = makeTarget("page-gen", "无感切链页", "https://example.com");
    syncWebTabs(session.id, 9222, [target], target.id);
    render(<BoundWebTab session={session} />);
    await waitFor(() => {
      expect(cmds.filter((c) => c.type === "web_cdp_attach")).toHaveLength(1);
    });
    const firstTabId = attachedTabId;

    // 模拟底层无感切链：保持 connected 态，仅递增 connGen。
    act(() => {
      const cur = useMesh.getState().connection;
      if (cur.state !== "connected") throw new Error("expected connected");
      useMesh.setState({
        connection: { ...cur, connGen: (cur.connGen ?? 0) + 1 },
      });
    });

    await waitFor(() => {
      expect(cmds.filter((c) => c.type === "web_cdp_attach")).toHaveLength(2);
    });
    expect(attachedTabId).not.toBe(firstTabId);
  });

  it("WebOverlayDialogs 的弹窗、文件选择器与下拉菜单均响应 Android 返回键关闭", async () => {
    const target = makeTarget("page-back", "返回键代理页", "https://example.com");
    syncWebTabs(session.id, 9222, [target], target.id);
    const view = render(<BoundWebTab session={session} />);
    await waitFor(() => expect(attachedTabId).not.toBe(""));

    // 1. JS confirm 弹窗 -> 返回键取消
    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_dialog_opening",
          tab_id: attachedTabId,
          dialog_type: "confirm",
          message: "确认离开？",
          url: target.url,
        },
      });
    });
    expect(await view.findByText("确认离开？")).toBeTruthy();
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    await waitFor(() => {
      expect(cmds).toContainEqual({
        type: "web_cdp_handle_dialog",
        tab_id: attachedTabId,
        accept: false,
      });
    });

    // 2. 文件选择器 -> 返回键取消
    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_file_chooser",
          tab_id: attachedTabId,
          backend_node_id: 88,
          mode: "single",
          accept: [],
        },
      });
    });
    expect(await view.findByLabelText("上传文件路径")).toBeTruthy();
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    await waitFor(() => expect(view.queryByLabelText("上传文件路径")).toBeNull());

    // 3. 下拉菜单 -> 返回键关闭
    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_select_menu",
          tab_id: attachedTabId,
          selector_id: "mesh-sel-back",
          x: 10,
          y: 20,
          multiple: false,
          options: [{ label: "选项一", value: "1", index: 0, selected: false, disabled: false }],
        },
      });
    });
    expect(await view.findByRole("option", { name: "选项一" })).toBeTruthy();
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    await waitFor(() => expect(view.queryByRole("option", { name: "选项一" })).toBeNull());
  });
});

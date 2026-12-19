// R1-1B 回归测试：Toast 关闭与追踪同步、删 Hub 持久化清理、草稿收口、快捷键/IME、ToolCard 复制、破图占位与浮层 Escape 栈。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ImageAttachments } from "../src/components/controls";
import { QuestionCard } from "../src/components/DecisionCards";
import { DecisionCommandPreview } from "../src/components/DecisionCommandPreview";
import { DiffLines } from "../src/components/DiffLines";
import { parseUnifiedDiff } from "../src/components/diffParser";
import { Dialog, Lightbox, MenuItem, Toasts } from "../src/components/overlays";
import { QrScanner } from "../src/components/QrScanner";
import { QuestionStepper } from "../src/components/QuestionStepper";
import { ToolCard } from "../src/components/ToolCard";
import { removeHub, startConnection } from "../src/state/connection";
import {
  clearSentDraft,
  commitCreatedNewChatDraft,
  flushPersistedDrafts,
  loadPersistedHubDraft,
  persistHubDraft,
  prependHubDraft,
} from "../src/state/drafts";
import {
  activeNotifyToastKeys,
  clearAllNotifyToasts,
  setNotifyToastNavigator,
  showNotifyToast,
} from "../src/state/notifyToast";
import { usePrefs } from "../src/state/prefs";
import {
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";
import {
  addReviewAnnotation,
  clearReviewAnnotationsForHub,
  listReviewAnnotations,
} from "../src/state/reviewAnnotations";
import { createEmptyHubState, dismissToast, useMesh } from "../src/state/store";
import { fillComposer } from "../src/state/ui";
import { createTestBridge, testConnectedState, testHub, testHubSettings } from "./fixtures/bridge";

const HUB_A = testHub("hub-a", "Hub A");
const HUB_B = testHub("hub-b", "Hub B");

beforeEach(() => {
  window.localStorage.clear();
  resetQuestionDraftsForTest();
  clearAllNotifyToasts();
  clearReviewAnnotationsForHub("hub-a");
  clearReviewAnnotationsForHub("hub-b");
  usePrefs.setState({ lastHubId: null, lastByHub: {} });
  useMesh.setState({
    ...createEmptyHubState(),
    hubs: [],
    hubId: null,
    connection: { state: "disconnected", reason: null },
    toasts: [],
  });
});

afterEach(() => {
  cleanup();
  setNotifyToastNavigator(null);
  clearAllNotifyToasts();
  resetQuestionDraftsForTest();
  vi.restoreAllMocks();
});

describe("R1-1B 持久化统一、删 Hub 清理与操作型 Toast", () => {
  it("带 action 的通知 Toast 同时渲染关闭按钮，点击关闭同步清理 notifyToast 追踪表", () => {
    setNotifyToastNavigator(() => undefined);
    const id = showNotifyToast(
      {
        title: "会话 A",
        kind: "approval",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-1" },
      },
      "等待审批",
    );
    expect(id).not.toBeNull();
    expect(activeNotifyToastKeys()).toHaveLength(1);

    render(<Toasts items={useMesh.getState().toasts} onClose={dismissToast} />);
    expect(screen.getByRole("button", { name: "前往查看" })).toBeTruthy();
    const closeBtn = screen.getByRole("button", { name: "关闭" });
    fireEvent.click(closeBtn);
    expect(useMesh.getState().toasts).toHaveLength(0);
    expect(activeNotifyToastKeys()).toHaveLength(0);
  });

  it("removeHub 彻底清理 questionDrafts、prefs.lastByHub/lastHubId 与 reviewAnnotations", async () => {
    const hubs = [HUB_A, HUB_B];
    const t = createTestBridge({
      listHubs: async () => [...hubs],
      removeHub: async (hubId) => {
        const idx = hubs.findIndex((h) => h.hubId === hubId);
        if (idx >= 0) hubs.splice(idx, 1);
      },
      connect: async (hubId) => {
        const h = hubs.find((x) => x.hubId === hubId) ?? HUB_A;
        t.emit({ kind: "state_changed", hubId, connection: testConnectedState(hubId, h.name) });
      },
      getHubState: async (hubId) => {
        const h = hubs.find((x) => x.hubId === hubId) ?? HUB_A;
        return testConnectedState(hubId, h.name);
      },
      invoke: async (_hubId, cmd) => {
        if (cmd.type === "list_sessions") return { type: "sessions", sessions: [] };
        if (cmd.type === "list_providers") return { type: "providers", providers: [] };
        if (cmd.type === "get_hub_settings")
          return { type: "hub_settings", ...testHubSettings("Hub A") };
        if (cmd.type === "list_links") return { type: "links", links: [] };
        if (cmd.type === "list_external_mcps") return { type: "external_mcps", servers: [] };
        if (cmd.type === "probe_provider_quotas") return { type: "quotas", quotas: [] };
        return { type: "ok" };
      },
    });
    const stop = startConnection(t.bridge);
    try {
      await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
      usePrefs.getState().setLastForHub("hub-b", { permission: "ask", dir: "/secret/path" });
      usePrefs.getState().set({ lastHubId: "hub-b" });
      patchQuestionDraft("hub-b", "s1", "q1", { singleDraft: "未提交回答" });
      addReviewAnnotation({
        hubId: "hub-a",
        sessionId: "same",
        path: "a.ts",
        startLine: 1,
        endLine: 1,
        note: "A 批注",
      });
      addReviewAnnotation({
        hubId: "hub-b",
        sessionId: "same",
        path: "b.ts",
        startLine: 2,
        endLine: 2,
        note: "B 批注",
      });
      expect(listReviewAnnotations("same", "hub-a")).toHaveLength(1);
      expect(listReviewAnnotations("same", "hub-b")).toHaveLength(1);

      // 删除非当前 Hub B，其全部持久化切片与内存批注必须清空且不影响 Hub A
      await removeHub("hub-b");
      expect(usePrefs.getState().lastByHub["hub-b"]).toBeUndefined();
      expect(usePrefs.getState().lastHubId).toBeNull();
      expect(getQuestionDraft("hub-b", "s1", "q1").singleDraft).toBe("");
      expect(listReviewAnnotations("same", "hub-b")).toHaveLength(0);
      expect(listReviewAnnotations("same", "hub-a")).toHaveLength(1);

      // fillComposer 同步落盘草稿
      fillComposer("s-fill", "建议填充文案");
      flushPersistedDrafts();
      expect(loadPersistedHubDraft("hub-a", "s-fill")).toBe("建议填充文案");
    } finally {
      stop();
    }
  });

  it("drafts 增删改原语统一维护 localStorage 持久化（防刷新复活与丢回填）", () => {
    const sent = { text: "已发消息", images: [] };
    persistHubDraft("hub-a", "s1", sent.text);
    const slice = {
      hubId: "hub-a",
      hubs: [{ hubId: "hub-a" }],
      drafts: { s1: sent, "new-1": sent },
      newChat: { key: "new-1", dir: null, noDir: true },
      hubDrafts: {},
    };
    clearSentDraft(slice, "hub-a", "s1", sent);
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("hub-a", "s1")).toBe("");

    // 新建草稿迁移清理旧 key 并保留未发内容
    persistHubDraft("hub-a", "new-1", "旧新建");
    commitCreatedNewChatDraft(slice, "hub-a", "new-1", "s-real", sent, true, false);
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("hub-a", "new-1")).toBe("");
    expect(loadPersistedHubDraft("hub-a", "s-real")).toBe("已发消息");

    // 后台失败回填自动同步持久化
    prependHubDraft(slice, "hub-a", "s-fail", { text: "失败回填", images: [] });
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("hub-a", "s-fail")).toBe("失败回填");
  });
});

describe("R1-1B 纯展示组件交互、可访问性与浮层统一", () => {
  it("DecisionCards 与 QuestionStepper 支持 macOS ⌥Digit1、防浮层穿透且防中文 IME 回车误提交", () => {
    const onAnswer = vi.fn();
    render(
      <QuestionCard
        prompt="选择方案"
        options={[
          { id: "o1", label: "方案 A" },
          { id: "o2", label: "方案 B" },
        ]}
        answer={null}
        by="human"
        cancelled={false}
        onAnswer={onAnswer}
      />,
    );
    const input = screen.getByPlaceholderText("其他回答");
    input.focus();

    // 顶层存在 dialog 浮层时，⌥Digit1 绝不穿透误提交底层提问卡
    const overlay = document.createElement("div");
    overlay.setAttribute("role", "dialog");
    document.body.appendChild(overlay);
    fireEvent.keyDown(input, { key: "¡", code: "Digit1", altKey: true });
    expect(onAnswer).not.toHaveBeenCalled();
    overlay.remove();

    // 移除浮层后，macOS Option+1（e.key="¡", e.code="Digit1"）成功触发第 1 项
    fireEvent.keyDown(input, { key: "¡", code: "Digit1", altKey: true });
    expect(onAnswer).toHaveBeenCalledWith("方案 A");

    cleanup();
    const onStepSubmit = vi.fn();
    render(
      <QuestionStepper
        items={[
          {
            id: "q1",
            prompt: "输入补充",
            options: [{ id: "a", label: "选项一" }],
            multi_select: false,
          },
        ]}
        draft={{ step: 0, picked: { q1: ["a"] }, customs: { q1: "中文" }, singleDraft: "" }}
        onDraftChange={() => undefined}
        submitting={false}
        onSubmit={onStepSubmit}
      />,
    );
    const stepInput = screen.getByPlaceholderText("补充说明");
    fireEvent.compositionStart(stepInput);
    fireEvent.keyDown(stepInput, { key: "Enter", keyCode: 229 });
    expect(onStepSubmit).not.toHaveBeenCalled();
  });

  it("ToolCard 经 onCopy 复制、ImageAttachments 空数据渲染占位禁放大、DiffLines 不误伤 patch-* 文件", async () => {
    const onCopy = vi.fn(async () => true);
    render(
      <ToolCard name="shell" input="echo hi" output="hello" ok duration="1s" onCopy={onCopy} />,
    );
    fireEvent.click(screen.getByRole("button", { expanded: false }));
    fireEvent.click(screen.getByRole("button", { name: "复制输出" }));
    await waitFor(() => expect(onCopy).toHaveBeenCalledWith("hello"));

    const onOpen = vi.fn();
    const { container } = render(
      <ImageAttachments
        images={[{ name: "broken.png", mime_type: "image/png", data_base64: "" }]}
        onOpen={onOpen}
      />,
    );
    expect(container.querySelector("img")).toBeNull();
    expect(screen.getByText("broken.png")).toBeTruthy();

    // 真实文件 patch-notes.md 不被误判为合成块，仍显示打开文件按钮
    const diff =
      "diff --git a/patch-notes.md b/patch-notes.md\n--- a/patch-notes.md\n+++ b/patch-notes.md\n@@ -1,1 +1,1 @@\n-old\n+new\n";
    const blocks = parseUnifiedDiff(diff);
    expect(blocks[0]?.synthetic).toBe(false);
    const onOpenFile = vi.fn();
    render(<DiffLines diff={diff} onOpenFile={onOpenFile} />);
    fireEvent.click(screen.getByRole("button", { name: "打开文件" }));
    expect(onOpenFile).toHaveBeenCalledWith("patch-notes.md");
  });

  it("QrScanner/Lightbox/Dialog 共享 Escape 优先级栈，MenuItem 具合法 role，DecisionCommandPreview 切命令复位展开态", () => {
    const closeDialog = vi.fn();
    const closeScanner = vi.fn();
    const { rerender } = render(
      <>
        <Dialog title="配对" onClose={closeDialog}>
          <MenuItem label="选项" checked={true} />
        </Dialog>
        <QrScanner onScanned={() => undefined} onClose={closeScanner} />
      </>,
    );
    expect(screen.getByRole("menuitemcheckbox").getAttribute("aria-checked")).toBe("true");
    // Esc 先关闭高优先级 QrScanner，不穿透关闭底层 Dialog
    fireEvent.keyDown(window, { key: "Escape" });
    expect(closeScanner).toHaveBeenCalledTimes(1);
    expect(closeDialog).not.toHaveBeenCalled();

    const closeLightbox = vi.fn();
    rerender(
      <>
        <Dialog title="配对" onClose={closeDialog}>
          <div>内容</div>
        </Dialog>
        <Lightbox src="data:image/png;base64,QUFB" onClose={closeLightbox} />
      </>,
    );
    fireEvent.keyDown(window, { key: "Escape" });
    expect(closeLightbox).toHaveBeenCalledTimes(1);
    expect(closeDialog).not.toHaveBeenCalled();

    // DecisionCommandPreview 切换 command 时自动复位 expanded 状态
    cleanup();
    const longA = `cmdA ${"a".repeat(900)} tailA`;
    const longB = `cmdB ${"b".repeat(900)} tailB`;
    const preview = render(<DecisionCommandPreview command={longA} />);
    fireEvent.click(preview.getByRole("button", { name: /展开全部/ }));
    expect(preview.getByRole("button", { name: "收起中间片段" })).toBeTruthy();
    preview.rerender(<DecisionCommandPreview command={longB} />);
    expect(preview.getByRole("button", { name: /展开全部/ })).toBeTruthy();
  });
});

// 持久化收口、纯展示交互/浮层与工作区性能热路径回归单测。

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import type { PDFDocumentProxy } from "pdfjs-dist/legacy/build/pdf.mjs";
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
import { clearSentDraft, commitCreatedNewChatDraft, prependHubDraft } from "../src/state/drafts";
import {
  flushPersistedDrafts,
  loadPersistedHubDraft,
  persistHubDraft,
} from "../src/state/draftPersistence";
import { usePrefs } from "../src/state/prefs";
import {
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";
import { dismissToast, toast, useMesh } from "../src/state/store";
import { fillComposer, openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { fileDiffKey, useGitTabState } from "../src/views/workspace/useGitTabState";
import { acquirePage, cleanupIdlePage, releasePage } from "../src/views/workspace/usePdfNavigation";
import { injectPreviewBridge } from "../src/views/workspace/usePreviewAssets";
import { createTestBridge, testConnectedState, testHub, testHubSettings } from "./fixtures/bridge";
import { deferred, resetMeshState, testFile, testSession } from "./fixtures/domain";

const HUB_A = testHub("hub-a", "Hub A");
const HUB_B = testHub("hub-b", "Hub B");

afterEach(() => {
  cleanup();
  resetQuestionDraftsForTest();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("R1-1B 持久化统一、删 Hub 清理与操作型 Toast", () => {
  beforeEach(() => {
    window.localStorage.clear();
    resetQuestionDraftsForTest();
    usePrefs.setState({ lastHubId: null, lastByHub: {} });
    resetMeshState();
  });

  it("只显示最新一条提示；带按钮的 4 秒后消失，点按钮后立即收起；下载进度一直保留", () => {
    vi.useFakeTimers();
    try {
      const texts = () => useMesh.getState().toasts.map((t) => t.text);
      toast("下载 a.zip", "monitor", "", "info", { label: "取消", onClick: vi.fn() }, true);
      toast("已切换");
      toast("读取失败", "alert", "", "error");
      expect(texts()).toEqual(["下载 a.zip", "读取失败"]);

      const undo = vi.fn();
      toast("已归档", "check", "", "info", { label: "撤销", onClick: undo });
      vi.advanceTimersByTime(3_900);
      expect(texts()).toEqual(["下载 a.zip", "已归档"]);
      vi.advanceTimersByTime(200);
      expect(texts()).toEqual(["下载 a.zip"]);

      toast("已归档", "check", "", "info", { label: "撤销", onClick: undo });
      render(<Toasts items={useMesh.getState().toasts} onClose={dismissToast} />);
      fireEvent.click(screen.getByRole("button", { name: "撤销" }));
      expect(undo).toHaveBeenCalledTimes(1);
      expect(texts()).toEqual(["下载 a.zip"]);
      vi.advanceTimersByTime(60_000);
      expect(texts()).toEqual(["下载 a.zip"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("removeHub 彻底清理 questionDrafts 与 prefs.lastByHub/lastHubId", async () => {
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

      // 删除非当前 Hub B，其全部持久化切片必须清空且不影响 Hub A
      await removeHub("hub-b");
      expect(usePrefs.getState().lastByHub["hub-b"]).toBeUndefined();
      expect(usePrefs.getState().lastHubId).toBeNull();
      expect(getQuestionDraft("hub-b", "s1", "q1").singleDraft).toBe("");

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
    expect(onAnswer).toHaveBeenCalledWith([{ item_id: "q-0", option_ids: ["o1"], text: "" }]);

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
            required: false,
            allow_text: true,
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
    fireEvent.click(preview.getByRole("button", { name: /展开省略/ }));
    expect(preview.getByRole("button", { name: "收起" })).toBeTruthy();
    preview.rerender(<DecisionCommandPreview command={longB} />);
    expect(preview.getByRole("button", { name: /展开省略/ })).toBeTruthy();
  });
});

describe("R2-Perf-HotPath 与 R3-F 工作区回归", () => {
  it("FilesTab 历史栈支持大文件按需重读、可见加载提示、失败回填与同帧连点返回不丢栈", async () => {
    const session = testSession({ id: "s-hist", cwd: "/repo" });
    resetMeshState({
      hubId: "hub-p",
      connection: testConnectedState("hub-p", "Hub"),
      sessions: [session],
    });
    const bigBody = "A".repeat(260 * 1024);
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    let bigReloadGate: ReturnType<typeof deferred<ReturnType<typeof testFile>>> | null = null;
    let failBigReload = false;
    const readSpy = vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, p) => {
      if (p === "big.txt") {
        if (bigReloadGate) return bigReloadGate.promise;
        if (failBigReload) throw new Error("网络断开");
        return testFile("big.txt", bigBody);
      }
      if (p === "small.txt") return testFile("small.txt", "small-body");
      return testFile(p, `${p}-body`);
    });

    render(<FilesTab session={session} active />);

    // 1. 打开大文件 -> 跳转 second -> 返回时重读显示可见加载提示；若失败则回填历史栈不静默丢失
    openWorkspaceFile(session.id, "big.txt");
    await waitFor(() => expect(readSpy).toHaveBeenCalledWith(session.id, "big.txt"));
    openWorkspaceFile(session.id, "second.txt");
    await screen.findByText("second.txt-body");

    readSpy.mockClear();
    bigReloadGate = deferred();
    fireEvent.click(screen.getByTitle("返回上一文件"));
    const statusBar = await screen.findByRole("status");
    expect(statusBar.textContent).toContain("正在读取文件");
    expect(statusBar.closest("[hidden]")).toBeNull();

    // 失败时回填 big.txt，按钮保持「返回上一文件」而非退化为「返回文件树」
    await act(async () => {
      bigReloadGate!.reject(new Error("读取失败"));
      bigReloadGate = null;
      await Promise.resolve();
    });
    await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
    expect(screen.getByTitle("返回上一文件")).toBeTruthy();

    // 重试返回成功
    failBigReload = false;
    fireEvent.click(screen.getByTitle("返回上一文件"));
    await waitFor(() => expect(readSpy).toHaveBeenCalledTimes(2));

    // 2. 同帧连点两次「返回」依次弹出栈顶（[first, mid] 当前在 top -> 一次到 mid，同帧第二次直达 first）
    openWorkspaceFile(session.id, "first.txt");
    await screen.findByText("first.txt-body");
    openWorkspaceFile(session.id, "mid.txt");
    await screen.findByText("mid.txt-body");
    openWorkspaceFile(session.id, "top.txt");
    await screen.findByText("top.txt-body");

    readSpy.mockClear();
    const backBtn = screen.getByTitle("返回上一文件");
    act(() => {
      fireEvent.click(backBtn);
      fireEvent.click(backBtn);
    });
    await screen.findByText("first.txt-body");
    expect(readSpy).not.toHaveBeenCalled();
  });

  it("useGitTabState commitDetails 与 fileDiffCache 遵守 24 条 LRU 上限，命中走函数式更新，切分支清空缓存", async () => {
    const session = testSession({ id: "s-git-lru", cwd: "/repo" });
    resetMeshState({
      hubId: "hub-g",
      connection: testConnectedState("hub-g", "Hub"),
      sessions: [session],
    });
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [],
      dirty_dirs: [],
      branches: [
        { name: "main", current: true, remote: false, ahead: 0, behind: 0 },
        { name: "dev", current: false, remote: false, ahead: 0, behind: 0 },
      ],
      commits: [],
    });
    vi.spyOn(workspace, "loadGitCommit").mockImplementation(async (_sid, sha, file) => ({
      sha,
      author: "dev",
      timestamp: 1,
      message: `msg-${sha}`,
      files: file ? [] : [{ path: "a.ts", status: "M", additions: 1, deletions: 0 }],
      diff: file ? `diff --git a/${file} b/${file}\n+${sha}` : "",
      truncated: false,
    }));

    const { result } = renderHook(() => useGitTabState(session, true));
    await waitFor(() => expect(result.current.graph).not.toBeNull());

    for (let i = 1; i <= 26; i += 1) {
      const sha = `sha-${String(i).padStart(2, "0")}`;
      await act(async () => {
        await result.current.openCommit(sha);
      });
      await act(async () => {
        result.current.fetchSingleFileDiff(sha, "a.ts");
        await Promise.resolve();
      });
      await waitFor(() =>
        expect(result.current.fileDiffCache.has(fileDiffKey(sha, "a.ts"))).toBe(true),
      );
    }

    expect(result.current.commitDetails.size).toBe(24);
    expect(result.current.commitDetails.has("sha-01")).toBe(false);
    expect(result.current.commitDetails.has("sha-02")).toBe(false);
    expect(result.current.commitDetails.has("sha-26")).toBe(true);

    expect(result.current.fileDiffCache.size).toBe(24);
    expect(result.current.fileDiffCache.has(fileDiffKey("sha-01", "a.ts"))).toBe(false);
    expect(result.current.fileDiffCache.has(fileDiffKey("sha-26", "a.ts"))).toBe(true);

    // 命中旧条目刷新热度后，再插入新条目不会误淘汰刚命中的 sha-03
    await act(async () => {
      await result.current.openCommit("sha-03");
      result.current.fetchSingleFileDiff("sha-03", "a.ts");
      await result.current.openCommit("sha-27");
      result.current.fetchSingleFileDiff("sha-27", "a.ts");
      await Promise.resolve();
    });
    await waitFor(() =>
      expect(result.current.fileDiffCache.has(fileDiffKey("sha-27", "a.ts"))).toBe(true),
    );
    expect(result.current.commitDetails.has("sha-03")).toBe(true);
    expect(result.current.commitDetails.has("sha-04")).toBe(false);
    expect(result.current.fileDiffCache.has(fileDiffKey("sha-03", "a.ts"))).toBe(true);
    expect(result.current.fileDiffCache.has(fileDiffKey("sha-04", "a.ts"))).toBe(false);

    // 切分支清空两类缓存并退出当前文件 Diff
    act(() => {
      result.current.selectBranch("dev");
    });
    expect(result.current.commitDetails.size).toBe(0);
    expect(result.current.fileDiffCache.size).toBe(0);
    expect(result.current.activeFileDiff).toBeNull();
    expect(useMesh.getState().sessions).toHaveLength(1);
  });

  it("HTML 桥接脚本 auxclick 仅拦截中键（button === 1），放行右键（button === 2）", () => {
    const out = injectPreviewBridge("<!doctype html><head></head><body></body>");
    const match = /<script data-mesh-preview-bridge>([\s\S]*?)<\/script>/.exec(out);
    expect(match?.[1]).toBeTruthy();

    const posted: unknown[] = [];
    const fakeParent = { postMessage: (msg: unknown) => posted.push(msg) };
    const listeners = new Map<string, Array<(e: Event) => void>>();
    const fakeDoc = {
      documentElement: document.createElement("html"),
      addEventListener: (type: string, fn: (e: Event) => void) => {
        const list = listeners.get(type) ?? [];
        list.push(fn);
        listeners.set(type, list);
      },
    };
    const fakeWin = {
      parent: fakeParent,
      scrollX: 0,
      scrollY: 0,
      addEventListener: (type: string, fn: (e: Event) => void) => {
        const list = listeners.get(type) ?? [];
        list.push(fn);
        listeners.set(type, list);
      },
      requestAnimationFrame: (cb: FrameRequestCallback) => {
        cb(0);
        return 1;
      },
      scrollTo: () => undefined,
      open: () => null,
    };
    const run = new Function("window", "document", match![1]!);
    run(fakeWin, fakeDoc);

    const anchor = document.createElement("a");
    anchor.setAttribute("href", "https://example.com/test");
    const fireAux = (button: number, trusted = true) => {
      const ev = {
        button,
        isTrusted: trusted,
        target: anchor,
        defaultPrevented: false,
        composedPath: () => [anchor],
        preventDefault() {
          this.defaultPrevented = true;
        },
        stopPropagation() {},
      };
      for (const fn of listeners.get("auxclick") ?? []) fn(ev as unknown as Event);
      return ev;
    };

    const rightEv = fireAux(2);
    expect(rightEv.defaultPrevented).toBe(false);
    expect(posted).toHaveLength(0);

    const middleEv = fireAux(1, true);
    expect(middleEv.defaultPrevented).toBe(true);
    expect(posted).toEqual([
      { type: "mesh-preview-external-link", href: "https://example.com/test" },
    ]);

    posted.length = 0;
    const untrustedMiddle = fireAux(1, false);
    expect(untrustedMiddle.defaultPrevented).toBe(true);
    expect(posted).toEqual([
      { type: "mesh-preview-blocked-link", href: "https://example.com/test" },
    ]);
  });

  it("PDF 并发 acquirePage 复用单次 getPage、中途释放与 reject 无泄漏，且 cleanup 抛错不崩", async () => {
    // 1. 并发 acquirePage 仅触发 1 次 pdf.getPage，中途全员释放后延迟 resolve 自动 cleanup
    const gate = deferred<{ cleanup: ReturnType<typeof vi.fn> }>();
    const getPage = vi.fn(() => gate.promise);
    const pdf = { getPage } as unknown as PDFDocumentProxy;

    const p1 = acquirePage(pdf, 1);
    const p2 = acquirePage(pdf, 1);
    expect(getPage).toHaveBeenCalledTimes(1);

    // 模拟在 getPage 完成前全部引用释放（refs 归零移除表项）
    releasePage(pdf, 1, false);
    releasePage(pdf, 1, false);

    const cleanupSpy = vi.fn(() => {
      throw new Error("already destroyed");
    });
    gate.resolve({ cleanup: cleanupSpy });
    await Promise.all([p1, p2]);
    expect(cleanupSpy).toHaveBeenCalledTimes(1);

    // 2. getPage reject 时双调用方均抛错且彻底清理表项，后续重试可正常获取
    const failGate = deferred<{ cleanup: ReturnType<typeof vi.fn> }>();
    const retryProxy = { cleanup: vi.fn() };
    getPage.mockImplementationOnce(() => failGate.promise).mockResolvedValueOnce(retryProxy);
    const f1 = acquirePage(pdf, 2);
    const f2 = acquirePage(pdf, 2);
    failGate.reject(new Error("corrupt page"));
    await expect(f1).rejects.toThrow("corrupt page");
    await expect(f2).rejects.toThrow("corrupt page");

    const ok = await acquirePage(pdf, 2);
    expect(ok).toBe(retryProxy);
    releasePage(pdf, 2, true);
    cleanupIdlePage(pdf, 2);
    expect(retryProxy.cleanup).toHaveBeenCalledTimes(1);
  });
});

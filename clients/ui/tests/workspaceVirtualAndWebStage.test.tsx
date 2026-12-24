// 工作区与画布修复专项单测：VirtualCodeLines 首帧窗口、WebStage 单槽背压解码、网页关标签竞态、GitTab 重命名/合并过滤与断线恢复、SVG Blob 兼容、WebKeyboardBar 与 Canvas。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { CdpTargetInfo, FileContent } from "../src/protocol";
import { useMesh } from "../src/state/store";
import {
  clearWebTargetSyncState,
  markWebTargetClosing,
  syncWebTabs,
  togglePanel,
  webTabIdForTarget,
} from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import { CanvasChart } from "../src/views/workspace/canvas/CanvasCharts";
import { CanvasContent } from "../src/views/workspace/canvas/CanvasNodes";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { filterDiffByFile } from "../src/views/workspace/gitGraph";
import { GitTab } from "../src/views/workspace/GitTab";
import { computeLineWindow, VirtualCodeLines } from "../src/views/workspace/VirtualCodeLines";
import { WebKeyboardBar } from "../src/views/workspace/WebKeyboardBar";
import { WebStage } from "../src/views/workspace/WebStage";
import * as webViewport from "../src/views/workspace/webViewport";
import { Workspace } from "../src/views/workspace/Workspace";
import { testConnectedState, testServerInfo } from "./fixtures/bridge";
import { deferred, type Deferred } from "./fixtures/domain";

const CONNECTED_STATE = testConnectedState("hub-1", "测试 Hub", {
  server: testServerInfo("hub-1", "测试 Hub", {
    version: "0.7.2",
    data_dir: "/tmp",
    log_path: "/tmp/hub.log",
  }),
  latencyMs: 5,
});

afterEach(() => {
  cleanup();
  clearWebTargetSyncState();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("P0-5: VirtualCodeLines 首次挂载窗口不退化全量渲染", () => {
  it("computeLineWindow 在零视口或零行高下对大文件仅渲染前 200 行并估算底部占位", () => {
    const winZeroView = computeLineWindow(20_000, 0, 0, 19);
    expect(winZeroView.start).toBe(0);
    expect(winZeroView.end).toBe(199);
    expect(winZeroView.topPx).toBe(0);
    expect(winZeroView.bottomPx).toBe((20_000 - 200) * 19);

    const winZeroRow = computeLineWindow(20_000, 0, 600, 0);
    expect(winZeroRow.start).toBe(0);
    expect(winZeroRow.end).toBe(199);
    expect(winZeroRow.bottomPx).toBeGreaterThan(0);
  });

  it("万行大文件在 jsdom（clientHeight=0）首次渲染仅挂载有界窗口", () => {
    const lines = Array.from({ length: 10_000 }, (_, i) => `const n${i} = ${i};`);
    const { container } = render(
      <VirtualCodeLines
        filePath="huge.ts"
        lines={lines}
        sourceLength={lines.join("\n").length}
        lang="typescript"
        endLine={0}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey={0}
      />,
    );
    const renderedRows = container.querySelectorAll("[data-code-line]").length;
    expect(renderedRows).toBeGreaterThan(0);
    expect(renderedRows).toBeLessThanOrEqual(200);
  });
});

describe("P1-D3: WebStage 单槽背压合并防连续帧冻结", () => {
  it("连续高帧率下最多 1 个在途 decode，当前帧完成后立绘并跳过中间旧帧直绘最新帧", async () => {
    const decodes: { src: string; gate: Deferred<void> }[] = [];
    class FakeImage {
      src = "";
      decoding = "async";
      complete = true;
      naturalWidth = 800;
      naturalHeight = 600;
      decode() {
        const gate = deferred<void>();
        decodes.push({ src: this.src, gate });
        return gate.promise;
      }
    }
    vi.stubGlobal("Image", FakeImage);
    const painted: string[] = [];
    vi.spyOn(webViewport, "paintStageCanvas").mockImplementation((_canvas, img, zoom) => {
      if (img instanceof FakeImage) painted.push(img.src);
      return zoom;
    });
    vi.spyOn(webViewport, "clearStageCanvas").mockImplementation(() => undefined);

    const stageRef = { current: null };
    const attachedTabRef = { current: "tab-1" };
    const frameSinkRef: { current: webViewport.StageFrameSink | null } = { current: null };
    const push = (id: string) =>
      frameSinkRef.current?.({ src: `data:image/jpeg;base64,${id}`, width: 800, height: 600 });
    const stage = (scopeKey: string) => (
      <WebStage
        stageRef={stageRef}
        attachedTabRef={attachedTabRef}
        frameSinkRef={frameSinkRef}
        scopeKey={scopeKey}
      />
    );
    const { rerender } = render(stage("scope-a"));
    act(() => push("F1"));
    expect(decodes).toHaveLength(1);
    expect(decodes[0]?.src).toBe("data:image/jpeg;base64,F1");

    // 解码期间连续到来 F2 与 F3，不启动并发 decode
    act(() => {
      push("F2");
      push("F3");
    });
    expect(decodes).toHaveLength(1);

    // F1 完成解码：先绘 F1，再立刻消费合并槽中的最新帧 F3（丢弃过时 F2）
    await act(async () => {
      decodes[0]!.gate.resolve();
      await Promise.resolve();
    });
    expect(painted).toEqual(["data:image/jpeg;base64,F1"]);
    expect(decodes).toHaveLength(2);
    expect(decodes[1]?.src).toBe("data:image/jpeg;base64,F3");

    // 切标签后旧解码完成不再污染新画布
    rerender(stage("scope-b"));
    await act(async () => {
      decodes[1]!.gate.resolve();
      await Promise.resolve();
    });
    expect(painted).toEqual(["data:image/jpeg;base64,F1"]);
  });
});

describe("P1-D5: 工作区关闭网页标签三路竞态隔离", () => {
  it("慢 listCdpTargets 不会复活已关标签，关最后标签途中点新建会过滤关闭中目标", async () => {
    const session = makeSession({
      id: "sess-web-race",
      title: "网页竞态",
      provider: "codex",
      model: "gpt-5",
    });
    const t1: CdpTargetInfo = {
      id: "t-1",
      title: "旧标签",
      url: "https://old.example.com/",
      ws_url: "ws://127.0.0.1:9222/page/t-1",
    };
    const t2: CdpTargetInfo = {
      id: "t-2",
      title: "新标签",
      url: "https://new.example.com/",
      ws_url: "ws://127.0.0.1:9222/page/t-2",
    };

    useMesh.setState({
      hubId: "hub-1",
      connection: CONNECTED_STATE,
      sessions: [session],
      activeId: session.id,
      mode: "chat",
      panels: {},
    });
    togglePanel(session.id, false);
    syncWebTabs(session.id, 9222, [t1], t1.id);

    const slowList = deferred<CdpTargetInfo[]>();
    const closeGate = deferred<void>();
    vi.spyOn(workspace, "attachCdp").mockResolvedValue(undefined);
    vi.spyOn(workspace, "detachCdp").mockResolvedValue(undefined);
    vi.spyOn(workspace, "resizeCdp").mockResolvedValue(undefined);
    vi.spyOn(workspace, "listCdpTargets").mockImplementation(() => slowList.promise);
    vi.spyOn(workspace, "closeCdpTab").mockImplementation(() => closeGate.promise);
    vi.spyOn(workspace, "ensureWebBrowser").mockResolvedValue({ port: 9222, targets: [t1] });
    const createSpy = vi.spyOn(workspace, "createWebTab").mockResolvedValue(t2);

    render(<Workspace narrow={false} />);

    // 触发一次慢 syncFromHub
    act(() => {
      emitWorkspaceEvent({
        seq: 1,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_targets_changed",
          owner_id: session.id,
          active_target_id: t1.id,
        },
      });
    });

    // 在慢列表回包前关闭 t1
    fireEvent.click(screen.getByLabelText("关闭 旧标签"));
    expect(useMesh.getState().panels[session.id]?.tabs).toHaveLength(0);

    // 慢列表带着 t1 回来，因 syncGen 已递增不得复活 t1
    await act(async () => {
      slowList.resolve([t1]);
      await Promise.resolve();
    });
    expect(useMesh.getState().panels[session.id]?.tabs).toHaveLength(0);

    // 此时 closeCdpTab 仍在途（ensureWebBrowser 仍返回 t1），点新建应过滤 t1 并真正创建 t2
    fireEvent.click(screen.getByTitle("新建网页标签"));
    await waitFor(() => expect(createSpy).toHaveBeenCalledTimes(1));
    await waitFor(() =>
      expect(useMesh.getState().panels[session.id]?.tabs.map((t) => t.id)).toEqual([
        webTabIdForTarget(t2.id),
      ]),
    );

    markWebTargetClosing(session.id, "cleanup-check");
    closeGate.resolve();
  });
});

describe("P2-8 & P1-C1: GitTab、FilesTab 断线重连恢复与 SVG Blob 预览", () => {
  it("filterDiffByFile 支持重命名路径、合并提交头且无匹配时返回 null", () => {
    const patch = [
      "diff --git a/src/a.ts b/src/b.ts",
      "similarity index 90%",
      "rename from src/a.ts",
      "rename to src/b.ts",
      "--- a/src/a.ts",
      "+++ b/src/b.ts",
      "@@ -1 +1 @@",
      "-old",
      "+new",
      "diff --cc src/merge.ts",
      "index 111,222..333",
      "@@ -1,1 -1,1 +1,1 @@",
      "++resolved",
      "diff --combined src/octo.ts",
      "index 1,2,3..4",
      "+++merged",
    ].join("\n");

    expect(filterDiffByFile(patch, "src/{a.ts => b.ts}")).toContain("rename to src/b.ts");
    expect(filterDiffByFile(patch, "src/a.ts => src/b.ts")).toContain("rename from src/a.ts");
    expect(filterDiffByFile(patch, "src/merge.ts")).toContain("diff --cc src/merge.ts");
    expect(filterDiffByFile(patch, "src/octo.ts")).toContain("diff --combined src/octo.ts");
    expect(filterDiffByFile(patch, "src/not-in-patch.ts")).toBeNull();
  });

  it("GitTab 未命中文件 Diff 显示明确提示，且 GitTab 与 FilesTab 断线重连后自动恢复加载", async () => {
    const session = makeSession({
      id: "sess-reconn",
      title: "重连测试",
      provider: "codex",
      model: "gpt-5",
    });

    useMesh.setState({
      hubId: "hub-1",
      connection: { state: "disconnected", reason: null },
      sessions: [session],
    });

    const listSpy = vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "README.md", path: "README.md", is_dir: false, size: 12 }],
    });
    const graphSpy = vi.spyOn(workspace, "loadGitGraph").mockImplementation(async () => {
      if (useMesh.getState().connection.state !== "connected") {
        throw { code: "disconnected", detail: "" };
      }
      return {
        branch: "main",
        branches: [],
        dirty_files: [],
        commits: [
          {
            sha: "abc12345",
            short_sha: "abc12345",
            message: "重命名提交",
            parents: [],
            author: "tester",
            timestamp: 1,
            refs: [],
          },
        ],
      };
    });
    vi.spyOn(workspace, "loadGitCommit").mockResolvedValue({
      sha: "abc12345",
      message: "重命名提交",
      author: "tester",
      timestamp: 1,
      files: [{ path: "missing.ts", status: "M", additions: 1, deletions: 0 }],
      diff: "diff --git a/other.ts b/other.ts\n+only-other",
      truncated: false,
    });

    render(
      <>
        <FilesTab session={session} />
        <GitTab session={session} />
      </>,
    );
    expect(listSpy).not.toHaveBeenCalled();

    // 重连后两者均自动恢复加载
    act(() => {
      useMesh.setState({ connection: CONNECTED_STATE });
    });
    await screen.findByText("README.md");
    const commitBtn = await screen.findByRole("button", { name: /重命名提交/ });
    expect(graphSpy).toHaveBeenCalled();

    fireEvent.click(commitBtn);
    const missingRow = await screen.findByText("missing.ts");
    fireEvent.click(missingRow);
    expect(screen.getByText("未找到该文件的文本差异")).toBeTruthy();
    expect(screen.queryByText("+only-other")).toBeNull();
  });

  it("FilePreviewPane 在 SVG 无 data_base64 且未截断时通过 Blob URL 渲染预览并卸载释放", async () => {
    const createUrl = vi.spyOn(URL, "createObjectURL").mockReturnValue("blob:svg-preview-1");
    const revokeUrl = vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => undefined);

    const svgFile: FileContent = {
      path: "diagram.svg",
      content: '<svg xmlns="http://www.w3.org/2000/svg"><circle r="10"/></svg>',
      size: 62,
      truncated: false,
      binary: false,
      mime_type: "image/svg+xml",
      data_base64: null,
    };
    const { unmount } = render(
      <FilePreviewPane sessionId="s1" file={svgFile} onBack={() => {}} onRefresh={() => {}} />,
    );
    const img = (await screen.findByAltText("diagram.svg")) as HTMLImageElement;
    expect(img.getAttribute("src")).toBe("blob:svg-preview-1");
    expect(createUrl).toHaveBeenCalledTimes(1);
    const createdBlob = createUrl.mock.calls[0]?.[0] as Blob;
    expect(createdBlob.type).toBe("image/svg+xml");

    unmount();
    expect(revokeUrl).toHaveBeenCalledWith("blob:svg-preview-1");
  });
});

describe("P2-18: WebKeyboardBar、Canvas 折叠卡、输入框与图表尺寸监听", () => {
  it("WebKeyboardBar 发送锁防重发，成功时保留用户继续输入的新后缀", async () => {
    const sendGate = deferred<void>();
    const sendSpy = vi.spyOn(workspace, "sendCdpInput").mockImplementation(() => sendGate.promise);
    const attachedTabRef = { current: "tab-k" };
    let latest = "hello";
    const onChange = vi.fn((next: string) => {
      latest = next;
    });

    const { rerender } = render(
      <WebKeyboardBar value={latest} onChange={onChange} attachedTabRef={attachedTabRef} />,
    );
    const sendBtn = screen.getByRole("button", { name: "输入" }) as HTMLButtonElement;
    fireEvent.click(sendBtn);
    fireEvent.click(sendBtn);
    expect(sendSpy).toHaveBeenCalledTimes(1);
    expect(sendBtn.disabled).toBe(true);

    // 发送期间用户继续追加输入 " world"
    latest = "hello world";
    rerender(<WebKeyboardBar value={latest} onChange={onChange} attachedTabRef={attachedTabRef} />);

    await act(async () => {
      sendGate.resolve();
      await Promise.resolve();
    });
    expect(onChange).toHaveBeenCalledWith(" world");
    expect(sendBtn.disabled).toBe(false);
  });

  it("Canvas 折叠 Card 不丢首节点且支持单节点 CardHeader，TextField 失焦回填受控值，Chart 从空态恢复正确绑定 ResizeObserver", () => {
    const renderer = { onEvent: vi.fn(), onOpenLink: vi.fn() };
    const tree = {
      marker: "mesh-canvas-node" as const,
      type: "Stack",
      props: {
        children: [
          {
            marker: "mesh-canvas-node" as const,
            type: "Card",
            props: {
              collapsible: true,
              open: true,
              children: [
                {
                  marker: "mesh-canvas-node" as const,
                  type: "Text",
                  props: { children: "首段内容" },
                },
                {
                  marker: "mesh-canvas-node" as const,
                  type: "Text",
                  props: { children: "次段内容" },
                },
              ],
            },
          },
          {
            marker: "mesh-canvas-node" as const,
            type: "Card",
            props: {
              collapsible: true,
              children: {
                marker: "mesh-canvas-node" as const,
                type: "CardHeader",
                props: { title: "单节点标题" },
              },
            },
          },
          {
            marker: "mesh-canvas-node" as const,
            type: "TextInput",
            props: { value: "规范值", placeholder: "输入测试", onChange: { event: "1" } },
          },
        ],
      },
    };
    const makeTree = (val: string) => ({
      ...tree,
      props: {
        children: [
          tree.props.children[0],
          tree.props.children[1],
          {
            marker: "mesh-canvas-node" as const,
            type: "TextInput",
            props: { value: val, placeholder: "输入测试", onChange: { event: "1" } },
          },
        ],
      },
    });
    const view = render(<CanvasContent value={makeTree("规范值")} renderer={renderer} />);
    expect(screen.getByText("首段内容")).toBeTruthy();
    expect(screen.getByText("次段内容")).toBeTruthy();
    expect(screen.getByText("单节点标题")).toBeTruthy();

    const input = screen.getByPlaceholderText("输入测试") as HTMLInputElement;
    fireEvent.focus(input);
    fireEvent.change(input, { target: { value: "临时脏值" } });
    expect(input.value).toBe("临时脏值");
    // Worker 尚未回包期间失焦不丢字；后续远端 value 同步到达后再对齐规范值。
    fireEvent.blur(input);
    expect(input.value).toBe("临时脏值");
    view.rerender(<CanvasContent value={makeTree("已规范化值")} renderer={renderer} />);
    expect(input.value).toBe("已规范化值");

    // CanvasChart 从空数据恢复后通过回调 ref 挂载 ResizeObserver
    const observed: Element[] = [];
    class FakeResizeObserver {
      observe(el: Element) {
        observed.push(el);
      }
      disconnect() {}
    }
    vi.stubGlobal("ResizeObserver", FakeResizeObserver);

    const { rerender } = render(
      <CanvasChart type="BarChart" props={{ categories: [], series: [] }} />,
    );
    expect(observed).toHaveLength(0);
    rerender(
      <CanvasChart
        type="BarChart"
        props={{ categories: ["A"], series: [{ name: "S", data: [10] }] }}
      />,
    );
    expect(observed).toHaveLength(1);
  });
});

it("大文件按首轮实测行高定位，隐藏后可见和重复搜索也能定位", () => {
  let height = 0;
  let measure = () => {};
  vi.stubGlobal(
    "ResizeObserver",
    class {
      constructor(cb: () => void) {
        measure = cb;
      }
      observe() {}
      disconnect() {}
    },
  );
  vi.spyOn(Element.prototype, "clientHeight", "get").mockImplementation(() => height);
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue(
    new DOMRect(0, 0, 450, 17.825),
  );
  const lines = Array<string>(1400).fill("abc");
  const code = (activeSearchLine: number | null) => (
    <VirtualCodeLines
      filePath="big.ts"
      lines={lines}
      sourceLength={5600}
      lang={null}
      targetLine={1000}
      endLine={1000}
      matchedLineSet={new Set()}
      activeSearchLine={activeSearchLine}
      searchJumpKey={0}
    />
  );
  const view = render(code(null));
  const box = view.container.firstElementChild as HTMLElement;
  expect(box.scrollTop).toBe(0);
  height = 600;
  act(measure);
  expect(box.scrollTop).toBeCloseTo(999 * 17.825 - 300);
  expect(box.querySelector('[data-code-line="1000"]')).not.toBeNull();
  view.rerender(code(300));
  expect(box.scrollTop).toBeCloseTo(299 * 17.825 - 300);
  view.rerender(code(null));
  box.scrollTop = 0;
  view.rerender(code(300));
  expect(box.scrollTop).toBeCloseTo(299 * 17.825 - 300);
  view.unmount();
  const visible = render(code(null));
  expect(visible.container.querySelector('[data-code-line="1000"]')).not.toBeNull();
});

it("全屏文件打开更多菜单后，Escape 只关闭最上层", () => {
  const file: FileContent = {
    path: "a.txt",
    content: "文件内容",
    binary: false,
    truncated: false,
    size: 4,
    mime_type: null,
    data_base64: null,
  };
  const view = render(
    <FilePreviewPane sessionId="s" file={file} onBack={vi.fn()} onRefresh={vi.fn()} />,
  );
  fireEvent.click(view.getByTitle("全屏阅读"));
  fireEvent.click(view.getByTitle("更多操作"));
  expect(document.querySelector("[data-mesh-popover]")).not.toBeNull();
  fireEvent.keyDown(window, { key: "Escape" });
  expect(document.querySelector("[data-mesh-popover]")).toBeNull();
  expect(view.getByTitle("退出全屏")).toBeTruthy();
  fireEvent.keyDown(window, { key: "Escape" });
  expect(view.getByTitle("全屏阅读")).toBeTruthy();
});

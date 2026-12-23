// 新增交互与体验打磨回归：额度条、内联 Diff、变更汇总、无缝排队托盘、拒绝说明、Callout/公式复制、暗色 Mermaid 对比度、滚动记忆、监听端口与全文搜索。

import { createRef } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ApprovalCard } from "../src/components/DecisionCards";
import { extractLatexSelectionText } from "../src/components/katexCopy";
import { Markdown } from "../src/components/Markdown";
import {
  fixMermaidDarkContrast,
  parseCssColor,
  svgElementToDataUrl,
} from "../src/components/mermaidContrast";
import { ToolCard } from "../src/components/ToolCard";
import type { Command, ProviderQuota, Reply, SessionProcessEntry } from "../src/protocol";
import { send } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { setQueueHeld } from "../src/state/queueMeta";
import { ingest, useMesh } from "../src/state/store";
import type { Part } from "../src/state/types";
import { Flow } from "../src/views/chat/Flow";
import {
  clearScrollMemory,
  readScrollPosition,
  rememberScrollPosition,
} from "../src/views/chat/scrollMemory";
import { collectTurnFileChanges, TurnChangesBar } from "../src/views/chat/TurnChangesBar";
import { compressImageIfNeeded, computeScaledSize } from "../src/views/composer/imageCompress";
import { QueueTray } from "../src/views/composer/QueueTray";
import { QuickSwitcher } from "../src/views/sidebar/QuickSwitcher";
import { summarizeQuotaStrip } from "../src/views/sidebar/QuotaStrip";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testFile, testSession, testTimeline } from "./fixtures/domain";

let stopConn: (() => void) | null = null;

afterEach(() => {
  stopConn?.();
  stopConn = null;
  cleanup();
  clearScrollMemory();
  setQueueHeld("s1", false);
  resetMeshState();
});

describe("Orca 级体验与 7 项核心能力回归", () => {
  it("侧栏额度摘要始终并排输出三家主厂商并挑出最紧缺桶", () => {
    const quotas: ProviderQuota[] = [
      {
        provider: "claude",
        logged_in: true,
        plan_label: "Max",
        checked_at: 1000,
        buckets: [{ label: "5 小时窗口", remaining_percent: 8, resets_at: null }],
      },
      {
        provider: "codex",
        logged_in: true,
        plan_label: "Plus",
        checked_at: 1000,
        buckets: [
          { label: "5 小时窗口", remaining_percent: 62, resets_at: null },
          { label: "周额度", remaining_percent: 18, resets_at: null },
        ],
      },
    ];
    const items = summarizeQuotaStrip(quotas);
    expect(items).toHaveLength(3);
    expect(items[0]).toMatchObject({ provider: "codex", remaining: 18 });
    expect(items[1]).toMatchObject({ provider: "agy", remaining: null });
    expect(items[2]).toMatchObject({ provider: "claude", remaining: 8 });
  });

  it("ToolCard 展开编辑类 unified diff 渲染结构化双栏 Diff，TurnChangesBar 完整汇总三文件并点击直达 Diff 审阅", () => {
    const diff = [
      "diff --git a/src/app.ts b/src/app.ts",
      "--- a/src/app.ts",
      "+++ b/src/app.ts",
      "@@ -1,3 +1,4 @@",
      " const a = 1;",
      "-const b = 2;",
      "+const b = 20;",
      "+const c = 3;",
    ].join("\n");

    render(
      <ToolCard name="Edit" input="Edit src/app.ts" output={diff} ok={true} duration="12ms" />,
    );
    fireEvent.click(screen.getByRole("button"));
    expect(document.querySelector('[data-diff-file="src/app.ts"]')).not.toBeNull();

    const parts: Part[] = [
      {
        kind: "tool",
        id: "t1",
        name: "Edit",
        input: "Edit src/app.ts",
        output: diff,
        ok: true,
        startedAt: 1,
        durationMs: 12,
      },
      {
        kind: "tool",
        id: "t2",
        name: "edit_file",
        input: "Edited /repo/vllm/envs.py (2 edits)",
        output: "Made 2 replacements in /repo/vllm/envs.py starting at line 10 (+9/-5 lines).",
        ok: true,
        startedAt: 2,
        durationMs: 6,
      },
      {
        kind: "tool",
        id: "t3",
        name: "write_file",
        input: "Write README.md",
        output: "Created file README.md",
        ok: true,
        startedAt: 3,
        durationMs: 4,
      },
    ];
    const summary = collectTurnFileChanges(parts, "/repo");
    expect(
      summary.files.map((f) => ({ path: f.path, added: f.added, removed: f.removed })),
    ).toEqual([
      { path: "src/app.ts", added: 2, removed: 1 },
      { path: "vllm/envs.py", added: 9, removed: 5 },
      { path: "README.md", added: 0, removed: 0 },
    ]);
    expect(summary.totalAdded).toBe(11);
    expect(summary.totalRemoved).toBe(6);
    expect(summary.files[0]?.diff).toContain("+const c = 3;");

    useMesh.setState({ sessions: [testSession({ id: "s1", cwd: "/repo" })] });
    const view = render(<TurnChangesBar sessionId="s1" parts={parts} />);
    expect(screen.getByText("修改了 3 个文件")).toBeTruthy();
    fireEvent.click(screen.getByText("修改了 3 个文件"));
    expect(screen.getByText("app.ts")).toBeTruthy();
    expect(screen.getByText("envs.py")).toBeTruthy();
    expect(screen.getByText("README.md")).toBeTruthy();

    // 点击文件行直达 Diff 审阅视图（附带本轮 fallbackDiff），点右侧源文件图标打开源码视图。
    fireEvent.click(screen.getByTitle("审阅 src/app.ts 的代码变更"));
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "src/app.ts",
      initialDiff: true,
    });
    expect(useMesh.getState().fileOpenRequest?.fallbackDiff).toContain("+const c = 3;");

    fireEvent.click(screen.getByTitle("查看源文件 vllm/envs.py"));
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "vllm/envs.py",
    });
    expect(useMesh.getState().fileOpenRequest?.initialDiff).toBeUndefined();
    view.unmount();
  });

  it("QueueTray 支持原地编辑、搁置态继续队列与静默删除", async () => {
    const onEdit = vi.fn(async () => true);
    const onDelete = vi.fn();
    const onResume = vi.fn(async () => true);
    const onSendNow = vi.fn();

    render(
      <QueueTray
        sessionId="s1"
        queue={[{ id: "q1", text: "第一条排队", images: [], queued_at: 10 }]}
        held={true}
        interactive={true}
        archived={false}
        onSendNow={onSendNow}
        onEdit={onEdit}
        onDelete={onDelete}
        onResume={onResume}
      />,
    );

    expect(screen.getByText("队列已暂停 · 1 条")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "继续队列" }));
    await waitFor(() => expect(onResume).toHaveBeenCalledTimes(1));

    fireEvent.click(screen.getByTitle("编辑排队消息"));
    const input = screen.getByLabelText("编辑排队消息") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "修改后内容" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(onEdit).toHaveBeenCalledWith("q1", "修改后内容"));

    fireEvent.click(screen.getByTitle("删除排队消息"));
    expect(onDelete).toHaveBeenCalledWith(expect.objectContaining({ id: "q1" }));
  });

  it("ApprovalCard 默认折叠拒绝说明，展开输入后提交 deny + reason", async () => {
    const onDecide = vi.fn();
    render(
      <ApprovalCard
        tool="Bash"
        command="rm -rf dist"
        reason="清理构建目录"
        decision={null}
        by="human"
        cancelled={false}
        onDecide={onDecide}
      />,
    );

    expect(screen.queryByLabelText("拒绝原因")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "拒绝并说明" }));
    const input = screen.getByLabelText("拒绝原因") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "只删 dist/assets 不要整目录删" } });
    fireEvent.click(screen.getByRole("button", { name: "拒绝并发送" }));
    await waitFor(() =>
      expect(onDecide).toHaveBeenCalledWith("deny", "只删 dist/assets 不要整目录删"),
    );
  });

  it("GitHub Callout 正确渲染语义提示框，KaTeX 选区复制还原 LaTeX 源码", () => {
    const md = ["> [!WARNING]", "> 注意检查环境变量", "", "> 普通引用"].join("\n");
    const { container } = render(<Markdown text={md} />);
    const callout = container.querySelector('[data-callout="warning"]');
    expect(callout).not.toBeNull();
    expect(callout?.textContent).toContain("注意");
    expect(callout?.textContent).toContain("注意检查环境变量");
    expect(container.querySelector("blockquote")?.textContent).toContain("普通引用");

    // 构造模拟 KaTeX 节点，验证选区提取还原 `$E = mc^2$`。
    const host = document.createElement("div");
    host.innerHTML =
      '结果 <span class="katex"><annotation encoding="application/x-tex">E = mc^2</annotation><span>E=mc2</span></span> 完成';
    document.body.appendChild(host);
    const range = document.createRange();
    range.selectNodeContents(host);
    const sel = window.getSelection();
    sel?.removeAllRanges();
    sel?.addRange(range);
    expect(extractLatexSelectionText(host)).toBe("结果 $E = mc^2$ 完成");
    sel?.removeAllRanges();
    host.remove();
  });

  it("暗色 Mermaid 对比度修正把浅底节点文字转暗色，且可无损导出 SVG Data URL", () => {
    expect(parseCssColor("#fef08a")).toEqual([254, 240, 138]);
    expect(parseCssColor("rgb(16, 20, 24)")).toEqual([16, 20, 24]);

    const doc = new DOMParser().parseFromString(
      '<svg viewBox="0 0 200 100"><g><rect style="fill:#fef08a"/><text fill="#ffffff">浅底节点</text></g><g><rect fill="#111112"/><text fill="#111111">深底节点</text></g></svg>',
      "image/svg+xml",
    );
    const svg = doc.documentElement;
    fixMermaidDarkContrast(svg);
    const texts = svg.querySelectorAll("text");
    expect(texts[0]?.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    expect(texts[1]?.getAttribute("fill")).toBe("rgb(236, 236, 238)");

    const dataUrl = svgElementToDataUrl(svg);
    expect(dataUrl.startsWith("data:image/svg+xml;base64,")).toBe(true);
  });

  it("scrollMemory 遵守 32 条 LRU 淘汰并在命中时刷新热度", () => {
    for (let i = 0; i < 32; i += 1) {
      rememberScrollPosition(`h:s${i}`, { top: i * 10, anchorKey: `e${i}`, anchorOffset: 0 });
    }
    // 命中 s0 将其刷新为最新，再插入 s32 应淘汰 s1 而保留 s0。
    expect(readScrollPosition("h:s0")?.top).toBe(0);
    rememberScrollPosition("h:s32", { top: 320, anchorKey: "e32", anchorOffset: 0 });
    expect(readScrollPosition("h:s0")?.top).toBe(0);
    expect(readScrollPosition("h:s1")).toBeNull();
    expect(readScrollPosition("h:s32")?.top).toBe(320);
  });

  it("QuickSwitcher 展示待审批摘要并融合 FTS5 对话内容命中且去重", async () => {
    const s1 = testSession({
      id: "s1",
      title: "普通标题",
      updated_at: 200,
      status: "waiting_approval",
      pending_summary: "Bash: cargo test",
    });
    const s2 = testSession({ id: "s2", title: "架构讨论", updated_at: 100 });
    const hub = testHub("hub-a", "Hub A");
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [hub],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: hub.hubId,
          connection: testConnectedState("hub-a", "Hub A"),
        });
      },
      getHubState: async () => testConnectedState("hub-a", "Hub A"),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "search_sessions") {
          return {
            type: "search_sessions",
            hits: [
              {
                session_id: "s2",
                title: "架构讨论",
                cwd: "/repo/mesh",
                archived: false,
                updated_at: 100,
                snippet: "这里提到了 FTS5 全文搜索实现细节",
              },
            ],
          };
        }
        return defaultHubReply(cmd, { name: "Hub A", sessions: [s1, s2] });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    render(<QuickSwitcher open={true} onClose={() => undefined} />);
    expect(screen.getByText("Bash: cargo test")).toBeTruthy();

    fireEvent.change(screen.getByLabelText("搜索会话"), { target: { value: "FTS5" } });
    await waitFor(() => expect(screen.getByText("对话内容命中")).toBeTruthy());
    expect(screen.getByText("这里提到了 FTS5 全文搜索实现细节")).toBeTruthy();
  });

  it("TasksTab 展示会话进程监听端口胶囊并支持一键在工作区网页打开", async () => {
    const s1 = testSession({ id: "s1", title: "前端联调", updated_at: 200 });
    const hub = testHub("hub-a", "Hub A");
    const proc: SessionProcessEntry = {
      pid: 4242,
      ppid: 1,
      command: "node vite --port 5173",
      cpu_percent_tenths: 12,
      memory_bytes: 64 * 1024 * 1024,
      elapsed: "00:42",
      is_root: false,
      listening_ports: [5173],
    };
    const cmds: Command[] = [];
    let createdTab = false;
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [hub],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: hub.hubId,
          connection: testConnectedState("hub-a", "Hub A"),
        });
      },
      getHubState: async () => testConnectedState("hub-a", "Hub A"),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        cmds.push(cmd);
        if (cmd.type === "session_process_tree") {
          return { type: "session_process_tree", processes: [proc] };
        }
        if (cmd.type === "web_browser_ensure") {
          return { type: "web_browser", port: 9222, headed: false, targets: [] };
        }
        if (cmd.type === "web_cdp_new_tab") {
          createdTab = true;
          return {
            type: "web_cdp_target",
            id: "tab-5173",
            title: "Vite App",
            url: cmd.url ?? "http://127.0.0.1:5173",
            ws_url: "ws://127.0.0.1:9222/devtools/page/tab-5173",
          };
        }
        if (cmd.type === "web_cdp_targets") {
          return {
            type: "web_cdp_targets",
            targets: createdTab
              ? [
                  {
                    id: "tab-5173",
                    title: "Vite App",
                    url: "http://127.0.0.1:5173",
                    ws_url: "ws://127.0.0.1:9222/devtools/page/tab-5173",
                  },
                ]
              : [],
          };
        }
        return defaultHubReply(cmd, { name: "Hub A", sessions: [s1] });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    render(<TasksTab session={s1} active={true} />);
    fireEvent.click(screen.getByRole("button", { name: /会话进程树/ }));
    await waitFor(() => expect(screen.getByText(":5173")).toBeTruthy());

    fireEvent.click(screen.getByTitle("在工作区网页打开 http://127.0.0.1:5173"));
    await waitFor(() =>
      expect(cmds).toContainEqual({
        type: "web_cdp_new_tab",
        port: 9222,
        session_id: "s1",
        url: "http://127.0.0.1:5173",
      }),
    );
    expect(useMesh.getState().panels.s1?.tab).toBe("web:tab-5173");

    // 再次点击同端口复用已有标签，不重复新建标签页
    fireEvent.click(screen.getByTitle("在工作区网页打开 http://127.0.0.1:5173"));
    await waitFor(() => expect(useMesh.getState().panels.s1?.tab).toBe("web:tab-5173"));
    expect(cmds.filter((c) => c.type === "web_cdp_new_tab")).toHaveLength(1);
  });

  it("客户端图片压缩正确计算缩放尺寸，并跳过小图与 GIF 动图", async () => {
    expect(computeScaledSize(4000, 3000)).toEqual({ width: 2048, height: 1536, scaled: true });
    expect(computeScaledSize(1260, 2800)).toEqual({ width: 922, height: 2048, scaled: true });
    expect(computeScaledSize(1024, 768)).toEqual({ width: 1024, height: 768, scaled: false });

    const smallPng = new File([new Uint8Array(1024)], "small.png", { type: "image/png" });
    expect(await compressImageIfNeeded(smallPng, "image/png")).toEqual({
      blob: smallPng,
      mime: "image/png",
    });

    const bigGif = new File([new Uint8Array(600 * 1024)], "anim.gif", { type: "image/gif" });
    expect(await compressImageIfNeeded(bigGif, "image/gif")).toEqual({
      blob: bigGif,
      mime: "image/gif",
    });
  });

  it("空闲态发送带图消息立刻显示乐观发送中气泡，收到服务端 UserMessage 后无缝切换", async () => {
    const s1 = testSession({ id: "s1", title: "移动端发图测试", updated_at: 200 });
    const hub = testHub("hub-a", "Hub A");
    const sendGate = deferred<Reply>();
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [hub],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: hub.hubId,
          connection: testConnectedState("hub-a", "Hub A"),
        });
      },
      getHubState: async () => testConnectedState("hub-a", "Hub A"),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "send_message") return sendGate.promise;
        return defaultHubReply(cmd, { name: "Hub A", sessions: [s1] });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    useMesh.setState((s) => ({
      timelines: {
        ...s.timelines,
        s1: testTimeline([], { firstSeq: null, lastSeq: 0 }),
      },
    }));

    function LiveFlow() {
      const entries = useMesh((s) => s.timelines.s1?.entries ?? []);
      return (
        <Flow
          session={s1}
          entries={entries}
          loaded={true}
          loadingMore={false}
          range={{ start: 0, end: Math.max(0, entries.length - 1), topPx: 0, bottomPx: 0 }}
          topSpacerRef={createRef<HTMLDivElement>()}
          bottomSpacerRef={createRef<HTMLDivElement>()}
        />
      );
    }

    render(<LiveFlow />);
    const img = { name: "screen.webp", mime_type: "image/webp", data_base64: "UklGRg==" };
    let sendingPromise!: Promise<boolean>;
    act(() => {
      sendingPromise = send("s1", "看下这个截图", [img], false, {
        text: "看下这个截图",
        images: [img],
      });
    });

    // RPC 仍在挂起时，消息流里立刻呈现乐观气泡和“发送中…”状态。
    await waitFor(() => expect(screen.getByText("看下这个截图")).toBeTruthy());
    expect(screen.getByText("发送中…")).toBeTruthy();

    // 服务端事件回流后，无缝切换为正式消息且不再重复展示乐观气泡。
    act(() => {
      ingest([
        {
          seq: 1,
          ts: 1000,
          session_id: "s1",
          event: {
            type: "user_message",
            text: "看下这个截图",
            images: [img],
          },
        },
      ]);
    });
    await waitFor(() => expect(screen.queryByText("发送中…")).toBeNull());
    expect(screen.getAllByText("看下这个截图")).toHaveLength(1);

    sendGate.resolve({ type: "ok" });
    expect(await sendingPromise).toBe(true);
  });

  it("从变更卡自动直达 Diff 但工作区无未提交差异时，自动退回源码预览并给出提示而非停留空白页", async () => {
    const s1 = testSession({ id: "s1", title: "Diff 兜底测试", updated_at: 200 });
    const hub = testHub("hub-a", "Hub A");
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [hub],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: hub.hubId,
          connection: testConnectedState("hub-a", "Hub A"),
        });
      },
      getHubState: async () => testConnectedState("hub-a", "Hub A"),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "workspace_git_diff") {
          return { type: "workspace_git_diff", diff: "", truncated: false, source: "empty" };
        }
        return defaultHubReply(cmd, { name: "Hub A", sessions: [s1] });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const file = testFile("tests/test_strategies.py", "def test_v011():\n    assert True\n");
    render(
      <FilePreviewPane
        sessionId="s1"
        file={file}
        initialDiff={true}
        onBack={() => undefined}
        onRefresh={() => undefined}
      />,
    );

    await waitFor(() =>
      expect(screen.getByText(/工作区暂无未提交 Diff.*已展示最新源码/)).toBeTruthy(),
    );
    expect(screen.getByText(/test_v011/)).toBeTruthy();
  });

  it("TurnChangesBar 将跨项目根的 ../../../ 相对路径还原为绝对路径并直开外部文件预览", () => {
    const s1 = testSession({ id: "s-ext", cwd: "/Users/me/code/org/repo" });
    useMesh.setState({ sessions: [s1], fileOpenRequest: null });
    const parts: Part[] = [
      {
        kind: "tool",
        id: "c-ext",
        name: "write_file",
        input: "../../../.gemini/antigravity-cli/brain/id/p900_exec.py",
        output: "Wrote to ../../../.gemini/antigravity-cli/brain/id/p900_exec.py",
        ok: true,
        startedAt: 1,
        durationMs: 4,
      },
    ];
    const summary = collectTurnFileChanges(parts, s1.cwd);
    expect(summary.files).toEqual([
      { path: "/Users/me/.gemini/antigravity-cli/brain/id/p900_exec.py", added: 0, removed: 0 },
    ]);

    render(<TurnChangesBar sessionId="s-ext" parts={parts} />);
    fireEvent.click(screen.getByRole("button", { name: /修改了 1 个文件/ }));
    expect(screen.queryByRole("button", { name: /查看源文件/ })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /p900_exec\.py.*查看/ }));
    expect(useMesh.getState().fileOpenRequest?.path).toBe(
      "/Users/me/.gemini/antigravity-cli/brain/id/p900_exec.py",
    );
    expect(useMesh.getState().fileOpenRequest?.initialDiff).toBeUndefined();
  });

  it("有改动的 Markdown 文件在 Diff 视图下显示「预览」与「源码」，不出现重复的「预览」按钮", async () => {
    const md = testFile("README.md", "# 标题\n");
    render(
      <FilePreviewPane
        sessionId="s1"
        file={md}
        gitStatus="M"
        initialDiff={true}
        fallbackDiff={"--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-# 旧\n+# 标题\n"}
        onBack={() => undefined}
        onRefresh={() => undefined}
      />,
    );
    expect(screen.getAllByRole("button", { name: "预览" })).toHaveLength(1);
    expect(screen.getAllByRole("button", { name: "源码" })).toHaveLength(1);
    expect(screen.queryByRole("button", { name: "Diff" })).toBeNull();
  });
});

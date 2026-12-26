// 工作区子目录路径、Diff 回切、IME 拦截与画布输入回归。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { clearReviewAnnotations } from "../src/state/reviewAnnotations";
import { useMesh } from "../src/state/store";
import type { FileContent, GitCommitDetail } from "../src/state/types";
import { openWorkspaceCommit, openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { CanvasTextField } from "../src/views/workspace/canvas/canvasFields";
import { CanvasContent } from "../src/views/workspace/canvas/CanvasNodes";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { FilterInput } from "../src/components/FilterInput";
import { GitCommitFilesPanel } from "../src/views/workspace/GitCommitDetail";
import { GitCommitDetailPane, GitDirtyDiffPane } from "../src/views/workspace/GitDiffPanes";
import { GitTab } from "../src/views/workspace/GitTab";
import { WebKeyboardBar } from "../src/views/workspace/WebKeyboardBar";
import { testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testFile, testSession } from "./fixtures/domain";

const SUBDIR_DIFF = [
  "diff --git a/packages/web/src/index.ts b/packages/web/src/index.ts",
  "--- a/packages/web/src/index.ts",
  "+++ b/packages/web/src/index.ts",
  "@@ -1,2 +1,3 @@",
  " export const a = 1;",
  "+export const b = 2;",
  " export const c = 3;",
].join("\n");

beforeEach(() => {
  clearReviewAnnotations("s-sub");
  resetMeshState({
    hubId: "hub-b6-ws",
    connection: testConnectedState("hub-b6-ws", "Hub B6 WS"),
  });
});

afterEach(() => {
  clearReviewAnnotations("s-sub");
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("Git 仓库子目录（repoPrefix 非空）全链路路径一致性", () => {
  it("GitDirtyDiffPane 与 GitCommitDetailPane 引用按钮及选行批注统一换算为工作区相对路径，同时保持 Diff 行高亮", () => {
    const dirtyView = render(
      <GitDirtyDiffPane
        sessionId="s-sub"
        title="packages/web/src/index.ts"
        path="packages/web/src/index.ts"
        repoPrefix="packages/web"
        diff={SUBDIR_DIFF}
        truncated={false}
        onClose={() => undefined}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "引用" }));
    expect(useMesh.getState().composerInsert?.text).toBe("@src/index.ts");
    useMesh.setState({ composerInsert: null });

    // 点击第 2 行行号：选区条显示工作区路径 src/index.ts:L2，且 Diff 行保持 data-selected="true"
    fireEvent.click(screen.getByRole("button", { name: "选择第 2 行" }));
    expect(screen.getByText("src/index.ts:L2")).toBeTruthy();
    expect(dirtyView.container.querySelectorAll('[data-selected="true"]')).toHaveLength(1);

    fireEvent.click(screen.getByRole("button", { name: "直接引用" }));
    expect(useMesh.getState().composerInsert?.text).toBe("@src/index.ts:L2");
    dirtyView.unmount();

    const detail: GitCommitDetail = {
      sha: "1234567890abcdef",
      author: "dev",
      timestamp: 1_700_000_000_000,
      message: "feat: monorepo subdir fix",
      files: [
        { path: "packages/web/src/index.ts", status: "M", additions: 1, deletions: 0 },
        { path: "docs/arch.md", status: "M", additions: 2, deletions: 0 },
      ],
      diff: SUBDIR_DIFF,
      truncated: false,
    };

    const filesView = render(
      <GitCommitFilesPanel
        sessionId="s-sub"
        detail={detail}
        repoPrefix="packages/web"
        now={1_700_000_060_000}
        filter=""
        onFilterChange={() => undefined}
        onSelectFile={() => undefined}
      />,
    );

    const quoteBtns = screen.getAllByTitle("引用文件路径");
    useMesh.setState({ composerInsert: null });
    fireEvent.click(quoteBtns[0]!);
    expect(useMesh.getState().composerInsert?.text).toBe("@src/index.ts");
    useMesh.setState({ composerInsert: null });
    fireEvent.click(quoteBtns[1]!);
    expect(useMesh.getState().composerInsert?.text).toBe("@../../docs/arch.md");
    filesView.unmount();

    const commitView = render(
      <GitCommitDetailPane
        sessionId="s-sub"
        sha={detail.sha}
        filePath="packages/web/src/index.ts"
        repoPrefix="packages/web"
        diff={SUBDIR_DIFF}
        truncated={false}
        loading={false}
        error={null}
        onClose={() => undefined}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "选择第 2 行" }));
    expect(screen.getByText("src/index.ts:L2")).toBeTruthy();
    expect(commitView.container.querySelectorAll('[data-selected="true"]')).toHaveLength(1);
  });

  it("FileDiffView 拆分 workspacePath 与 gitQueryPath，请求用仓库路径而选行引用/批注归属用工作区路径", async () => {
    const diffSpy = vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: SUBDIR_DIFF,
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    });

    const file: FileContent = {
      ...testFile("src/index.ts", "export const a = 1;\nexport const b = 2;\n"),
      git_status: "M",
      git_path: "packages/web/src/index.ts",
      git_staged: false,
    };

    const view = render(
      <FilePreviewPane
        sessionId="s-sub"
        file={file}
        gitStatus="M"
        gitPath="packages/web/src/index.ts"
        initialDiff
        onBack={() => undefined}
        onRefresh={() => undefined}
      />,
    );

    await screen.findByText("+export const b = 2;");
    expect(diffSpy).toHaveBeenCalledWith("s-sub", "packages/web/src/index.ts", {
      scope: "auto",
      pathInRepo: true,
      baseSha: undefined,
      headSha: undefined,
    });

    // 选行并Shift扩展区间：Diff 行正常高亮，选区与批注回流一律使用 src/index.ts 而非 packages/web/src/index.ts
    fireEvent.click(screen.getByRole("button", { name: "选择第 1 行" }));
    fireEvent.click(screen.getByRole("button", { name: "选择第 2 行" }), { shiftKey: true });
    expect(screen.getByText("src/index.ts:L1-L2")).toBeTruthy();
    expect(view.container.querySelectorAll('[data-selected="true"]')).toHaveLength(2);

    fireEvent.click(screen.getByRole("button", { name: "添加批注" }));
    fireEvent.change(screen.getByPlaceholderText(/输入行内审查批注/), {
      target: { value: "核对子目录导出" },
    });
    fireEvent.click(screen.getByRole("button", { name: "暂存批注" }));
    fireEvent.click(screen.getByRole("button", { name: "一键汇总回流输入框" }));
    expect(useMesh.getState().composerInsert?.text).toContain(
      "@src/index.ts:L1-L2：核对子目录导出",
    );
    expect(useMesh.getState().composerInsert?.text).not.toContain("packages/web");

    // 单独挂载 FileDiffView 验证直接传 path + gitPath 行为一致
    view.unmount();
    render(
      <FileDiffView
        sessionId="s-sub"
        path="src/index.ts"
        gitPath="packages/web/src/index.ts"
        refreshTick={0}
      />,
    );
    await screen.findByText("+export const b = 2;");
  });

  it("GitTab 打开提交详情支持工作区相对 focusFile 匹配（兼容 loadGitGraph 晚于 loadGitCommit 返回）", async () => {
    const session = testSession({ id: "s-sub", cwd: "/repo/packages/web" });
    useMesh.setState({ sessions: [session], activeId: session.id });

    const graphGate = deferred<workspace.GitGraphResult>();
    vi.spyOn(workspace, "loadGitGraph").mockImplementation(() => graphGate.promise);
    vi.spyOn(workspace, "loadGitCommit").mockImplementation(async (_sid, sha, file) => ({
      sha,
      author: "dev",
      timestamp: 1_700_000_000_000,
      message: "fix: match workspace focusFile",
      files: file
        ? []
        : [
            { path: "packages/other/a.ts", status: "M", additions: 1, deletions: 0 },
            { path: "packages/web/src/index.ts", status: "M", additions: 2, deletions: 0 },
          ],
      diff: file === "packages/web/src/index.ts" ? SUBDIR_DIFF : "",
      truncated: false,
    }));

    render(<GitTab session={session} active />);
    openWorkspaceCommit(session.id, "abcdef1234567890", "src/index.ts");

    await screen.findByText("fix: match workspace focusFile");
    // 此时 loadGitGraph 尚未返回，随后返回 repo_prefix: "packages/web"，应自动聚焦过滤到 packages/web/src/index.ts
    await act(async () => {
      graphGate.resolve({
        branch: "main",
        repo_prefix: "packages/web",
        dirty_files: [],
        dirty_dirs: [],
        branches: [],
        commits: [],
      });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.getByText("+export const b = 2;")).toBeTruthy();
    });
    expect(screen.queryByText("+newOther")).toBeNull();
  });
});

describe("文件预览 Diff 回切、输入法同帧拦截与画布输入框防丢字", () => {
  it("文件预览处于 Diff 模式时，点击无行号文件链接或查看源文件自动回切源码/富预览视图", async () => {
    const session = testSession({ id: "s-sub", cwd: "/repo" });
    useMesh.setState({ sessions: [session], activeId: session.id });

    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, p) => ({
      ...testFile(p, p.endsWith(".md") ? "# 文档标题\n正文内容\n" : "export const v = 42;\n"),
      git_status: "M",
    }));
    vi.spyOn(workspace, "loadGitDiff").mockImplementation(async (_sid, p) => ({
      diff: `--- a/${p}\n+++ b/${p}\n@@ -1 +1 @@\n-old\n+diffLineFor_${p}\n`,
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    }));

    render(<FilesTab session={session} active />);

    // 1) 代码文件先以 Diff 打开 -> 再通过无行号 openWorkspaceFile 打开同文件 -> 自动回切源码视图
    openWorkspaceFile(session.id, "src/app.ts", undefined, undefined, { initialDiff: true });
    await screen.findByText("+diffLineFor_src/app.ts");
    openWorkspaceFile(session.id, "src/app.ts");
    await waitFor(() => {
      expect(screen.queryByText("+diffLineFor_src/app.ts")).toBeNull();
    });
    expect(screen.getByText(/export/)).toBeTruthy();

    // 2) Markdown 文件手动切到 Diff 后 -> 再通过无行号 openWorkspaceFile 打开同文件 -> 自动回切渲染预览视图
    openWorkspaceFile(session.id, "README.md");
    await screen.findByRole("heading", { name: "文档标题" });
    fireEvent.click(screen.getByRole("button", { name: "Diff" }));
    await screen.findByText("+diffLineFor_README.md");

    openWorkspaceFile(session.id, "README.md");
    expect(await screen.findByRole("heading", { name: "文档标题" })).toBeTruthy();
  });

  it("FilterInput 与 WebKeyboardBar 接入 useCompositionGuard 拦截中文输入法同帧伴随 Enter 与 Escape", () => {
    // 1) FilterInput: compositionend 后 24ms 内的伴随 Escape 不清空输入、伴随 Enter 不误触发外部 onKeyDown
    let filterVal = "已输入关键词";
    const onFilterChange = vi.fn((next: string) => {
      filterVal = next;
    });
    const onFilterKeyDown = vi.fn();
    const filterView = render(
      <FilterInput
        value={filterVal}
        placeholder="过滤…"
        onChange={onFilterChange}
        onKeyDown={onFilterKeyDown}
      />,
    );
    const filterInput = screen.getByPlaceholderText("过滤…");

    const fireTimed = (el: Element, ev: Event, timeStamp: number) => {
      Object.defineProperty(ev, "timeStamp", { value: timeStamp });
      act(() => {
        el.dispatchEvent(ev);
      });
    };

    fireEvent.compositionStart(filterInput);
    const compEnd1 = new CompositionEvent("compositionend", { bubbles: true });
    fireTimed(filterInput, compEnd1, 1000);
    const postEsc = new KeyboardEvent("keydown", {
      key: "Escape",
      bubbles: true,
      cancelable: true,
    });
    fireTimed(filterInput, postEsc, 1010);
    expect(onFilterKeyDown).not.toHaveBeenCalled();
    expect(onFilterChange).not.toHaveBeenCalled();

    // 紧随其后的真实用户 Escape 正常清空过滤词
    const realEsc = new KeyboardEvent("keydown", {
      key: "Escape",
      bubbles: true,
      cancelable: true,
    });
    fireTimed(filterInput, realEsc, 1050);
    expect(onFilterKeyDown).toHaveBeenCalledTimes(1);
    expect(onFilterChange).toHaveBeenCalledWith("");
    filterView.unmount();

    // 2) WebKeyboardBar: compositionend 后 24ms 内的伴随 Enter 不触发 sendCdpInput 提交
    const cdpSpy = vi.spyOn(workspace, "sendCdpInput").mockResolvedValue(undefined);
    const tabRef = { current: "cdp-tab-1" };
    render(<WebKeyboardBar value="你好" onChange={() => undefined} attachedTabRef={tabRef} />);
    const webInput = screen.getByPlaceholderText("输入文字到页面焦点…");

    fireEvent.compositionStart(webInput);
    const compEnd2 = new CompositionEvent("compositionend", { bubbles: true });
    fireTimed(webInput, compEnd2, 2000);
    const postEnter = new KeyboardEvent("keydown", {
      key: "Enter",
      bubbles: true,
      cancelable: true,
    });
    fireTimed(webInput, postEnter, 2012);
    expect(cdpSpy).not.toHaveBeenCalled();

    // 超过拦截窗口后的真实 Enter 正常发送到 CDP
    const realEnter = new KeyboardEvent("keydown", {
      key: "Enter",
      bubbles: true,
      cancelable: true,
    });
    fireTimed(webInput, realEnter, 2060);
    expect(cdpSpy).toHaveBeenCalledWith("cdp-tab-1", { kind: "text", text: "你好" });
  });

  it("CanvasTextField 严格区分受控与非受控模式，且受控输入在 Worker 回包前 onBlur 不丢字", () => {
    const renderer = { onEvent: vi.fn(), onOpenLink: vi.fn() };

    // 1) 非受控模式（value 未定义，按 defaultValue 初始化）：重绘与失焦均不清空用户输入
    const makeUncontrolledTree = (tick: number) => ({
      marker: "mesh-canvas-node" as const,
      type: "Stack",
      props: {
        children: [
          { marker: "mesh-canvas-node" as const, type: "Text", props: { children: `帧-${tick}` } },
          {
            marker: "mesh-canvas-node" as const,
            type: "TextInput",
            props: {
              defaultValue: "默认草稿",
              placeholder: "非受控单行",
              onChange: { event: "101" },
            },
          },
          {
            marker: "mesh-canvas-node" as const,
            type: "TextArea",
            props: { defaultValue: "多行初值", placeholder: "非受控多行" },
          },
        ],
      },
    });

    const unctrlView = render(
      <CanvasContent value={makeUncontrolledTree(1)} renderer={renderer} />,
    );
    const singleInput = screen.getByPlaceholderText("非受控单行") as HTMLInputElement;
    const multiInput = screen.getByPlaceholderText("非受控多行") as HTMLTextAreaElement;
    expect(singleInput.value).toBe("默认草稿");
    expect(multiInput.value).toBe("多行初值");

    fireEvent.focus(singleInput);
    fireEvent.change(singleInput, { target: { value: "用户自由输入" } });
    expect(renderer.onEvent).toHaveBeenCalledWith("101", "用户自由输入");
    fireEvent.blur(singleInput);
    expect(singleInput.value).toBe("用户自由输入");

    unctrlView.rerender(<CanvasContent value={makeUncontrolledTree(2)} renderer={renderer} />);
    expect(singleInput.value).toBe("用户自由输入");
    unctrlView.unmount();

    // 2) 受控模式：输入发往 Worker 在途期间立即失焦保留本地新值，收到远端 props.value 同步或无在途输入失焦时精确对齐
    const onChange = vi.fn();
    const ctrlView = render(
      <CanvasTextField
        props={{ value: "hel", placeholder: "受控单行" }}
        multiline={false}
        onChange={onChange}
      />,
    );
    const ctrlInput = screen.getByPlaceholderText("受控单行") as HTMLInputElement;
    expect(ctrlInput.value).toBe("hel");

    // 用户输入 "hello" 后立刻失焦（此时 Worker 尚未返回新 props.value）：绝不能回退丢掉 "lo"
    fireEvent.focus(ctrlInput);
    fireEvent.change(ctrlInput, { target: { value: "hello" } });
    fireEvent.blur(ctrlInput);
    expect(ctrlInput.value).toBe("hello");

    // 随后 Worker 回包将 props.value 更新为大写规范值 "HELLO"：失焦态立即同步对齐
    ctrlView.rerender(
      <CanvasTextField
        props={{ value: "HELLO", placeholder: "受控单行" }}
        multiline={false}
        onChange={onChange}
      />,
    );
    expect(ctrlInput.value).toBe("HELLO");

    // 聚焦期间无在途未回包输入时，若远端推送新值 "EXTERNAL"，失焦后立即对齐到 "EXTERNAL"
    fireEvent.focus(ctrlInput);
    ctrlView.rerender(
      <CanvasTextField
        props={{ value: "EXTERNAL", placeholder: "受控单行" }}
        multiline={false}
        onChange={onChange}
      />,
    );
    expect(ctrlInput.value).toBe("HELLO");
    fireEvent.blur(ctrlInput);
    expect(ctrlInput.value).toBe("EXTERNAL");
  });
});

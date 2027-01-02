// 文件预览与差异顶栏的路径面包屑拆分、目录点击跳转展开定位与跨面板定位回归测试。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useMesh } from "../src/state/store";
import type { FileEntry, Session } from "../src/state/types";
import { openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { FilePreviewHeader } from "../src/views/workspace/FilePreviewHeader";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitDirtyDiffPane } from "../src/views/workspace/GitDiffPanes";
import {
  extractParentDir,
  PathBreadcrumbs,
  splitPathBreadcrumbs,
} from "../src/views/workspace/PathBreadcrumbs";
import { testFile as makeFile } from "./fixtures/domain";
import { bootMockBridge } from "./fixtures/stubs";

function dirEntry(path: string, name: string): FileEntry {
  return { name, path, is_dir: true, size: 0 };
}

function fileEntry(path: string, name: string, size = 42): FileEntry {
  return { name, path, is_dir: false, size };
}

describe("路径面包屑拆分与点击跳转目录", () => {
  let stopBoot: (() => void) | null = null;
  let baseSession: Session;

  beforeEach(async () => {
    const boot = await bootMockBridge({
      mesh: { panels: {}, fileOpenRequest: null, toasts: [] },
    });
    stopBoot = boot.stop;
    baseSession = boot.sessions[0]!;
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("仅拆分工作区多级相对路径，根目录单文件与外部绝对路径保持原样", () => {
    expect(splitPathBreadcrumbs("src/core/runtime/workers/main.py")).toEqual({
      dirs: [
        { name: "src", path: "src" },
        { name: "core", path: "src/core" },
        { name: "runtime", path: "src/core/runtime" },
        { name: "workers", path: "src/core/runtime/workers" },
      ],
      leaf: "main.py",
    });
    expect(splitPathBreadcrumbs("README.md")).toEqual({ dirs: [], leaf: "README.md" });
    expect(splitPathBreadcrumbs("/Users/dev/demo/src/math_ops.cpp")).toEqual({
      dirs: [],
      leaf: "/Users/dev/demo/src/math_ops.cpp",
    });
    expect(splitPathBreadcrumbs("C:/repo/src/main.rs")).toEqual({
      dirs: [],
      leaf: "C:/repo/src/main.rs",
    });
    expect(extractParentDir("vllm/models/hunyuan/loop.py")).toBe("vllm/models/hunyuan");
    expect(extractParentDir("/Users/dev/demo/src/math_ops.cpp")).toBe("/Users/dev/demo/src");
    expect(extractParentDir("/etc")).toBe("/");
    expect(extractParentDir("C:/repo/src/main.rs")).toBe("C:/repo/src");
    expect(extractParentDir("C:\\main.rs")).toBe("C:\\");
    expect(extractParentDir("README.md")).toBe("");
  });

  it("内联标签模式下单行顶栏仅展示可点击父目录，根目录文件自动省略且全屏切回完整路径", () => {
    const onSelectDir = vi.fn();
    const { container, rerender, getByRole, queryByRole } = render(
      <FilePreviewHeader
        sessionId={baseSession.id}
        filePath="vllm/model_executor/models/hunyuan/loop.py"
        binary={false}
        truncated={false}
        size={0}
        isExternal={false}
        canDiff={false}
        hasRichPreview={false}
        isJson={false}
        prettyJson={false}
        viewMode="source"
        searchOpen={false}
        isFullscreen={false}
        canCopyAll
        onCopyAll={() => undefined}
        inlineTabs={<div data-testid="tabs">loop.py</div>}
        onBack={() => {}}
        onExitFullscreen={() => {}}
        onEnterFullscreen={() => {}}
        onSelectDir={onSelectDir}
        onSetViewMode={() => {}}
        onTogglePrettyJson={() => {}}
        onToggleSearch={() => {}}
        onRefresh={() => {}}
        onDownload={() => {}}
      />,
    );

    const crumb = container.querySelector("[data-path-breadcrumbs]");
    expect(crumb?.getAttribute("title")).toBe("vllm/model_executor/models/hunyuan/loop.py");
    expect(crumb?.textContent).toBe("vllm/model_executor/models/hunyuan");
    fireEvent.click(getByRole("button", { name: "跳转到目录 vllm/model_executor/models" }));
    expect(onSelectDir).toHaveBeenCalledWith("vllm/model_executor/models");

    // 全屏阅读切回完整路径（含文件名）
    rerender(
      <FilePreviewHeader
        sessionId={baseSession.id}
        filePath="vllm/model_executor/models/hunyuan/loop.py"
        binary={false}
        truncated={false}
        size={0}
        isExternal={false}
        canDiff={false}
        hasRichPreview={false}
        isJson={false}
        prettyJson={false}
        viewMode="source"
        searchOpen={false}
        isFullscreen={true}
        canCopyAll
        onCopyAll={() => undefined}
        inlineTabs={<div data-testid="tabs">loop.py</div>}
        onBack={() => {}}
        onExitFullscreen={() => {}}
        onEnterFullscreen={() => {}}
        onSelectDir={onSelectDir}
        onSetViewMode={() => {}}
        onTogglePrettyJson={() => {}}
        onToggleSearch={() => {}}
        onRefresh={() => {}}
        onDownload={() => {}}
      />,
    );
    expect(container.querySelector("[data-path-breadcrumbs]")?.textContent).toBe(
      "vllm/model_executor/models/hunyuan/loop.py",
    );

    // 根目录单文件不重复展示文件名
    rerender(<PathBreadcrumbs path="README.md" dirOnly alignEnd onSelectDir={onSelectDir} />);
    expect(container.querySelector("[data-path-breadcrumbs]")).toBeNull();

    // 外部绝对路径仅展示父目录且不可点击，悬停仍保留完整路径
    rerender(<PathBreadcrumbs path="/Users/dev/demo/src/math_ops.cpp" dirOnly alignEnd />);
    const extCrumb = container.querySelector("[data-path-breadcrumbs]");
    expect(extCrumb?.getAttribute("title")).toBe("/Users/dev/demo/src/math_ops.cpp");
    expect(extCrumb?.textContent).toBe("/Users/dev/demo/src");
    expect(queryByRole("button")).toBeNull();
  });

  it("点击文件预览顶栏的任意中间目录会退出预览、级联加载展开并高亮定位目标目录", async () => {
    const dirMap: Record<string, FileEntry[]> = {
      "": [dirEntry("src", "src"), fileEntry("README.md", "README.md")],
      src: [dirEntry("src/core", "core"), fileEntry("src/init.py", "init.py")],
      "src/core": [
        dirEntry("src/core/runtime", "runtime"),
        fileEntry("src/core/base.py", "base.py"),
      ],
      "src/core/runtime": [
        dirEntry("src/core/runtime/workers", "workers"),
        fileEntry("src/core/runtime/runner.py", "runner.py"),
      ],
      "src/core/runtime/workers": [fileEntry("src/core/runtime/workers/main.py", "main.py")],
    };
    const listSpy = vi
      .spyOn(workspace, "listWorkspaceFiles")
      .mockImplementation(async (_sid: string, rel?: string | null) => ({
        path: rel ?? "",
        entries: dirMap[rel ?? ""] ?? [],
      }));
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(
      makeFile("src/core/runtime/workers/main.py", "print(1)\n"),
    );

    const view = render(<FilesTab session={baseSession} />);
    await waitFor(() => expect(view.getByText("README.md")).toBeTruthy());

    // 模拟从对话链接直接打开深层文件（此时文件树尚未展开过中间目录）。
    openWorkspaceFile(baseSession.id, "src/core/runtime/workers/main.py");
    const runtimeBtn = await view.findByRole("button", { name: "跳转到目录 src/core/runtime" });

    // 全路径 textContent 保持完整且末尾文件名不可点击。
    const pathBar = view.container.querySelector('[class*="monoScroll"]');
    expect(pathBar?.textContent).toBe("src/core/runtime/workers/main.py");
    expect(view.queryByRole("button", { name: /main\.py/ })).toBeNull();

    // 切到全屏后再点中间路径，也应平滑退出全屏并落到目标目录。
    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "全屏阅读" }));
    expect(view.container.querySelector('[data-fullscreen-overlay="true"]')).not.toBeNull();

    fireEvent.click(runtimeBtn);

    await waitFor(() => {
      expect(view.container.querySelector('[data-fullscreen-overlay="true"]')).toBeNull();
      expect(view.getByText("runner.py")).toBeTruthy();
      expect(view.getByText("workers")).toBeTruthy();
    });

    // 目标目录行带高亮标记且其各级祖先均已请求加载。
    const focusedRow = view.container.querySelector('[data-focus-dir="true"]');
    expect(focusedRow?.textContent).toContain("runtime");
    expect(listSpy).toHaveBeenCalledWith(baseSession.id, "src");
    expect(listSpy).toHaveBeenCalledWith(baseSession.id, "src/core");
    expect(listSpy).toHaveBeenCalledWith(baseSession.id, "src/core/runtime");

    // 进一步展开 workers 并打开 main.py，再点击更上层的 core 时应自动收起更深子目录以便直观查看 core 层。
    fireEvent.click(view.getByText("workers"));
    fireEvent.click(await view.findByText("main.py"));
    const coreBtn = await view.findByRole("button", { name: "跳转到目录 src/core" });
    fireEvent.click(coreBtn);

    await waitFor(() => {
      expect(view.getByText("base.py")).toBeTruthy();
      expect(view.queryByText("runner.py")).toBeNull();
      expect(view.queryByText("main.py")).toBeNull();
    });
    expect(view.container.querySelector('[data-focus-dir="true"]')?.textContent).toContain("core");
  });

  it("跳转到隐藏目录或开启仅看改动时会自动放开过滤确保目录可见", async () => {
    const dirMap: Record<string, FileEntry[]> = {
      "": [dirEntry(".github", ".github"), fileEntry("index.ts", "index.ts")],
      ".github": [dirEntry(".github/workflows", "workflows")],
      ".github/workflows": [fileEntry(".github/workflows/ci.yml", "ci.yml")],
    };
    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(
      async (_sid: string, rel?: string | null) => ({
        path: rel ?? "",
        entries: dirMap[rel ?? ""] ?? [],
      }),
    );
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [],
      dirty_dirs: [],
      branches: [],
      commits: [],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(
      makeFile(".github/workflows/ci.yml", "name: CI\n"),
    );

    const view = render(<FilesTab session={baseSession} />);
    await waitFor(() => expect(view.getByText("index.ts")).toBeTruthy());

    // 先关闭隐藏文件并开启仅看改动。
    fireEvent.click(view.getByTitle("目录操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "隐藏点文件" }));
    fireEvent.click(view.getByTitle("目录操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "仅看 Git 改动" }));
    expect(view.queryByText(".github")).toBeNull();

    openWorkspaceFile(baseSession.id, ".github/workflows/ci.yml");
    const ghBtn = await view.findByRole("button", { name: "跳转到目录 .github" });
    fireEvent.click(ghBtn);

    await waitFor(() => {
      expect(view.getByText("workflows")).toBeTruthy();
    });
    expect(view.container.querySelector('[data-focus-dir="true"]')?.textContent).toContain(
      ".github",
    );
  });

  it("Git 单文件差异顶栏点击中间路径会切到文件标签页并定位对应目录", async () => {
    const view = render(
      <GitDirtyDiffPane
        sessionId={baseSession.id}
        title="crates/server/src/gateway/workspace.rs"
        path="crates/server/src/gateway/workspace.rs"
        diff="@@ -1 +1 @@\n-a\n+b\n"
        truncated={false}
        onClose={() => {}}
      />,
    );

    const gatewayBtn = view.getByRole("button", { name: "跳转到目录 crates/server/src/gateway" });
    fireEvent.click(gatewayBtn);

    const state = useMesh.getState();
    expect(state.panels[baseSession.id]?.tab).toBe("files");
    expect(state.panels[baseSession.id]?.open).toBe(true);
    expect(state.fileOpenRequest).toMatchObject({
      sessionId: baseSession.id,
      path: "crates/server/src/gateway",
      kind: "dir",
    });

    // FilesTab 消费该目录定位请求后自动加载并高亮该目录。
    const dirMap: Record<string, FileEntry[]> = {
      "": [dirEntry("crates", "crates")],
      crates: [dirEntry("crates/server", "server")],
      "crates/server": [dirEntry("crates/server/src", "src")],
      "crates/server/src": [dirEntry("crates/server/src/gateway", "gateway")],
      "crates/server/src/gateway": [fileEntry("crates/server/src/gateway/mod.rs", "mod.rs")],
    };
    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(
      async (_sid: string, rel?: string | null) => ({
        path: rel ?? "",
        entries: dirMap[rel ?? ""] ?? [],
      }),
    );

    const filesView = render(<FilesTab session={baseSession} />);
    await waitFor(() => {
      expect(filesView.getByText("mod.rs")).toBeTruthy();
      expect(filesView.container.querySelector('[data-focus-dir="true"]')?.textContent).toContain(
        "gateway",
      );
    });
    expect(useMesh.getState().fileOpenRequest).toBeNull();
  });
});

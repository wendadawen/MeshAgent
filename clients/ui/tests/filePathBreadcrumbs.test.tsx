// 文件预览与差异顶栏的路径面包屑拆分、目录点击跳转展开定位与跨面板定位回归测试。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useMesh } from "../src/state/store";
import type { FileEntry, Session } from "../src/state/types";
import { openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitDirtyDiffPane } from "../src/views/workspace/GitCommitDetail";
import { splitPathBreadcrumbs } from "../src/views/workspace/PathBreadcrumbs";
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
    expect(splitPathBreadcrumbs("v1/worker/gpu/model_states/main.py")).toEqual({
      dirs: [
        { name: "v1", path: "v1" },
        { name: "worker", path: "v1/worker" },
        { name: "gpu", path: "v1/worker/gpu" },
        { name: "model_states", path: "v1/worker/gpu/model_states" },
      ],
      leaf: "main.py",
    });
    expect(splitPathBreadcrumbs("README.md")).toEqual({ dirs: [], leaf: "README.md" });
    expect(splitPathBreadcrumbs("/Users/dev/xpu/rms_norm.cpp")).toEqual({
      dirs: [],
      leaf: "/Users/dev/xpu/rms_norm.cpp",
    });
    expect(splitPathBreadcrumbs("C:/repo/src/main.rs")).toEqual({
      dirs: [],
      leaf: "C:/repo/src/main.rs",
    });
  });

  it("点击文件预览顶栏的任意中间目录会退出预览、级联加载展开并高亮定位目标目录", async () => {
    const dirMap: Record<string, FileEntry[]> = {
      "": [dirEntry("v1", "v1"), fileEntry("README.md", "README.md")],
      v1: [dirEntry("v1/worker", "worker"), fileEntry("v1/init.py", "init.py")],
      "v1/worker": [dirEntry("v1/worker/gpu", "gpu"), fileEntry("v1/worker/base.py", "base.py")],
      "v1/worker/gpu": [
        dirEntry("v1/worker/gpu/model_states", "model_states"),
        fileEntry("v1/worker/gpu/runner.py", "runner.py"),
      ],
      "v1/worker/gpu/model_states": [fileEntry("v1/worker/gpu/model_states/main.py", "main.py")],
    };
    const listSpy = vi
      .spyOn(workspace, "listWorkspaceFiles")
      .mockImplementation(async (_sid: string, rel?: string | null) => ({
        path: rel ?? "",
        entries: dirMap[rel ?? ""] ?? [],
      }));
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(
      makeFile("v1/worker/gpu/model_states/main.py", "print(1)\n"),
    );

    const view = render(<FilesTab session={baseSession} />);
    await waitFor(() => expect(view.getByText("README.md")).toBeTruthy());

    // 模拟从对话链接直接打开深层文件（此时文件树尚未展开过中间目录）。
    openWorkspaceFile(baseSession.id, "v1/worker/gpu/model_states/main.py");
    const gpuBtn = await view.findByRole("button", { name: "跳转到目录 v1/worker/gpu" });

    // 全路径 textContent 保持完整且末尾文件名不可点击。
    const pathBar = view.container.querySelector('[class*="monoScroll"]');
    expect(pathBar?.textContent).toBe("v1/worker/gpu/model_states/main.py");
    expect(view.queryByRole("button", { name: /main\.py/ })).toBeNull();

    // 切到全屏后再点中间路径，也应平滑退出全屏并落到目标目录。
    fireEvent.click(view.getByTitle("全屏阅读"));
    expect(view.container.querySelector('[data-fullscreen-overlay="true"]')).not.toBeNull();

    fireEvent.click(gpuBtn);

    await waitFor(() => {
      expect(view.container.querySelector('[data-fullscreen-overlay="true"]')).toBeNull();
      expect(view.getByText("runner.py")).toBeTruthy();
      expect(view.getByText("model_states")).toBeTruthy();
    });

    // 目标目录行带高亮标记且其各级祖先均已请求加载。
    const focusedRow = view.container.querySelector('[data-focus-dir="true"]');
    expect(focusedRow?.textContent).toContain("gpu");
    expect(listSpy).toHaveBeenCalledWith(baseSession.id, "v1");
    expect(listSpy).toHaveBeenCalledWith(baseSession.id, "v1/worker");
    expect(listSpy).toHaveBeenCalledWith(baseSession.id, "v1/worker/gpu");

    // 进一步展开 model_states 并打开 main.py，再点击更上层的 worker 时应自动收起更深子目录以便直观查看 worker 层。
    fireEvent.click(view.getByText("model_states"));
    fireEvent.click(await view.findByText("main.py"));
    const workerBtn = await view.findByRole("button", { name: "跳转到目录 v1/worker" });
    fireEvent.click(workerBtn);

    await waitFor(() => {
      expect(view.getByText("base.py")).toBeTruthy();
      expect(view.queryByText("runner.py")).toBeNull();
      expect(view.queryByText("main.py")).toBeNull();
    });
    expect(view.container.querySelector('[data-focus-dir="true"]')?.textContent).toContain(
      "worker",
    );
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
    fireEvent.click(view.getByTitle("隐藏点文件"));
    fireEvent.click(view.getByTitle("仅看 Git 改动"));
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
        ignoreWhitespace={false}
        onToggleIgnoreWhitespace={() => {}}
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

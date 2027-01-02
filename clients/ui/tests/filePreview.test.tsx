// 文件预览只读行为与跨 Hub、跨会话切换隔离回归测试。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import * as downloads from "../src/state/downloads";
import { useMesh } from "../src/state/store";
import type { FileContent, FileEntry, FileSearchMatch, Session } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { deferred, testFile as makeFile, testSession } from "./fixtures/domain";
import { bootMockBridge } from "./fixtures/stubs";

function makeEntry(path: string, isDir = false, size = 42): FileEntry {
  return {
    name: path.split("/").pop() ?? path,
    path,
    is_dir: isDir,
    size: isDir ? 0 : size,
  };
}

describe("FilesTab 只读查看、搜索下载保护与切换不串预览", () => {
  let stopBoot: (() => void) | null = null;
  let baseSession: Session;

  beforeEach(async () => {
    const boot = await bootMockBridge({
      mesh: { panels: {}, mode: "chat", toasts: [], composerInsert: null },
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

  it("保留内容搜索定位、行号高亮、下载与敏感文件拒绝提示，且不提供插入引用", async () => {
    const dlSpy = vi.spyOn(downloads, "downloadWorkspaceFile").mockResolvedValue(undefined);
    const searchSpy = vi.spyOn(workspace, "searchWorkspaceFiles").mockResolvedValue({
      matches: [{ path: "crates/server/src/lib.rs", line: 4, preview: "MeshAgent Hub ready" }],
      truncated: false,
    });
    const view = render(<FilesTab session={baseSession} />);
    await view.findByText("README.md");

    fireEvent.change(view.getByPlaceholderText("搜索"), {
      target: { value: "MeshAgent Hub ready" },
    });
    await waitFor(() =>
      expect(searchSpy).toHaveBeenCalledWith(baseSession.id, "MeshAgent Hub ready"),
    );
    fireEvent.click(await view.findByText("crates/server/src/lib.rs:L4"));
    await view.findByText(/MeshAgent Hub ready/);

    const hitRow = view.container.querySelector('[class*="codeLineHit"]');
    expect(hitRow?.textContent).toContain("4");
    expect(hitRow?.textContent).toContain("MeshAgent Hub ready");
    expect(view.queryByRole("button", { name: "引用" })).toBeNull();
    expect(view.queryByRole("button", { name: "4" })).toBeNull();

    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(await view.findByText("下载原文件"));
    expect(dlSpy).toHaveBeenCalledWith(baseSession.id, "crates/server/src/lib.rs", "lib.rs");

    // 服务端拒绝读取时在文件位置写明原因，返回仍到文件树
    fireEvent.click(view.getByTitle("返回文件树"));
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [makeEntry(".env")],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockRejectedValue({
      code: "file_access_denied",
      detail: "受保护的敏感凭据路径",
    });
    fireEvent.change(view.getByPlaceholderText("搜索"), { target: { value: "" } });
    fireEvent.click(view.getByTitle("目录操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "刷新目录" }));
    fireEvent.click(await view.findByText(".env"));
    await view.findByText("文件预览受限：受保护的敏感凭据路径");
    expect(useMesh.getState().toasts).toHaveLength(0);
    fireEvent.click(view.getByTitle("返回文件树"));
    expect(view.queryByTitle("返回文件树")).toBeNull();
    expect(useMesh.getState().composerInsert).toBeNull();
  });

  it("换会话时清空旧预览，延迟返回的旧目录、搜索与文件内容不得串入新会话", async () => {
    const sessA = testSession({ id: "sess-a", title: "会话 A" });
    const sessB = testSession({ id: "sess-b", title: "会话 B" });
    useMesh.setState({ sessions: [sessA, sessB] });

    const dirASub = deferred<{ path: string; entries: FileEntry[] }>();
    const fileA = deferred<FileContent>();
    const searchA = deferred<{ matches: FileSearchMatch[]; truncated: boolean }>();

    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation((sid, rel) => {
      if (sid === sessA.id && !rel) {
        return Promise.resolve({
          path: "",
          entries: [makeEntry("secret-a.md"), makeEntry("sub-a", true)],
        });
      }
      if (sid === sessA.id && rel === "sub-a") return dirASub.promise;
      return Promise.resolve({ path: "", entries: [makeEntry("only-b.md")] });
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockImplementation((sid) => {
      if (sid === sessA.id) return fileA.promise;
      return Promise.resolve(makeFile("only-b.md", "B 的正文"));
    });
    vi.spyOn(workspace, "searchWorkspaceFiles").mockImplementation((sid) => {
      if (sid === sessA.id) return searchA.promise;
      return Promise.resolve({ matches: [], truncated: false });
    });

    const view = render(<FilesTab session={sessA} />);
    await view.findByText("secret-a.md");
    fireEvent.click(view.getByText("sub-a"));
    fireEvent.click(view.getByText("secret-a.md"));
    fireEvent.change(view.getByPlaceholderText("搜索"), { target: { value: "secret" } });
    await waitFor(() =>
      expect(workspace.searchWorkspaceFiles).toHaveBeenCalledWith(sessA.id, "secret"),
    );

    // 切到会话 B：立即可见 B 的目录，不会继承 A 的搜索词或加载态
    view.rerender(<FilesTab session={sessB} />);
    await view.findByText("only-b.md");
    expect(view.queryByText("secret-a.md")).toBeNull();

    // 延迟到达 A 的文件、子目录与搜索结果，均不得覆盖 B
    await act(async () => {
      fileA.resolve(makeFile("secret-a.md", "A 的机密正文"));
      dirASub.resolve({ path: "sub-a", entries: [makeEntry("sub-a/leaked.ts")] });
      searchA.reject(new Error("会话 A 搜索失败"));
    });

    expect(view.getByText("only-b.md")).toBeTruthy();
    expect(view.queryByText("A 的机密正文")).toBeNull();
    expect(view.queryByText("leaked.ts")).toBeNull();
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("换 Hub 后即使会话 ID 相同也清空预览，旧 Hub 延迟响应不得串台", async () => {
    const sharedSession = testSession({ id: "same-session-id", title: "同名会话" });
    const hubA = useMesh.getState().hubId ?? "hub-a";
    const fileHubA = deferred<FileContent>();
    const dirHubAFail = deferred<{ path: string; entries: FileEntry[] }>();

    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation((_sid, rel) => {
      const currentHub = useMesh.getState().hubId;
      if (currentHub === hubA && !rel) {
        return Promise.resolve({
          path: "",
          entries: [makeEntry("hub-a.txt"), makeEntry("dir-a", true)],
        });
      }
      if (currentHub === hubA && rel === "dir-a") return dirHubAFail.promise;
      return Promise.resolve({ path: "", entries: [makeEntry("hub-b.txt")] });
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(() => {
      if (useMesh.getState().hubId === hubA) return fileHubA.promise;
      return Promise.resolve(makeFile("hub-b.txt", "Hub B 正文"));
    });

    const view = render(<FilesTab session={sharedSession} />);
    await view.findByText("hub-a.txt");
    fireEvent.click(view.getByText("dir-a"));
    fireEvent.click(view.getByText("hub-a.txt"));

    // 切换到另一台 Hub（保持相同 session.id）
    act(() => {
      useMesh.setState({ hubId: "hub-b" });
    });
    await view.findByText("hub-b.txt");
    expect(view.queryByText("hub-a.txt")).toBeNull();

    await act(async () => {
      fileHubA.resolve(makeFile("hub-a.txt", "Hub A 旧正文"));
      dirHubAFail.reject(new Error("Hub A 已断开"));
    });

    expect(view.getByText("hub-b.txt")).toBeTruthy();
    expect(view.queryByText("Hub A 旧正文")).toBeNull();
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("同会话先后点开两文件与返回文件树时，慢响应不得回盖当前视图", async () => {
    const slowFirst = deferred<FileContent>();
    const slowRefresh = deferred<FileContent>();
    let fastCalls = 0;

    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [makeEntry("slow.txt"), makeEntry("fast.txt")],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockImplementation((_sid, path) => {
      if (path === "slow.txt") return slowFirst.promise;
      fastCalls += 1;
      return fastCalls === 1
        ? Promise.resolve(makeFile("fast.txt", "第二份正文"))
        : slowRefresh.promise;
    });

    const view = render(<FilesTab session={baseSession} />);
    await view.findByText("slow.txt");
    fireEvent.click(view.getByText("slow.txt"));
    fireEvent.click(view.getByText("fast.txt"));
    await view.findByText("第二份正文");

    await act(async () => {
      slowFirst.resolve(makeFile("slow.txt", "第一份慢正文"));
    });
    expect(view.getByText("第二份正文")).toBeTruthy();
    expect(view.queryByText("第一份慢正文")).toBeNull();

    // 触发刷新后立即返回文件树，慢刷新返回不得把界面重新拉回预览
    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(await view.findByText("刷新"));
    fireEvent.click(view.getByTitle("返回文件树"));
    await view.findByText("slow.txt");

    await act(async () => {
      slowRefresh.resolve(makeFile("fast.txt", "已过期刷新"));
    });
    expect(view.queryByText("已过期刷新")).toBeNull();
    expect(view.getByText("slow.txt")).toBeTruthy();
  });

  it("外部文件预览不再提供逐文件授权开关，保留刷新、下载原文件与复制全文", async () => {
    expect("setWorkspaceFileShared" in workspace).toBe(false);
    const view = render(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={makeFile("/tmp/report.txt", "外部报告")}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    expect(view.getByText("外部")).toBeTruthy();
    fireEvent.click(view.getByTitle("更多操作"));
    expect(await view.findByText("刷新")).toBeTruthy();
    expect(view.getByText("下载原文件")).toBeTruthy();
    expect(view.getByText("复制全文")).toBeTruthy();
    expect(view.queryByText(/读写 Link|文件授权/)).toBeNull();
  });

  it("Markdown 本地插图按 Hub 与会话隔离，切会话后延迟图片响应不串入缓存", async () => {
    const sessA = testSession({ id: "md-a", title: "MD A" });
    const sessB = testSession({ id: "md-b", title: "MD B" });
    const imgA = deferred<FileContent>();
    const readSpy = vi.spyOn(workspace, "readWorkspaceFile").mockImplementation((sid) => {
      if (sid === sessA.id) return imgA.promise;
      return Promise.resolve(
        makeFile("shot.png", "", { binary: true, mime_type: "image/png", data_base64: "QkI=" }),
      );
    });

    const mdFile = makeFile("doc.md", "![图](./shot.png)");
    const view = render(
      <FilePreviewPane sessionId={sessA.id} file={mdFile} onBack={() => {}} onRefresh={() => {}} />,
    );
    await waitFor(() => expect(readSpy).toHaveBeenCalledWith(sessA.id, "shot.png"));

    view.rerender(
      <FilePreviewPane sessionId={sessB.id} file={mdFile} onBack={() => {}} onRefresh={() => {}} />,
    );
    await waitFor(() => expect(readSpy).toHaveBeenCalledWith(sessB.id, "shot.png"));
    await waitFor(() => {
      const img = view.container.querySelector("img");
      expect(img?.getAttribute("src")).toBe("data:image/png;base64,QkI=");
    });

    await act(async () => {
      imgA.resolve(
        makeFile("shot.png", "", { binary: true, mime_type: "image/png", data_base64: "QUE=" }),
      );
    });
    expect(view.container.querySelector("img")?.getAttribute("src")).toBe(
      "data:image/png;base64,QkI=",
    );
  });

  it("独立 HTML 预览使用 UTF-8 Blob URL 渲染并保留沙箱隔离，切换源码、内容更新与卸载均释放 URL", async () => {
    let seq = 0;
    const createUrl = vi.spyOn(URL, "createObjectURL").mockImplementation(() => {
      seq += 1;
      return `blob:html-preview-${seq}`;
    });
    const revokeUrl = vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => undefined);

    const htmlV1 = makeFile(
      "docs/report.html",
      '<!doctype html><a href="#section-1">目录</a><h2 id="section-1">正文</h2>',
    );
    const view = render(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={htmlV1}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    await waitFor(() => {
      const frame = view.container.querySelector("iframe");
      expect(frame?.getAttribute("src")).toBe("blob:html-preview-1");
    });
    const frame1 = view.container.querySelector("iframe");
    expect(frame1?.getAttribute("title")).toBe("docs/report.html");
    expect(frame1?.getAttribute("srcdoc")).toBeNull();
    expect(frame1?.getAttribute("sandbox")).toBe("allow-scripts");
    expect(createUrl).toHaveBeenCalledTimes(1);
    const blob1 = createUrl.mock.calls[0]?.[0] as Blob;
    expect(blob1.type).toBe("text/html;charset=utf-8");

    // 切到源码模式：卸载 iframe 并立即释放首个 Blob URL
    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "源码" }));
    await waitFor(() => expect(revokeUrl).toHaveBeenCalledWith("blob:html-preview-1"));
    expect(view.container.querySelector("iframe")).toBeNull();

    // 切回预览模式：重新构造新的 Blob URL 并保持沙箱策略
    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "预览" }));
    await waitFor(() => {
      const frame = view.container.querySelector("iframe");
      expect(frame?.getAttribute("src")).toBe("blob:html-preview-2");
      expect(frame?.getAttribute("sandbox")).toBe("allow-scripts");
    });

    // 内容更新：后台预载帧完成 load 并经过 2 帧 rAF 切屏后释放旧 URL
    const htmlV2 = makeFile("docs/report.html", "<h1>第二版报告</h1>");
    view.rerender(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={htmlV2}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    await waitFor(() => {
      expect(
        view.container.querySelector('iframe[data-buffer-role="standby"]')?.getAttribute("src"),
      ).toBe("blob:html-preview-3");
    });
    const standbyBlob = view.container.querySelector('iframe[data-buffer-role="standby"]')!;
    fireEvent.load(standbyBlob);
    await act(async () => {
      await new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r())));
    });
    await waitFor(() => {
      expect(revokeUrl).toHaveBeenCalledWith("blob:html-preview-2");
      expect(view.container.querySelector("iframe")?.getAttribute("src")).toBe(
        "blob:html-preview-3",
      );
    });

    // 组件卸载：释放最后一个 Blob URL
    view.unmount();
    expect(revokeUrl).toHaveBeenCalledWith("blob:html-preview-3");
    expect(revokeUrl).toHaveBeenCalledTimes(3);
  });

  it("原生宿主支持隔离预览协议时优先注册 meshpreview URL，切换源码、更新内容与卸载均按句柄释放", async () => {
    stopBoot?.();
    let seq = 0;
    const registerHtmlPreview = vi.fn(async (_html: string) => {
      seq += 1;
      return { id: `preview-${seq}`, url: `meshpreview://localhost/preview-${seq}` };
    });
    const revokeHtmlPreview = vi.fn(async (_id: string) => undefined);
    const nativeBridge = {
      ...createMockBridge(),
      registerHtmlPreview,
      revokeHtmlPreview,
    };
    stopBoot = startConnection(nativeBridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const createUrl = vi.spyOn(URL, "createObjectURL");
    const htmlV1 = makeFile("docs/diagram.html", "<!doctype html><script>render()</script>");
    const view = render(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={htmlV1}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    await waitFor(() => {
      expect(view.container.querySelector("iframe")?.getAttribute("src")).toBe(
        "meshpreview://localhost/preview-1",
      );
    });
    expect(view.container.querySelector("iframe")?.getAttribute("sandbox")).toBe("allow-scripts");
    expect(registerHtmlPreview).toHaveBeenCalledWith(htmlV1.content);
    expect(createUrl).not.toHaveBeenCalled();

    // 切到源码模式：释放句柄 1
    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "源码" }));
    await waitFor(() => expect(revokeHtmlPreview).toHaveBeenCalledWith("preview-1"));

    // 切回预览并更新内容：先注册句柄 2，更新后释放句柄 2 并注册句柄 3
    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "预览" }));
    await waitFor(() => {
      expect(view.container.querySelector("iframe")?.getAttribute("src")).toBe(
        "meshpreview://localhost/preview-2",
      );
    });

    const htmlV2 = makeFile("docs/diagram.html", "<!doctype html><svg></svg>");
    view.rerender(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={htmlV2}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    await waitFor(() => {
      expect(
        view.container.querySelector('iframe[data-buffer-role="standby"]')?.getAttribute("src"),
      ).toBe("meshpreview://localhost/preview-3");
    });
    fireEvent.load(view.container.querySelector('iframe[data-buffer-role="standby"]')!);
    await act(async () => {
      await new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r())));
    });
    await waitFor(() => {
      expect(revokeHtmlPreview).toHaveBeenCalledWith("preview-2");
      expect(view.container.querySelector("iframe")?.getAttribute("src")).toBe(
        "meshpreview://localhost/preview-3",
      );
    });

    // 双缓冲保活：异步注册 v3 尚未返回时旧帧 preview-3 保持可见不闪白；卸载后立即释放 preview-3，迟到句柄同样立即回收。
    const pending = deferred<{ id: string; url: string }>();
    registerHtmlPreview.mockReturnValueOnce(pending.promise);
    view.rerender(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={makeFile("docs/diagram.html", "<!doctype html><p>v3</p>")}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(revokeHtmlPreview).not.toHaveBeenCalledWith("preview-3");
    view.unmount();
    await waitFor(() => expect(revokeHtmlPreview).toHaveBeenCalledWith("preview-3"));
    await act(async () => {
      pending.resolve({ id: "preview-late", url: "meshpreview://localhost/preview-late" });
      await pending.promise;
    });
    await waitFor(() => expect(revokeHtmlPreview).toHaveBeenCalledWith("preview-late"));
  });

  it("长文件路径顶部栏支持横向滚动查看且切文件后重置位置", () => {
    const longPath = "packages/core/src/modules/pipeline/stages/worker.py";
    const view = render(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={makeFile(longPath, "print(1)")}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    const pathEl = view.container.querySelector('[class*="monoScroll"]') as HTMLElement | null;
    expect(pathEl).not.toBeNull();
    expect(pathEl?.textContent).toBe(longPath);
    expect(pathEl?.getAttribute("title")).toBe(longPath);
    if (pathEl) pathEl.scrollLeft = 180;

    const nextPath = "packages/core/src/modules/pipeline/router.py";
    view.rerender(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={makeFile(nextPath, "print(2)")}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    const nextPathEl = view.container.querySelector('[class*="monoScroll"]') as HTMLElement | null;
    expect(nextPathEl?.textContent).toBe(nextPath);
    expect(nextPathEl?.scrollLeft).toBe(0);

    // 外部绝对路径同样展示完整路径并支持横向滚动查看，且打开时自动对齐到末尾便于一眼看到文件名。
    const extPath = "/Users/dev/demo-project/csrc/gpu/vector_add.cpp";
    view.rerender(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={makeFile(extPath, "namespace demo_gpu {}\n")}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(view.getByText("外部")).toBeTruthy();
    const extPathEl = view.container.querySelector('[class*="monoScroll"]') as HTMLElement | null;
    expect(extPathEl?.textContent).toBe(extPath);
    expect(extPathEl?.getAttribute("title")).toBe(extPath);
  });

  it("XPU / CUDA / CMake / Dockerfile 等文件在源码预览中均具备语法高亮", () => {
    const xpuCode = [
      '#include "device/kernel.h"',
      "namespace demo_kernel {",
      "// 注释",
      "template <typename T>",
      "static __device__ void vec_add(float* a) {}",
    ].join("\n");
    const view = render(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={makeFile("/Users/dev/demo-project/csrc/vector_add.xpu", xpuCode)}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    expect(view.container.querySelector(".hljs-keyword")).not.toBeNull();
    expect(view.container.querySelector(".hljs-string")).not.toBeNull();
    expect(view.container.querySelector(".hljs-comment")).not.toBeNull();
    expect(view.container.querySelector(".hljs-type")).not.toBeNull();
  });

  it("文件预览顶栏显示行数与大小、未读完加 +、差异态换增删数，且更多菜单不再重复大小", async () => {
    vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: ["diff --git a/src/a.ts b/src/a.ts", "@@ -1,2 +1,3 @@", "-old", "+new1", "+new2"].join(
        "\n",
      ),
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    });

    const fullFile = makeFile("src/a.ts", "a\nb\nc", { size: 11 * 1024 });
    const view = render(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={fullFile}
        gitStatus="M"
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(view.container.querySelector("[data-preview-meta]")?.textContent).toBe("3 行 · 11 KB");

    fireEvent.click(view.getByTitle("更多操作"));
    expect(view.getByRole("menu", { name: "文件操作" }).textContent).not.toContain("11 KB");
    fireEvent.click(view.getByRole("menuitem", { name: "查看 Diff" }));
    await waitFor(() => {
      expect(view.container.querySelector("[data-preview-meta]")?.textContent).toBe("+2−1");
    });

    // 未读完文件行数带 +，空文件不留占位
    view.rerender(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={makeFile("src/big.ts", "1\n2", { size: 2048, truncated: true })}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(view.container.querySelector("[data-preview-meta]")?.textContent).toBe("2+ 行 · 2 KB");

    view.rerender(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={makeFile("src/empty.ts", "", { size: 0 })}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(view.container.querySelector("[data-preview-meta]")).toBeNull();
  });
});

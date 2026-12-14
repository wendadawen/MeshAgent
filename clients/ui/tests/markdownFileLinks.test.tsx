// Markdown 反引号文件路径可点击直达预览与 linkRouter 行范围解析测试。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { looksLikeWorkspaceFileRef, Markdown } from "../src/components/Markdown";
import { handleMarkdownLink } from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";

describe("正文反引号文件路径识别与直达跳转", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("准确识别合法工作区路径与行号范围，同时排除命令行、版本号与常见方法调用", () => {
    expect(looksLikeWorkspaceFileRef("clients/ui/src/views/workspace/FilesTab.tsx")).toBe(true);
    expect(looksLikeWorkspaceFileRef("crates/server/src/workspace/files.rs:210")).toBe(true);
    expect(looksLikeWorkspaceFileRef("crates/server/src/workspace/files.rs:10-25")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Cargo.toml")).toBe(true);
    expect(looksLikeWorkspaceFileRef("README.md#L12-L20")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Makefile")).toBe(true);

    expect(looksLikeWorkspaceFileRef("console.log")).toBe(false);
    expect(looksLikeWorkspaceFileRef("v0.7.3")).toBe(false);
    expect(looksLikeWorkspaceFileRef("cargo test -p mesh-server")).toBe(false);
    expect(looksLikeWorkspaceFileRef("https://example.com/a.ts")).toBe(false);
    expect(looksLikeWorkspaceFileRef("../secret.env")).toBe(false);
  });

  it("Markdown 将行内路径反引号渲染为可点按钮，不误触围栏代码块与既有链接", () => {
    const onOpenLink = vi.fn();
    const md = [
      "请看 `crates/server/src/workspace/files.rs:10-25` 和 `console.log`，以及 [`Cargo.toml`](Cargo.toml)。",
      "",
      "```",
      "crates/server/src/lib.rs",
      "```",
    ].join("\n");

    const { container } = render(<Markdown text={md} onOpenLink={onOpenLink} />);
    const pathBtn = screen.getByRole("button", {
      name: "crates/server/src/workspace/files.rs:10-25",
    });
    fireEvent.click(pathBtn);
    expect(onOpenLink).toHaveBeenCalledWith("crates/server/src/workspace/files.rs:10-25");

    // console.log 不是文件按钮，围栏代码块内路径也不生成文件按钮。
    expect(screen.queryByRole("button", { name: "console.log" })).toBeNull();
    expect(screen.queryByRole("button", { name: "crates/server/src/lib.rs" })).toBeNull();
    // 已有链接内部不得嵌套 button。
    const link = container.querySelector('a[href="Cargo.toml"]');
    expect(link).toBeTruthy();
    expect(link?.querySelector("button")).toBeNull();
  });

  it("handleMarkdownLink 解析冒号行范围 files.rs:10-25 并发出带起止行号的文件打开请求", () => {
    useMesh.setState({
      sessions: [
        {
          id: "s-1",
          title: "测试",
          provider: "codex",
          model: "gpt-5.4",
          effort: null,
          fast: false,
          thinking: false,
          context_tier: null,
          cwd: "/repo",
          permission: "auto",
          status: "idle",
          external_id: null,
          parent_id: null,
          archived: false,
          unread: false,
          pinned_at: null,
          context_used: 0,
          context_limit: 0,
          process_alive: false,
          created_at: 1000,
          updated_at: 1000,
        },
      ],
      fileOpenRequest: null,
      panels: {},
    });

    handleMarkdownLink("s-1", "crates/server/src/workspace/files.rs:10-25");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s-1",
      path: "crates/server/src/workspace/files.rs",
      line: 10,
      endLine: 25,
    });
  });
});

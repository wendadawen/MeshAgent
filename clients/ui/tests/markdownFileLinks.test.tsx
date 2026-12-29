// Markdown 反引号文件路径可点击直达预览与 linkRouter 行范围解析测试。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { looksLikeWorkspaceFileRef, Markdown } from "../src/components/Markdown";
import { handleMarkdownLink } from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";
import { testSession } from "./fixtures/domain";

describe("正文反引号文件路径识别与直达跳转", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("准确识别合法工作区路径与行号范围，同时排除纯后缀、对象属性、方法、域名与非法字符", () => {
    expect(looksLikeWorkspaceFileRef("clients/ui/src/views/workspace/FilesTab.tsx")).toBe(true);
    expect(looksLikeWorkspaceFileRef("crates/server/src/workspace/files.rs:210")).toBe(true);
    expect(looksLikeWorkspaceFileRef("crates/server/src/workspace/files.rs:10-25")).toBe(true);
    expect(looksLikeWorkspaceFileRef("src/main.rs:10-20")).toBe(true);
    expect(looksLikeWorkspaceFileRef("a/b.ts")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Cargo.toml")).toBe(true);
    expect(looksLikeWorkspaceFileRef("package.json")).toBe(true);
    expect(looksLikeWorkspaceFileRef("README.md")).toBe(true);
    expect(looksLikeWorkspaceFileRef("README.md#L12-L20")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Makefile")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Makefile:42")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Dockerfile:15")).toBe(true);
    expect(looksLikeWorkspaceFileRef("LICENSE")).toBe(true);
    expect(looksLikeWorkspaceFileRef("vite.config.ts")).toBe(true);
    expect(looksLikeWorkspaceFileRef("FilesTab.module.css")).toBe(true);
    expect(looksLikeWorkspaceFileRef("C:/proj/app.ts:12")).toBe(true);

    // 纯后缀无主干
    for (const extOnly of [
      ".rs",
      ".ts",
      ".js",
      ".py",
      ".go",
      ".json",
      ".env",
      ".lock",
      "src/.rs",
      "src/.env",
    ]) {
      expect(looksLikeWorkspaceFileRef(extOnly)).toBe(false);
    }
    // 裸对象属性、方法调用、ccTLD 域名与杂项表达式
    for (const nonFile of [
      "console.log",
      "process.env",
      "import.meta.env",
      "res.json",
      "history.go",
      "mutex.lock",
      "rect.h",
      "docs.rs",
      "tokio.rs",
      "bun.sh",
      "event.ts",
      "node.js",
      "v0.7.3",
      "cargo test -p mesh-server",
      "https://example.com/a.ts",
      "../secret.env",
      "foo(a.ts)",
      "arr[0].ts",
      "{a.ts}",
      "a.ts;",
      "a.ts,b.ts",
      "x=a.ts",
      "user@host.rs",
      "std::fs::read",
      "foo:bar.ts",
      "a.ts:bar",
      "a.ts:10:20:30",
    ]) {
      expect(looksLikeWorkspaceFileRef(nonFile)).toBe(false);
    }
  });

  it("Markdown 将行内路径反引号与带行范围的链接均正确渲染，不误触对象属性、围栏代码块与既有链接", () => {
    const onOpenLink = vi.fn();
    const md = [
      "请看 `crates/server/src/workspace/files.rs:10-25`、`process.env`、`docs.rs` 和 `console.log`，",
      "以及 [`Cargo.toml`](Cargo.toml:10-25)、[README](README.md:L12-L20)、[构建](Makefile:42)。",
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

    // 非文件路径与围栏代码块不生成按钮。
    expect(screen.queryByRole("button", { name: "process.env" })).toBeNull();
    expect(screen.queryByRole("button", { name: "docs.rs" })).toBeNull();
    expect(screen.queryByRole("button", { name: "console.log" })).toBeNull();
    expect(screen.queryByRole("button", { name: "crates/server/src/lib.rs" })).toBeNull();

    // 带行范围的本地链接经 rehypeProtectLocalLinks 保留 href，且内部不嵌套 button。
    const cargoLink = container.querySelector('a[href="Cargo.toml:10-25"]');
    const readmeLink = container.querySelector('a[href="README.md:L12-L20"]');
    const makeLink = container.querySelector('a[href="Makefile:42"]');
    expect(cargoLink).toBeTruthy();
    expect(cargoLink?.querySelector("button")).toBeNull();
    expect(readmeLink).toBeTruthy();
    expect(makeLink).toBeTruthy();

    fireEvent.click(readmeLink!);
    expect(onOpenLink).toHaveBeenCalledWith("README.md:L12-L20");
    fireEvent.click(cargoLink!);
    expect(onOpenLink).toHaveBeenCalledWith("Cargo.toml:10-25");
    fireEvent.click(makeLink!);
    expect(onOpenLink).toHaveBeenCalledWith("Makefile:42");
  });

  it("handleMarkdownLink 解析冒号行范围 files.rs:10-25 并发出带起止行号的文件打开请求", () => {
    useMesh.setState({
      sessions: [
        testSession({
          id: "s-1",
          title: "测试",
          model: "gpt-5.4",
          permission: "auto",
          created_at: 1000,
          updated_at: 1000,
        }),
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

  it("保护路径与魔术名中的双下划线（如 __init__.py）不被误解析为加粗，同时保留正常 __加粗__ 语义", () => {
    const onOpenLink = vi.fn();
    const md = [
      "且 [hy_v4_next_v2/__init__.py](file:///repo/hy_v4_next_v2/__init__.py) 与 [__init__.py](file:///repo/__init__.py) 以及 pkg/__pycache__/a.py、self.__init__() 只做导出。",
      "",
      "This is __important__. 以及 [__重要文档__](https://example.com) 仍保持加粗。",
    ].join("\n");

    const { container } = render(<Markdown text={md} onOpenLink={onOpenLink} />);
    const links = Array.from(container.querySelectorAll("a"));
    expect(links[0]?.textContent).toBe("hy_v4_next_v2/__init__.py");
    expect(links[0]?.querySelector("strong")).toBeNull();
    expect(links[1]?.textContent).toBe("__init__.py");
    expect(links[1]?.querySelector("strong")).toBeNull();
    expect(container.textContent).toContain("pkg/__pycache__/a.py");
    expect(container.textContent).toContain("self.__init__()");

    const strongs = Array.from(container.querySelectorAll("strong")).map((el) => el.textContent);
    expect(strongs).toEqual(["important", "重要文档"]);
    expect(links[2]?.querySelector("strong")?.textContent).toBe("重要文档");
  });
});

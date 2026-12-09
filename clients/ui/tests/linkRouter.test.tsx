import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { Markdown } from "../src/components/Markdown";
import {
  handleMarkdownLink,
  normalizeRelativePath,
  resolveRelativeWorkspacePath,
} from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";

describe("linkRouter", () => {
  beforeEach(() => {
    useMesh.setState({
      sessions: [
        makeSession({
          id: "s1",
          title: "测试",
          provider: "cursor",
          model: "grok-4.7",
          cwd: "/Users/me/code/demo-app",
        }),
      ],
      panels: {},
      fileOpenRequest: null,
      webOpenRequest: null,
      toasts: [],
    });
  });

  afterEach(() => {
    cleanup();
  });

  it("网页链接在 Hub 宿主机 Chrome 对应的内部网页标签打开", () => {
    handleMarkdownLink("s1", "https://arxiv.org/abs/2501.00001");
    const state = useMesh.getState();
    expect(state.webOpenRequest?.sessionId).toBe("s1");
    expect(state.webOpenRequest?.url).toBe("https://arxiv.org/abs/2501.00001");
    expect(state.panels.s1?.open).toBe(true);
    expect(state.panels.s1?.tab).toBe("web");
    expect(state.fileOpenRequest).toBeNull();
  });

  it("真实 Markdown 渲染的 file:// 行号链接可直接点击打开并阻断 javascript: 协议", () => {
    render(
      <Markdown
        text={
          "代码在 [interface.py](file:///Users/me/code/demo-app/src/core/router.py#L999-L1020)，" +
          "危险 [xss](javascript:alert(1))。"
        }
        onOpenLink={(url) => handleMarkdownLink("s1", url)}
      />,
    );

    const fileLink = screen.getByText("interface.py");
    expect(fileLink.getAttribute("href")).toBe(
      "file:///Users/me/code/demo-app/src/core/router.py#L999-L1020",
    );
    fireEvent.click(fileLink);
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "src/core/router.py",
      line: 999,
      endLine: 1020,
    });
    expect(useMesh.getState().panels.s1?.tab).toBe("files");

    const xssLink = screen.getByText("xss");
    expect(xssLink.getAttribute("href")).toBeNull();
  });

  it("项目内绝对路径与中文 URL 编码链接直达文件预览并解析行号", () => {
    handleMarkdownLink(
      "s1",
      "/Users/me/code/demo-app/docs/%E8%AE%BE%E8%AE%A1%E8%AF%B4%E6%98%8E.html",
    );
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "docs/设计说明.html",
      line: undefined,
    });
    expect(useMesh.getState().panels.s1?.tab).toBe("files");
  });

  it("Markdown 相对路径解析阻断工作区逃逸，同时允许项目外报告与相对插图直达文件预览", () => {
    expect(normalizeRelativePath(["docs", ".", "sub", "..", "a.html"])).toBe("docs/a.html");
    expect(resolveRelativeWorkspacePath("../README.md", "docs/guide.md")).toBe("README.md");
    expect(resolveRelativeWorkspacePath("../../etc/passwd", "docs/guide.md")).toBeNull();
    expect(
      resolveRelativeWorkspacePath(
        "./chart.png",
        "/Users/me/.gemini/antigravity-cli/brain/c1/report.md",
      ),
    ).toBe("/Users/me/.gemini/antigravity-cli/brain/c1/chart.png");

    handleMarkdownLink(
      "s1",
      "file:///Users/me/.gemini/antigravity-cli/brain/c1/summary_report.md",
    );
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "/Users/me/.gemini/antigravity-cli/brain/c1/summary_report.md",
    });
    expect(useMesh.getState().panels.s1?.tab).toBe("files");

    handleMarkdownLink("s1", "README.md:42");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "README.md",
      line: 42,
    });
  });
});

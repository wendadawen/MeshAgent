import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { Markdown } from "../src/components/Markdown";
import {
  directDownloadUrl,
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
          cwd: "/Users/me/code/AlloBit",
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
    vi.restoreAllMocks();
  });

  it("安装包、压缩包与 GitHub Release 下载链接交给系统浏览器", () => {
    const open = vi.spyOn(window, "open").mockImplementation(() => null);
    const dmg = "https://github.com/example/app/releases/download/v1/app.DMG?source=chat";
    const apk = "https://example.com/files/app.apk";
    render(<Markdown text={`[Mac 安装包](${dmg}) [Android 安装包](${apk})`} onOpenLink={(url) => handleMarkdownLink("s1", url)} />);
    fireEvent.click(screen.getByText("Mac 安装包"));
    fireEvent.click(screen.getByText("Android 安装包"));
    expect(open).toHaveBeenCalledWith(dmg, "_blank", "noopener,noreferrer");
    expect(open).toHaveBeenCalledWith(apk, "_blank", "noopener,noreferrer");
    expect(useMesh.getState().webOpenRequest).toBeNull();
    expect(useMesh.getState().panels.s1).toBeUndefined();
    expect(directDownloadUrl("https://example.com/archive%2Ezip?token=abc")).toBeTruthy();
    expect(directDownloadUrl("https://github.com/example/app/releases/latest/download/asset")).toBeTruthy();
    expect(directDownloadUrl("https://github.com/example/app/releases/tag/v1")).toBeNull();
    expect(directDownloadUrl("https://example.com/page?file=app.dmg")).toBeNull();
    expect(directDownloadUrl("https://example.com/report.pdf")).toBeNull();
  });

  it("远端 Hub 回环下载保留宿主机语义，同机 Mac 可交给系统浏览器", () => {
    const local = "http://127.0.0.1:8080/report.zip";
    const hub = { hubId:"hub",name:"Hub",lanUrls:["ws://192.168.1.5:39771/ws"],relayUrl:null,lanFirst:true,useRelay:false };
    useMesh.setState({ hubId:"hub",hubs:[hub] });
    expect(directDownloadUrl(local)).toBeNull();
    expect(directDownloadUrl("http://192.168.0.8/report.zip")).toBeNull();
    expect(directDownloadUrl("https://files.example.com/report.zip", "https://files.example.com/report")).toBeNull();
    expect(directDownloadUrl("https://localhost.example.com/report.zip")).toBeTruthy();
    useMesh.setState({ hubs:[{...hub,lanUrls:["ws://127.0.0.1:39771/ws"]}] });
    expect(directDownloadUrl(local)).toBe(local);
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
          "代码在 [interface.py](file:///Users/me/code/AlloBit/vllm/platforms/interface.py#L999-L1020)，" +
          "危险 [xss](javascript:alert(1))。"
        }
        onOpenLink={(url) => handleMarkdownLink("s1", url)}
      />,
    );

    const fileLink = screen.getByText("interface.py");
    expect(fileLink.getAttribute("href")).toBe(
      "file:///Users/me/code/AlloBit/vllm/platforms/interface.py#L999-L1020",
    );
    fireEvent.click(fileLink);
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "vllm/platforms/interface.py",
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
      "/Users/me/code/AlloBit/docs/%E6%B7%B7%E5%90%88%E4%BD%8D%E5%AE%BD.html",
    );
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "docs/混合位宽.html",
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
      "file:///Users/me/.gemini/antigravity-cli/brain/c1/kunlun_commit_triage.md",
    );
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "/Users/me/.gemini/antigravity-cli/brain/c1/kunlun_commit_triage.md",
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

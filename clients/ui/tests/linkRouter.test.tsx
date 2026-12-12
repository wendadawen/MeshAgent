import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import { Markdown } from "../src/components/Markdown";
import { openExternalUrl, startConnection } from "../src/state/connection";
import {
  directDownloadUrl,
  handleMarkdownLink,
  normalizeRelativePath,
  resolveRelativeWorkspacePath,
} from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";
import * as ui from "../src/state/ui";

describe("linkRouter", () => {
  beforeEach(() => {
    useMesh.setState({
      hubId: null,
      hubs: [],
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
    expect("webOpenRequest" in useMesh.getState()).toBe(false);
    expect(useMesh.getState().panels.s1).toBeUndefined();
    expect(directDownloadUrl("https://example.com/archive%2Ezip?token=abc")).toBeTruthy();
    expect(directDownloadUrl("https://github.com/example/app/releases/latest/download/asset")).toBeTruthy();
    expect(directDownloadUrl("https://github.com/example/app/releases/tag/v1")).toBeNull();
    expect(directDownloadUrl("https://example.com/page?file=app.dmg")).toBeNull();
    expect(directDownloadUrl("https://example.com/report.pdf")).toBeNull();
  });

  it("远端 Hub 回环下载保留宿主机语义，同机 Mac 可交给系统浏览器", () => {
    const local = "http://127.0.0.1:8080/report.zip";
    const hub = { hubId:"hub",name:"Hub",lanUrls:["ws://192.168.1.5:39771/ws"],relayUrl:null,networkMode:"lan_only" as const };
    useMesh.setState({ hubId:"hub",hubs:[hub] });
    expect(directDownloadUrl(local)).toBeNull();
    expect(directDownloadUrl("http://192.168.0.8/report.zip")).toBeNull();
    expect(directDownloadUrl("https://files.example.com/report.zip", "https://files.example.com/report")).toBeNull();
    expect(directDownloadUrl("https://localhost.example.com/report.zip")).toBeTruthy();
    useMesh.setState({ hubs:[{...hub,lanUrls:["ws://127.0.0.1:39771/ws"]}] });
    expect(directDownloadUrl(local)).toBe(local);
  });

  it("聊天中点击普通 http/https 链接走本机外部打开，绝不在远端浏览器导航", async () => {
    const bridge = createMockBridge();
    const external = vi.spyOn(bridge, "openExternal").mockResolvedValue(undefined);
    const invokeSpy = vi.spyOn(bridge, "invoke");
    const stop = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
      const sid = useMesh.getState().sessions[0]!.id;
      const url = "https://arxiv.org/abs/2501.00001";
      render(<Markdown text={`[论文](${url})`} onOpenLink={(href) => handleMarkdownLink(sid, href)} />);
      fireEvent.click(screen.getByText("论文"));

      expect(external).toHaveBeenCalledWith(url);
      const state = useMesh.getState();
      expect("webOpenRequest" in state).toBe(false);
      expect("openWorkspaceWeb" in ui).toBe(false);
      expect("addWebTab" in ui).toBe(false);
      expect(state.panels[sid]).toBeUndefined();
      expect(state.fileOpenRequest).toBeNull();
      expect(
        invokeSpy.mock.calls.some(
          ([, cmd]) => cmd.type === "web_cdp_new_tab" || cmd.type === "web_cdp_navigate",
        ),
      ).toBe(false);
    } finally {
      stop();
    }
  });

  it("阻断恶意 URL、危险协议与非同机 Hub 本地地址误开", () => {
    const open = vi.spyOn(window, "open").mockImplementation(() => null);
    const copy = vi.spyOn(ui, "copyText").mockImplementation(() => undefined);
    const remoteHub = {
      hubId: "hub-r",
      name: "Remote",
      lanUrls: ["ws://192.168.1.5:39771/ws"],
      relayUrl: null,
      networkMode: "lan_only" as const,
    };
    useMesh.setState({ hubId: "hub-r", hubs: [remoteHub] });

    for (const bad of [
      "https://",
      "https://.",
      "https://example.com/\r\ninject",
      "https://example.com/\u0000x",
      "https://trusted.com@evil.com/login",
      "http://evil com/path",
      "javascript:alert(1)",
      "java\nscript:alert(1)",
      "vbscript:msgbox(1)",
      "data:text/html,<script>alert(1)</script>",
      "blob:https://example.com/1",
    ]) {
      handleMarkdownLink("s1", bad);
      openExternalUrl(bad);
    }
    expect(open).not.toHaveBeenCalled();

    handleMarkdownLink("s1", "mailto:ops@example.com");
    handleMarkdownLink("s1", "custom://open/x");
    expect(open).not.toHaveBeenCalled();
    expect(copy).toHaveBeenCalledTimes(2);

    for (const localUrl of [
      "http://127.0.0.1:3000/dashboard",
      "http://localhost:8080/api",
      "http://[::1]:5173/",
      "http://[::]:8080/",
      "http://0.0.0.0:8000/",
      "http://192.168.1.5:3000/",
      "http://10.0.0.2/admin",
      "http://172.16.0.1/status",
      "http://169.254.169.254/latest/meta-data",
      "http://intranet/secret",
      "http://printer.local/",
      "http://2130706433:8080/",
      "http://[::ffff:127.0.0.1]:8080/",
    ]) {
      handleMarkdownLink("s1", localUrl);
    }
    expect(open).not.toHaveBeenCalled();
    expect(useMesh.getState().panels.s1).toBeUndefined();
    expect(useMesh.getState().toasts.some((t) => t.tone === "error")).toBe(true);

    useMesh.setState({ hubs: [{ ...remoteHub, lanUrls: ["ws://127.0.0.1:39771/ws"] }] });
    handleMarkdownLink("s1", "http://127.0.0.1:3000/dashboard");
    expect(open).toHaveBeenCalledWith("http://127.0.0.1:3000/dashboard", "_blank", "noopener,noreferrer");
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

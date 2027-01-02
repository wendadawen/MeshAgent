import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import { Markdown } from "../src/components/Markdown";
import { openExternalUrl, startConnection } from "../src/state/connection";
import {
  canOpenDownloadOnClient,
  handleMarkdownLink,
  isAbsoluteFilePath,
  normalizeRelativePath,
  openHtmlPreviewLocalLink,
  resolveRelativeFromDir,
  resolveWorkspaceImageRef,
} from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";
import * as ui from "../src/state/ui";
import { resetMeshState } from "./fixtures/domain";

describe("linkRouter", () => {
  it("拦截双重编码穿越、方向控制符、反斜杠和编码后的脚本协议", () => {
    for (const href of ["%252e%252e/secret.md", "a\u202eb.md"]) {
      expect(openHtmlPreviewLocalLink("s1", href, "/work/doc/a.html")).toBe(false);
    }
    expect(normalizeRelativePath(["..\\secret"])).toBeNull();
    handleMarkdownLink("s1", "javascript%3aalert(1)");
    expect(useMesh.getState().fileOpenRequest).toBeNull();
  });

  beforeEach(() => {
    resetMeshState({
      sessions: [
        makeSession({
          id: "s1",
          title: "测试",
          provider: "agy",
          model: "gemini-2.5-pro",
          cwd: "/Users/me/code/demo-app",
        }),
      ],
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
    render(
      <Markdown
        text={`[Mac 安装包](${dmg}) [Android 安装包](${apk})`}
        onOpenLink={(url) => handleMarkdownLink("s1", url)}
      />,
    );
    fireEvent.click(screen.getByText("Mac 安装包"));
    fireEvent.click(screen.getByText("Android 安装包"));
    expect(open).toHaveBeenCalledWith(dmg, "_blank", "noopener,noreferrer");
    expect(open).toHaveBeenCalledWith(apk, "_blank", "noopener,noreferrer");
    expect("webOpenRequest" in useMesh.getState()).toBe(false);
    expect(useMesh.getState().panels.s1).toBeUndefined();
  });

  it("远端 Hub 回环下载保留宿主机语义，同机 Mac 可交给系统浏览器", () => {
    const local = "http://127.0.0.1:8080/report.zip";
    const hub = {
      hubId: "hub",
      name: "Hub",
      lanUrls: ["ws://192.168.1.5:39771/ws"],
      relayUrl: null,
      networkMode: "lan_only" as const,
    };
    useMesh.setState({ hubId: "hub", hubs: [hub] });
    expect(canOpenDownloadOnClient(local)).toBe(false);
    expect(canOpenDownloadOnClient("http://2130706433/report.zip")).toBe(false);
    // 局域网与内网地址交给本机浏览器。
    expect(canOpenDownloadOnClient("http://192.168.0.8/report.zip")).toBe(true);
    expect(canOpenDownloadOnClient("http://nas:8080/report.zip")).toBe(true);
    expect(canOpenDownloadOnClient("https://localhost.example.com/report.zip")).toBe(true);
    useMesh.setState({
      localHub: { supported: true, running: true, pairingCode: null, nodeId: "hub" },
    });
    expect(canOpenDownloadOnClient(local)).toBe(true);
  });

  it("聊天中点击普通 http/https 链接走本机外部打开，绝不在远端浏览器导航", async () => {
    const bridge = createMockBridge();
    const external = vi.spyOn(bridge, "openExternal").mockResolvedValue(undefined);
    const stop = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
      const sid = useMesh.getState().sessions[0]!.id;
      const url = "https://arxiv.org/abs/2501.00001";
      render(
        <Markdown text={`[论文](${url})`} onOpenLink={(href) => handleMarkdownLink(sid, href)} />,
      );
      fireEvent.click(screen.getByText("论文"));

      expect(external).toHaveBeenCalledWith(url);
      const state = useMesh.getState();
      expect("webOpenRequest" in state).toBe(false);
      expect("openWorkspaceWeb" in ui).toBe(false);
      expect("addWebTab" in ui).toBe(false);
      expect(state.panels[sid]).toBeUndefined();
      expect(state.fileOpenRequest).toBeNull();
    } finally {
      stop();
    }
  });

  it("阻断恶意 URL、危险协议与非同机 Hub 本地地址误开", () => {
    const open = vi.spyOn(window, "open").mockImplementation(() => null);
    const copy = vi.spyOn(ui, "copyText").mockResolvedValue(true);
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
      "http://app.localhost:8000/",
      "http://2130706433:8080/",
      "http://[::ffff:127.0.0.1]:8080/",
    ]) {
      handleMarkdownLink("s1", localUrl);
    }
    expect(open).not.toHaveBeenCalled();
    expect(useMesh.getState().panels.s1).toBeUndefined();
    expect(useMesh.getState().toasts.some((t) => t.tone === "error")).toBe(true);

    // 局域网与内网地址照常交给本机浏览器。
    for (const lanUrl of [
      "http://192.168.1.5:3000/",
      "http://10.0.0.2/admin",
      "http://intranet/wiki",
      "http://printer.local/",
    ]) {
      handleMarkdownLink("s1", lanUrl);
      expect(open).toHaveBeenLastCalledWith(lanUrl, "_blank", "noopener,noreferrer");
    }

    useMesh.setState({
      localHub: { supported: true, running: true, pairingCode: null, nodeId: "hub-r" },
    });
    handleMarkdownLink("s1", "http://127.0.0.1:3000/dashboard");
    expect(open).toHaveBeenCalledWith(
      "http://127.0.0.1:3000/dashboard",
      "_blank",
      "noopener,noreferrer",
    );
  });

  it("真实 Markdown 渲染的 file:// 行号链接可直接点击打开并阻断 javascript: 协议", () => {
    render(
      <Markdown
        text={
          "代码在 [router.py](file:///Users/me/code/demo-app/src/core/router.py#L999-L1020)，" +
          "危险 [xss](javascript:alert(1))。"
        }
        onOpenLink={(url) => handleMarkdownLink("s1", url)}
      />,
    );

    const fileLink = screen.getByText("router.py");
    expect(fileLink.getAttribute("href")).toBeNull();
    expect(fileLink.getAttribute("role")).toBe("link");
    expect(fileLink.getAttribute("title")).toBe(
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

    useMesh.setState({ fileOpenRequest: null });
    fireEvent.keyDown(fileLink, { key: "Enter" });
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "src/core/router.py",
      line: 999,
      endLine: 1020,
    });

    const xssLink = screen.getByText("xss");
    expect(xssLink.getAttribute("href")).toBeNull();
  });

  it("项目内绝对路径与中文 URL 编码链接直达文件预览并解析行号", () => {
    handleMarkdownLink(
      "s1",
      "/Users/me/code/demo-app/notes/%E8%AE%BE%E8%AE%A1%E8%AF%B4%E6%98%8E.html",
    );
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "notes/设计说明.html",
      line: undefined,
    });
    expect(useMesh.getState().panels.s1?.tab).toBe("files");
  });

  it("Markdown 相对路径解析阻断工作区逃逸，同时允许项目外报告与相对插图直达文件预览", () => {
    expect(normalizeRelativePath(["notes", ".", "sub", "..", "a.html"])).toBe("notes/a.html");
    expect(resolveWorkspaceImageRef("../README.md", "notes/guide.md")).toBe("README.md");
    expect(resolveWorkspaceImageRef("../../etc/passwd", "notes/guide.md")).toBeNull();
    expect(resolveWorkspaceImageRef("./chart.png", "/Users/me/reports/c1/report.md")).toBe(
      "/Users/me/reports/c1/chart.png",
    );

    handleMarkdownLink("s1", "file:///Users/me/reports/c1/summary_report.md");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "/Users/me/reports/c1/summary_report.md",
    });
    expect(useMesh.getState().panels.s1?.tab).toBe("files");

    handleMarkdownLink("s1", "README.md:42");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "README.md",
      line: 42,
    });
  });

  it("支持无扩展名白名单文件行号与含 %23/%3F 编码字符的文件路径直达预览", () => {
    handleMarkdownLink("s1", "Makefile:42");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "Makefile",
      line: 42,
      endLine: undefined,
    });

    handleMarkdownLink("s1", "Dockerfile:L10-L15");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "Dockerfile",
      line: 10,
      endLine: 15,
    });

    handleMarkdownLink("s1", "LICENSE:3");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "LICENSE",
      line: 3,
    });

    // %23 与 %3F 解码后成为字面 # / ?，不得在相对路径解析时被二次 split(/[?#]/) 截断。
    handleMarkdownLink("s1", "notes/C%23-guide.md#L10-L20");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "notes/C#-guide.md",
      line: 10,
      endLine: 20,
    });

    handleMarkdownLink("s1", "docs/what%3F.md?raw=1#L5");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "docs/what?.md",
      line: 5,
      endLine: undefined,
    });
  });

  it("正确识别 Windows 盘符根、反斜杠与 ~/ 根目录，拦截绝对 relPath", () => {
    expect(isAbsoluteFilePath("C:\\Users\\me\\a.ts")).toBe(true);
    expect(isAbsoluteFilePath("C:/")).toBe(true);
    expect(isAbsoluteFilePath("~/docs/a.md")).toBe(true);
    expect(isAbsoluteFilePath("~\\docs\\a.md")).toBe(true);
    expect(isAbsoluteFilePath("\\\\server\\share\\a.txt")).toBe(false);
    expect(isAbsoluteFilePath("//host/share/a.txt")).toBe(false);

    // 根目录解析不产生 C:/:/foo.txt，保留 ~/ 根且拒绝绝对 relPath
    expect(resolveRelativeFromDir("foo.txt", "C:/")).toBe("C:/foo.txt");
    expect(resolveRelativeFromDir("sub\\bar.txt", "C:\\")).toBe("C:/sub/bar.txt");
    expect(resolveRelativeFromDir("foo.txt", "~/")).toBe("~/foo.txt");
    expect(resolveRelativeFromDir("foo.txt", "~///")).toBe("~/foo.txt");
    expect(resolveRelativeFromDir("/etc/passwd", "/Users/me/app")).toBeNull();
    expect(resolveRelativeFromDir("C:\\Windows\\win.ini", "C:/Users/me")).toBeNull();
    expect(resolveRelativeFromDir("~/secret", "/Users/me/app")).toBeNull();
    expect(resolveWorkspaceImageRef("./bar.txt", "C:/foo.txt")).toBe("C:/bar.txt");

    const remoteHub = {
      hubId: "hub-r",
      name: "Remote",
      lanUrls: ["ws://192.168.1.5:39771/ws"],
      relayUrl: null,
      networkMode: "lan_only" as const,
    };
    useMesh.setState({ hubId: "hub-r", hubs: [remoteHub] });

    // R3-E P2-1: file:///C%3A/a.ts 解码后再剥盘符前导 /；拒绝 C:foo.txt 与 ~/../ 根逃逸；绝对 baseFilePath 越界不回退 cwd
    useMesh.setState({ fileOpenRequest: null, toasts: [] });
    handleMarkdownLink("s1", "file:///C%3A/work/a.ts");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "C:/work/a.ts",
    });

    expect(resolveRelativeFromDir("C:foo.txt", "/Users/me/app")).toBeNull();
    expect(resolveWorkspaceImageRef("C:foo.txt", "notes/a.md")).toBeNull();

    useMesh.setState({ fileOpenRequest: null, toasts: [] });
    handleMarkdownLink("s1", "~/../etc/passwd");
    expect(useMesh.getState().fileOpenRequest).toBeNull();
    expect(useMesh.getState().toasts.some((t) => t.tone === "error")).toBe(true);

    useMesh.setState({ fileOpenRequest: null, toasts: [] });
    handleMarkdownLink("s1", "../../../../etc/passwd", "/Users/me/reports/a.md");
    expect(useMesh.getState().fileOpenRequest).toBeNull();
    expect(useMesh.getState().toasts.some((t) => t.tone === "error")).toBe(true);
  });

  it("保留含字面 # / ? 的本地文件名与图片路径，并拦截 file%3a/// 与 ftp%3a// 编码协议绕过", () => {
    const copy = vi.spyOn(ui, "copyText").mockResolvedValue(true);

    useMesh.setState({ fileOpenRequest: null });
    handleMarkdownLink("s1", "docs/C#.cs");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({ path: "docs/C#.cs" });

    useMesh.setState({ fileOpenRequest: null });
    handleMarkdownLink("s1", "docs/item #1.md#L10-L20");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      path: "docs/item #1.md",
      line: 10,
      endLine: 20,
    });

    useMesh.setState({ fileOpenRequest: null });
    handleMarkdownLink("s1", "src/what?.ts");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({ path: "src/what?.ts" });

    expect(resolveWorkspaceImageRef("assets/fig#1.png", "docs/a.md")).toBe("docs/assets/fig#1.png");
    expect(resolveWorkspaceImageRef("assets/why?.png", "docs/a.md")).toBe("docs/assets/why?.png");
    expect(resolveWorkspaceImageRef("file%3a///etc/passwd")).toBeNull();
    expect(resolveWorkspaceImageRef("ftp%3a//example.com/a.png")).toBeNull();

    useMesh.setState({ fileOpenRequest: null });
    handleMarkdownLink("s1", "file%3a///etc/passwd");
    expect(useMesh.getState().fileOpenRequest).toBeNull();

    handleMarkdownLink("s1", "ftp%3a//example.com/a");
    expect(useMesh.getState().fileOpenRequest).toBeNull();
    expect(copy).toHaveBeenCalledWith("ftp%3a//example.com/a", "已复制链接");
  });

  it("保留含 # 带行号文件名、路径空格与尾随空格，并拒绝盘符相对路径 C:foo.rs", () => {
    const copy = vi.spyOn(ui, "copyText").mockResolvedValue(true);

    for (const [input, expected] of [
      ["C#.cs:10", { path: "C#.cs", line: 10 }],
      ["src/foo#bar.ts:12", { path: "src/foo#bar.ts", line: 12 }],
      ["src/foo#bar.ts:12#section", { path: "src/foo#bar.ts", line: 12 }],
      ["/Users/me/dir /file.ts", { path: "/Users/me/dir /file.ts" }],
      ["dir/foo%20", { path: "dir/foo " }],
    ] as const) {
      useMesh.setState({ fileOpenRequest: null });
      handleMarkdownLink("s1", input);
      expect(useMesh.getState().fileOpenRequest).toMatchObject(expected);
    }

    expect(normalizeRelativePath(["dir ", " .. ", "foo "])).toBe("dir / .. /foo ");

    useMesh.setState({ fileOpenRequest: null, toasts: [] });
    handleMarkdownLink("s1", "C:foo.rs");
    expect(useMesh.getState().fileOpenRequest).toBeNull();
    expect(copy).not.toHaveBeenCalled();
    expect(
      useMesh.getState().toasts.some((t) => t.text === "文件路径无效" && t.tone === "error"),
    ).toBe(true);
  });

  it("无项目会话（cwd=null）点击沙箱内相对文件链接直达预览，越界 ../ 仍拦截", () => {
    const noCwd = makeSession({
      id: "s-nocwd",
      title: "无项目会话",
      provider: "codex",
      model: "mock",
      cwd: null,
    });
    useMesh.setState({ sessions: [noCwd], fileOpenRequest: null, panels: {}, toasts: [] });
    const copy = vi.spyOn(ui, "copyText").mockResolvedValue(true);

    handleMarkdownLink("s-nocwd", "appeal-draft.md");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s-nocwd",
      path: "appeal-draft.md",
      line: undefined,
    });
    expect(useMesh.getState().panels["s-nocwd"]?.tab).toBe("files");
    expect(copy).not.toHaveBeenCalled();

    useMesh.setState({ fileOpenRequest: null });
    handleMarkdownLink("s-nocwd", "./sub/ref.md#L12-L20", "notes/appeal-draft.md");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s-nocwd",
      path: "notes/sub/ref.md",
      line: 12,
      endLine: 20,
    });

    useMesh.setState({ fileOpenRequest: null, toasts: [] });
    handleMarkdownLink("s-nocwd", "../../etc/passwd");
    expect(useMesh.getState().fileOpenRequest).toBeNull();
    expect(
      useMesh.getState().toasts.some((t) => t.text === "文件路径无效" && t.tone === "error"),
    ).toBe(true);
  });
});

// 第 5 期工作区辅助套件（文件树行号引用、Git 提交图、后台任务、网页代理/CDP、会话用量排行）与第 6 期 /side 旁路对话回归测试。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { openSideSession, promoteSideSession } from "../src/state/side";
import { useMesh } from "../src/state/store";
import { UsagePage } from "../src/views/settings/UsagePage";
import { SessionList } from "../src/views/sidebar/SessionList";
import { BgTasksTab } from "../src/views/workspace/BgTasksTab";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { WebTab } from "../src/views/workspace/WebTab";

describe("第 5 期工作区与第 6 期 /side 旁路对话", () => {
  let stopBoot: (() => void) | null = null;

  beforeEach(async () => {
    const bridge = createMockBridge();
    stopBoot = startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(0);
    });
  });

  afterEach(() => {
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("FilesTab 浏览目录树、打开预览并点击行号插入主输入框引用", async () => {
    const session = useMesh.getState().sessions[0];
    const { findByText, getByTitle } = render(<FilesTab session={session} />);
    const readme = await findByText("README.md");
    fireEvent.click(readme);
    const line1 = await waitFor(() => getByTitle("引用 README.md:L1"));
    fireEvent.click(line1);
    const ins = useMesh.getState().composerInsert;
    expect(ins?.sessionId).toBe(session.id);
    expect(ins?.text).toContain("README.md:L1");
  });

  it("GitTab 加载提交图并点击查看变更文件与 diff", async () => {
    const session = useMesh.getState().sessions[0];
    const { findByText } = render(<GitTab session={session} />);
    const commit = await findByText("feat: 第五期工作区与第六期旁路对话");
    fireEvent.click(commit);
    await findByText("crates/server/src/lib.rs");
    await findByText("+pub async fn start_server() {}");
  });

  it("BgTasksTab 启动后台任务、查看日志并停止任务", async () => {
    const session = useMesh.getState().sessions[0];
    const { getByPlaceholderText, getByText, findByText } = render(<BgTasksTab session={session} />);
    const input = getByPlaceholderText("输入后台命令（如 npm run dev、cargo watch）");
    fireEvent.change(input, { target: { value: "npm run dev" } });
    fireEvent.click(getByText("启动"));
    await findByText("npm run dev");
    const stopBtn = await findByText("停止");
    fireEvent.click(stopBtn);
    await findByText(/已结束/);
  });

  it("WebTab 支持本机代理预览与 CDP 实况标签扫描", async () => {
    const session = useMesh.getState().sessions[0];
    const { getByText, findByTitle, findByText } = render(<WebTab session={session} />);
    fireEvent.click(getByText("前往"));
    await findByTitle("http://localhost:5173/");
    fireEvent.click(getByText("浏览器实况 (CDP)"));
    fireEvent.click(getByText("扫描本机浏览器标签"));
    await findByText("Local Dev App");
  });

  it("UsagePage 展示会话用量排行", async () => {
    const { findByText } = render(<UsagePage />);
    await findByText("会话用量排行（近 7 天）");
    const firstTitle = useMesh.getState().sessions[0].title;
    await findByText(firstTitle);
  });

  it("/side 旁路对话不出现在左侧栏主列表，转正后回到顶层列表", async () => {
    const main = useMesh.getState().sessions[0];
    const side = await openSideSession(main.id, false);
    expect(side).not.toBeNull();
    expect(side?.side_of).toBe(main.id);
    expect(useMesh.getState().sideOpen[main.id]).toBe(true);

    const { queryByText, findByText } = render(<SessionList query="" narrow={false} />);
    expect(queryByText(side!.title)).toBeNull();

    const ok = await promoteSideSession(main.id, side!.id);
    expect(ok).toBe(true);
    await findByText(side!.title);
  });
});

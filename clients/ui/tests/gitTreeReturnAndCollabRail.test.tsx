// 专项回归测试：Git 压缩目录树分层、跨页返回原位置导航与宽屏右侧协作栏。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { ChatView } from "../src/views/chat/ChatView";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { buildGitFileTree } from "../src/views/workspace/gitFileTree";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testFile, testSession } from "./fixtures/domain";

describe("Git 压缩目录树、返回原位置与宽屏协作栏", () => {
  beforeEach(() => {
    usePrefs.getState().set({ collabRailCollapsed: false });
    resetMeshState({
      hubId: "hub-1",
      connection: testConnectedState("hub-1", "Hub 1"),
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("buildGitFileTree 按目录分层、单链目录压缩、目录在前文件在后并归类重命名", () => {
    const paths = [
      "Cargo.toml",
      "clients/ui/src/components/SearchableSelect.module.css",
      "clients/ui/src/views/workspace/GitTab.tsx",
      "clients/ui/src/views/workspace/GitTab.module.css",
      "clients/ui/tests/gitHistory.test.tsx",
      "clients/ui/tests/{old.ts => renamed.ts}",
    ];
    const tree = buildGitFileTree(
      paths,
      (p) => p,
      (p) => p,
    );
    expect(
      tree.map((n) => (n.kind === "dir" ? `dir:${n.label}(${n.fileCount})` : `file:${n.name}`)),
    ).toEqual(["dir:clients/ui(5)", "file:Cargo.toml"]);
    const uiDir = tree[0]!;
    expect(uiDir.kind).toBe("dir");
    if (uiDir.kind === "dir") {
      expect(
        uiDir.children.map((n) => (n.kind === "dir" ? `${n.label}(${n.fileCount})` : n.name)),
      ).toEqual(["src(3)", "tests(2)"]);
      const srcDir = uiDir.children[0]!;
      if (srcDir.kind === "dir") {
        expect(
          srcDir.children.map((n) => (n.kind === "dir" ? `${n.label}(${n.fileCount})` : n.name)),
        ).toEqual(["components(1)", "views/workspace(2)"]);
      }
      const testsDir = uiDir.children[1]!;
      if (testsDir.kind === "dir") {
        expect(testsDir.children.map((n) => (n.kind === "file" ? n.name : ""))).toEqual([
          "gitHistory.test.tsx",
          "old.ts → renamed.ts",
        ]);
      }
    }
  });

  it("从对话或 Git 跳入文件预览后，点击返回精准回到原位置而不强跳文件树", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "a.ts", path: "a.ts", is_dir: false, size: 12 }],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(testFile("a.ts", "const x = 1;"));

    const session = testSession({ id: "s-ret", cwd: "/repo" });
    useMesh.setState({
      sessions: [session],
      activeId: session.id,
      panels: { [session.id]: { open: true, tab: "git" } },
    });

    render(<FilesTab session={session} active />);
    // 1) 从 Git 标签跳进文件预览 -> 返回应直接切回 Git 标签
    act(() => openWorkspaceFile(session.id, "a.ts"));
    const backToGit = await screen.findByTitle("返回 Git");
    fireEvent.click(backToGit);
    expect(useMesh.getState().panels[session.id]?.tab).toBe("git");

    // 2) 从对话（工作区关闭态）跳进文件预览 -> 返回应直接收起工作区回到对话
    useMesh.setState({
      panels: { [session.id]: { open: false, tab: "git" } },
    });
    act(() => openWorkspaceFile(session.id, "a.ts"));
    const backToChat = await screen.findByTitle("返回对话");
    fireEvent.click(backToChat);
    expect(useMesh.getState().panels[session.id]?.open).toBe(false);
    expect(useMesh.getState().panels[session.id]?.tab).toBe("git");
  });

  it("宽屏（≥1440px）且工作区关闭时右侧自动展开协作栏并隐藏底部重复协作条，可收起与重开", async () => {
    const origMatch = window.matchMedia;
    vi.spyOn(window, "matchMedia").mockImplementation((query: string) => ({
      matches: query.includes("1440px"),
      media: query,
      onchange: null,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      addListener: vi.fn(),
      removeListener: vi.fn(),
      dispatchEvent: vi.fn(),
    }));
    try {
      const session = testSession({ id: "s-wide", title: "宽屏协作", cwd: "/repo" });
      useMesh.setState({
        sessions: [session],
        activeId: session.id,
        timelines: {
          [session.id]: {
            entries: [],
            open: null,
            firstSeq: null,
            lastSeq: 0,
            loaded: true,
            hasMore: false,
            loadingMore: false,
            loadEarlierFailed: false,
            lastUser: null,
            userPending: false,
            context: null,
            contextHistory: [],
            contextPeak: 0,
            contextCompactions: 0,
            turnCount: 0,
            totalUsage: {
              input_tokens: 0,
              output_tokens: 0,
              total_tokens: 0,
              cache_read_tokens: 0,
              cache_creation_tokens: 0,
            },
            hasUsage: false,
            statsSeq: 0,
            statsAuthoritative: false,
          },
        },
        collabs: {
          [session.id]: [
            {
              child_id: "c1",
              title: "子代理一",
              provider: "agy",
              model: "gemini",
              status: "running",
              archived: false,
              active_bg_tasks: 0,
              turns: [],
            },
          ],
        },
      });

      const { container } = render(
        <ChatView narrow={false} collapsed={false} onExpand={() => {}} />,
      );
      expect(container.querySelector("[data-collab-rail]")).not.toBeNull();
      // 右侧常驻栏激活时，消息流底部不再重复渲染内联协作卡片
      expect(screen.queryByRole("region", { name: "协作会话" })).toBeNull();

      // 收起后顶栏出现「展开右侧协作栏」入口，且内联协作恢复
      fireEvent.click(screen.getByRole("button", { name: "收起协作栏" }));
      await waitFor(() => expect(container.querySelector("[data-collab-rail]")).toBeNull());
      expect(screen.getByRole("region", { name: "协作会话" })).toBeTruthy();

      // 再次点顶栏按钮重新展开右侧栏
      fireEvent.click(screen.getByRole("button", { name: "展开右侧协作栏" }));
      await waitFor(() => expect(container.querySelector("[data-collab-rail]")).not.toBeNull());
    } finally {
      window.matchMedia = origMatch;
    }
  });

  it("进入子代理后右侧家族协作栏常驻且高亮当前项，支持点击兄弟子代理与顶栏面包屑零折返切换", async () => {
    const origMatch = window.matchMedia;
    vi.spyOn(window, "matchMedia").mockImplementation((query: string) => ({
      matches: query.includes("1440px"),
      media: query,
      onchange: null,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      addListener: vi.fn(),
      removeListener: vi.fn(),
      dispatchEvent: vi.fn(),
    }));
    try {
      const parent = testSession({ id: "p-fam", title: "总控主会话", cwd: "/repo" });
      const c1 = testSession({
        id: "c-fam-1",
        parent_id: "p-fam",
        title: "子代理一",
        cwd: "/repo",
        status: "running",
      });
      const c2 = testSession({
        id: "c-fam-2",
        parent_id: "p-fam",
        title: "子代理二",
        cwd: "/repo",
        status: "idle",
      });
      const emptyTl = {
        entries: [],
        open: null,
        firstSeq: null,
        lastSeq: 0,
        loaded: true,
        hasMore: false,
        loadingMore: false,
        loadEarlierFailed: false,
        lastUser: null,
        userPending: false,
        context: null,
        contextHistory: [],
        contextPeak: 0,
        contextCompactions: 0,
        turnCount: 0,
        totalUsage: {
          input_tokens: 0,
          output_tokens: 0,
          total_tokens: 0,
          cache_read_tokens: 0,
          cache_creation_tokens: 0,
        },
        hasUsage: false,
        statsSeq: 0,
        statsAuthoritative: false,
      };
      useMesh.setState({
        sessions: [parent, c1, c2],
        activeId: c1.id,
        timelines: { [parent.id]: emptyTl, [c1.id]: emptyTl, [c2.id]: emptyTl },
        collabs: {
          [parent.id]: [
            {
              child_id: c1.id,
              title: c1.title,
              provider: "agy",
              model: "gemini",
              status: "running",
              archived: false,
              active_bg_tasks: 0,
              turns: [],
            },
            {
              child_id: c2.id,
              title: c2.title,
              provider: "agy",
              model: "gemini",
              status: "idle",
              archived: false,
              active_bg_tasks: 1,
              turns: [],
            },
          ],
        },
      });

      const { container } = render(
        <ChatView narrow={false} collapsed={false} onExpand={() => {}} />,
      );
      const curRail = () => container.querySelector("[data-collab-rail]") as HTMLElement;
      expect(curRail()).not.toBeNull();
      expect(curRail().querySelector('[data-collab-parent="p-fam"]')).not.toBeNull();
      expect(
        curRail().querySelector('[data-collab-child="c-fam-1"]')?.getAttribute("data-current"),
      ).toBe("true");

      // 在右侧栏直接点击兄弟子代理二，零折返直切
      fireEvent.click(curRail().querySelector('[data-collab-child="c-fam-2"] button')!);
      await waitFor(() => expect(useMesh.getState().activeId).toBe("c-fam-2"));
      expect(
        curRail().querySelector('[data-collab-child="c-fam-2"]')?.getAttribute("data-current"),
      ).toBe("true");

      // 点击顶栏左上父会话面包屑一秒回主会话
      fireEvent.click(screen.getByRole("button", { name: "返回主会话" }));
      await waitFor(() => expect(useMesh.getState().activeId).toBe("p-fam"));
      expect(
        curRail().querySelector('[data-collab-parent="p-fam"]')?.getAttribute("data-current"),
      ).toBe("true");
    } finally {
      window.matchMedia = origMatch;
    }
  });
});

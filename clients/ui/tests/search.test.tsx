// 全局搜索与筛选交互测试：SearchableSelect、Git 分支搜索、目录筛选跳转、会话内搜索、文件内搜索、日志筛选与多模型搜索。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { saveAndroidFile } from "../src/bridge/androidNative";
import { createMockBridge } from "../src/bridge/mock";
import { Markdown } from "../src/components/Markdown";
import { SearchableSelect } from "../src/components/SearchableSelect";
import { ToolCard } from "../src/components/ToolCard";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { downloadFile } from "../src/state/downloads";
import type { Entry } from "../src/state/types";
import { findMatchingEntryKeys } from "../src/views/chat/ChatSearchBar";
import { QuotaPopover } from "../src/views/sidebar/QuotaStrip";
import { resolveImageMime } from "../src/views/composer/ComposerParts";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { openNewChat } from "../src/state/actions";
import { ChatView } from "../src/views/chat/ChatView";
import * as hub from "../src/state/hubActions";
import { testModel as makeModel, testTurn } from "./fixtures/domain";
import { DirPicker } from "../src/views/dialogs/DirPicker";
import { HubServicePage } from "../src/views/settings/HubPages";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { findMatchingLineNumbers } from "../src/views/workspace/filePreviewHelpers";
import { GitTab } from "../src/views/workspace/GitTab";
import { TasksTab } from "../src/views/workspace/TasksTab";

describe("搜索与筛选能力", () => {
  let stopBoot: (() => void) | null = null;

  beforeEach(async () => {
    useMesh.setState({ panels: {}, mode: "chat", newChat: null, drafts: {}, hubDrafts: {} });
    const bridge = createMockBridge();
    stopBoot = startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(0);
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    stopBoot?.();
    stopBoot = null;
  });

  it("SearchableSelect 支持多关键词分组筛选与键盘回车选择", () => {
    const onChange = vi.fn();
    const groups = [
      { label: "范围", options: [{ value: "__all__", label: "全部分支" }] },
      {
        label: "本地分支",
        options: [
          { value: "main", label: "main", meta: "当前" },
          {
            value: "backup/release-prep-v1",
            label: "backup/release-prep-v1",
          },
          { value: "backup/perf-baseline", label: "backup/perf-baseline" },
        ],
      },
    ];
    const { getByTitle, getByPlaceholderText, queryByText } = render(
      <SearchableSelect
        value="main"
        title="切换分支视图"
        searchPlaceholder="搜索分支…"
        groups={groups}
        onChange={onChange}
      />,
    );

    fireEvent.click(getByTitle("切换分支视图"));
    const input = getByPlaceholderText("搜索分支…");
    fireEvent.change(input, { target: { value: "backup prep" } });
    expect(queryByText("backup/release-prep-v1")).toBeTruthy();
    expect(queryByText("backup/perf-baseline")).toBeNull();
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onChange).toHaveBeenCalledWith("backup/release-prep-v1");
  });

  it("GitTab 默认定位当前项目分支，支持按关键词搜索并切换分支视图", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByTitle, getByPlaceholderText, findByRole, queryByText } = render(
      <GitTab session={session} />,
    );
    const trigger = await findByTitle("main");
    fireEvent.click(trigger);
    const input = getByPlaceholderText("搜索分支…");
    fireEvent.change(input, { target: { value: "origin" } });
    expect(queryByText("HEAD -> main")).toBeTruthy();
    fireEvent.click(await findByRole("option", { name: "origin/main" }));
    await waitFor(() => {
      expect(trigger.textContent).toContain("origin/main");
    });
  });

  it("DirPicker 支持目录关键词筛选与绝对路径直跳", async () => {
    const onSelect = vi.fn();
    const { findByPlaceholderText, findByText, queryByText } = render(
      <DirPicker initial={null} onChange={onSelect} />,
    );
    const input = await findByPlaceholderText("搜索");
    await findByText("Documents");
    expect(onSelect).toHaveBeenLastCalledWith(null);
    fireEvent.change(input, { target: { value: "doc" } });
    expect(await findByText("Documents")).toBeTruthy();
    expect(queryByText("code")).toBeNull();

    fireEvent.change(input, { target: { value: "/Users/me/Documents" } });
    fireEvent.click(await findByText("跳转"));
    await waitFor(() => {
      expect((input as HTMLInputElement).value).toBe("");
      expect(onSelect).toHaveBeenLastCalledWith("/Users/me/Documents");
    });
  });

  it("历史目录失效自动回退无项目可立即发送；弹窗禁止选中受保护目录且取消不破坏已选项目", async () => {
    const listing = vi
      .spyOn(hub, "listDirs")
      .mockRejectedValueOnce({ code: "path_not_found", detail: "目录已删除" });
    openNewChat({ dir: "/gone" });
    const view = render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    fireEvent.change(view.getByPlaceholderText(/发消息给/), { target: { value: "检查目录" } });
    const create = view.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    await waitFor(() => expect(listing).toHaveBeenCalledWith("/gone"));
    // 失效历史目录自动回退「无项目」，绝不锁死发送按钮。
    await waitFor(() => expect(create.disabled).toBe(false));
    expect(useMesh.getState().newChat?.noDir).toBe(true);
    expect(useMesh.getState().newChat?.dir).toBeNull();

    // 打开目录选择器选择合法子目录并确认生效。
    fireEvent.click(view.getByRole("button", { name: /^项目目录/ }));
    fireEvent.click(view.getByRole("menuitem", { name: "其他目录…" }));
    await view.findByText("Documents");
    expect(listing).toHaveBeenCalledWith(null);
    const confirmBtn = () =>
      view.getByRole("button", { name: /^使用「|^确定$/ }) as HTMLButtonElement;
    expect(confirmBtn().disabled).toBe(true);
    fireEvent.click(view.getByText("Documents"));
    await waitFor(() => expect(confirmBtn().disabled).toBe(false));
    fireEvent.click(confirmBtn());
    expect(useMesh.getState().newChat?.dir).toMatch(/Documents$/);
    expect(useMesh.getState().newChat?.noDir).toBe(false);
    expect(create.disabled).toBe(false);

    // 再次打开切到受保护目录：确认按钮禁用且取消后保留原已选目录。
    fireEvent.click(view.getByRole("button", { name: /^项目目录/ }));
    fireEvent.click(view.getByRole("menuitem", { name: "其他目录…" }));
    await view.findByTitle("上级");
    fireEvent.click(view.getByTitle("上级"));
    await view.findByText(/请进入子目录|内部数据目录|不可选/);
    expect(confirmBtn().disabled).toBe(true);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(useMesh.getState().newChat?.dir).toMatch(/Documents$/);

    // 主动点「无项目」仍可随时切换自由对话并保持可发。
    fireEvent.click(view.getByRole("button", { name: /^项目目录/ }));
    fireEvent.click(view.getByRole("menuitemcheckbox", { name: "无项目" }));
    expect(useMesh.getState().newChat?.noDir).toBe(true);
    expect(create.disabled).toBe(false);
  });

  it("新建会话不继承当前子会话的隔离工作目录", async () => {
    const current = useMesh.getState().sessions[0]!;
    const child = { ...current, id: "child", parent_id: current.id, cwd: "/private/worktree" };
    const parent = { ...current, parent_id: null, archived: false, cwd: "/Users/me/Documents" };
    useMesh.setState({ sessions: [child, parent], activeId: child.id });
    const listing = vi.spyOn(hub, "listDirs");
    openNewChat();
    const view = render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    fireEvent.change(view.getByPlaceholderText(/发消息给/), { target: { value: "检查目录" } });
    await waitFor(() => expect(listing).toHaveBeenCalledWith(parent.cwd));
    expect(listing).not.toHaveBeenCalledWith(child.cwd);
    await waitFor(() =>
      expect((view.getByRole("button", { name: "发送" }) as HTMLButtonElement).disabled).toBe(
        false,
      ),
    );
  });

  it("ChatSearchBar 的匹配函数支持消息、回复与工具内容多关键词匹配", () => {
    const entries: Entry[] = [
      { key: "u1", kind: "user", ts: 1, text: "帮我查一下 relay 加密握手", images: [] },
      testTurn({
        key: "t1",
        ts: 2,
        state: "done",
        finishedAt: 3,
        durationMs: 1,
        parts: [
          { id: "p1", kind: "text", text: "已核对 X25519 密钥交换与防重放校验" },
          {
            id: "c1",
            kind: "tool",
            name: "bash",
            input: "cargo test -p mesh-transport",
            output: "test result: ok",
            ok: true,
            startedAt: 2,
            durationMs: 1,
          },
        ],
      }),
    ];
    expect(findMatchingEntryKeys(entries, "relay 握手")).toEqual(["u1"]);
    expect(findMatchingEntryKeys(entries, "x25519 防重放")).toEqual(["t1"]);
    expect(findMatchingEntryKeys(entries, "mesh-transport ok")).toEqual(["t1"]);
    expect(findMatchingEntryKeys(entries, "不存在的词")).toEqual([]);
  });

  it("FilesTab 文件预览内搜索自动切源码并显示命中行计数", async () => {
    expect(findMatchingLineNumbers(["alpha", "Beta line", "gamma beta"], "beta")).toEqual([2, 3]);

    const session = useMesh.getState().sessions[0]!;
    const { findByText, getByTitle, getByPlaceholderText } = render(<FilesTab session={session} />);
    fireEvent.click(await findByText("README.md"));
    await findByText("多端同步的 AI Agent 协作桌面与移动工作台。");
    fireEvent.click(getByTitle("文件内搜索"));
    const input = getByPlaceholderText("在文件内查找…");
    fireEvent.change(input, { target: { value: "MeshAgent" } });
    await findByText(/^1 \/ \d+$/);
  });

  it("TasksTab 后台任务日志与 Hub 服务日志均支持按关键词筛选", async () => {
    const session = useMesh.getState().sessions[0]!;
    const procView = render(<TasksTab session={session} />);
    fireEvent.click(await procView.findByText("日志"));
    await procView.findByText(/CI passed/);
    const procFilter = procView.getByPlaceholderText("筛选日志…");
    fireEvent.change(procFilter, { target: { value: "CI passed" } });
    await procView.findByText(/匹配 1 \/ \d+ 行/);
    fireEvent.change(procFilter, { target: { value: "not-found-xyz" } });
    await procView.findByText("无匹配日志行");
    cleanup();

    const hubView = render(<HubServicePage />);
    fireEvent.click(hubView.getByRole("button", { name: "日志" }));
    await hubView.findByText(/MeshAgent Hub 已启动/);
    const hubFilter = hubView.getByPlaceholderText("筛选日志…");
    fireEvent.change(hubFilter, { target: { value: "INFO 已启动" } });
    await hubView.findByText(/匹配 1 \/ \d+ 行/);
  });

  it("ModelMenu 模型数达到 8 个时自动展示搜索框并过滤模型列表", () => {
    const session = useMesh.getState().sessions[0]!;
    const manyModels = Array.from({ length: 9 }, (_, i) =>
      makeModel(`model-${i + 1}`, i === 6 ? "Claude Opus 4.6" : `Model ${i + 1}`),
    );
    const prevProviders = useMesh.getState().providers;
    useMesh.setState({
      providers: prevProviders.map((p) =>
        p.kind === session.provider ? { ...p, models: manyModels } : p,
      ),
    });

    const { getByPlaceholderText, queryByText } = render(
      <ModelMenu session={session} busy={false} />,
    );
    const input = getByPlaceholderText("搜索模型…");
    fireEvent.change(input, { target: { value: "opus 4.6" } });
    expect(queryByText("Claude Opus 4.6")).toBeTruthy();
    expect(queryByText("Model 1")).toBeNull();
  });

  it("QuotaPopover 隐藏与厂商同名的重复标签并将重置倒计时独立展示避免挤换行", () => {
    const future = Date.now() + (6 * 24 + 23) * 3600_000 + 30_000;
    useMesh.setState({
      quotas: [
        {
          provider: "agy",
          logged_in: true,
          plan_label: "Antigravity",
          buckets: [
            {
              label: "Gemini · 7 天",
              remaining_percent: 100,
              resets_at: future,
            },
          ],
        },
      ],
    });
    const { getAllByText, getByText } = render(<QuotaPopover />);
    // 厂商标题与重复 plan_label 去重后只出现一次 "Antigravity"
    expect(getAllByText("Antigravity").length).toBe(1);
    expect(getByText("Gemini · 7 天")).toBeTruthy();
    expect(getByText("100%")).toBeTruthy();
    expect(getByText("6 天 23 小时")).toBeTruthy();
  });

  it("ToolCard 截断超长单行命令顶栏摘要与展开预览，防止省略号后溢出空白", () => {
    const hugeCmd = `DEMO_FLAG=1 uv run ${"A".repeat(40_000)}`;
    const { getByRole, getByText } = render(
      <ToolCard name="bash" input={hugeCmd} output="ok" ok={true} duration="1.4s" />,
    );
    const headBtn = getByRole("button");
    expect(headBtn.textContent).toContain("DEMO_FLAG=1 uv run");
    expect((headBtn.textContent ?? "").length).toBeLessThan(300);

    fireEvent.click(headBtn);
    expect(getByText(/展开全部 \(40019 字\)/)).toBeTruthy();
  });

  it("Android 原生分片保存桥与 downloadFile 能将文件写入系统下载并弹成功提示", async () => {
    const chunks: string[] = [];
    const finishSpy = vi.fn((_token: string) => "ok:report.md");
    const abortSpy = vi.fn();
    const listeners = new Set<(event: { data: unknown }) => void>();
    const w = window as unknown as {
      MeshAndroidBridge?: {
        postMessage: (raw: string) => void;
        addEventListener: (type: "message", fn: (event: { data: unknown }) => void) => void;
        removeEventListener: (type: "message", fn: (event: { data: unknown }) => void) => void;
      };
    };
    const reply = (id: number, value: unknown) => {
      const payload = JSON.stringify({ id, ok: true, value });
      for (const fn of listeners) fn({ data: payload });
    };
    w.MeshAndroidBridge = {
      addEventListener: (_type, fn) => listeners.add(fn),
      removeEventListener: (_type, fn) => listeners.delete(fn),
      postMessage: (raw: string) => {
        const msg = JSON.parse(raw) as {
          id: number;
          method: string;
          args: Record<string, string>;
        };
        if (msg.method === "beginSaveFile") {
          reply(msg.id, "ok:tok-1");
        } else if (msg.method === "writeSaveFileChunk") {
          const chunk = msg.args.base64Chunk ?? "";
          // 每片长度必须为 4 的倍数，保证原生 Base64.decode 不会截断出错
          expect(chunk.length % 4).toBe(0);
          chunks.push(chunk);
          reply(msg.id, "");
        } else if (msg.method === "finishSaveFile") {
          reply(msg.id, finishSpy(msg.args.token ?? ""));
        } else if (msg.method === "abortSaveFile") {
          abortSpy(msg.args.token);
        }
      },
    };
    try {
      // 超过 512KB 分片阈值以验证多分片写入
      const bigB64 = "QUJD".repeat(140_000);
      const saved = await saveAndroidFile({
        fileName: "report.md",
        mimeType: "text/markdown",
        chunks: (async function* () {
          yield bigB64.slice(0, 512 * 1024);
          yield bigB64.slice(512 * 1024);
        })(),
      });
      expect(saved).toBe("report.md");
      expect(chunks.length).toBeGreaterThan(1);
      expect(chunks.join("")).toBe(bigB64);
      expect(finishSpy).toHaveBeenCalledWith("tok-1");
      expect(abortSpy).not.toHaveBeenCalled();
    } finally {
      delete w.MeshAndroidBridge;
    }

    // 验证 bridge.saveFile 接通 downloadFile 后会弹出保存成功提示
    const saveFile = vi.fn(async () => "README.md");
    const customBridge = { ...createMockBridge(), saveFile };
    stopBoot?.();
    stopBoot = startConnection(customBridge);
    await downloadFile({ fileName: "README.md", mimeType: "text/markdown", base64: "IyBIaQ==" });
    expect(saveFile).toHaveBeenCalledTimes(1);
    expect(
      useMesh.getState().toasts.some((t) => t.text.includes("已保存到「下载」：README.md")),
    ).toBe(true);
  });

  it("Markdown 保留本地文件路径行号链接与 file:// 图片并拦截 javascript: 协议", async () => {
    const opened: string[] = [];
    const resolvedImages: string[] = [];
    const md = [
      "[Rust源码](src/main.rs:120)",
      "[Win路径](C:/proj/app.ts:12)",
      "[XSS](javascript:alert(1))",
      "![截图](file:///Users/me/pic.png)",
    ].join("\n\n");
    const { getByText } = render(
      <Markdown
        text={md}
        onOpenLink={(url) => opened.push(url)}
        onResolveImage={async (src) => {
          resolvedImages.push(src);
          return "data:image/png;base64,iVBORw0KGgo=";
        }}
      />,
    );
    fireEvent.click(getByText("Rust源码"));
    fireEvent.click(getByText("Win路径"));
    fireEvent.click(getByText("XSS"));
    expect(opened).toEqual(["src/main.rs:120", "C:/proj/app.ts:12"]);
    await waitFor(() => {
      expect(resolvedImages).toEqual(["file:///Users/me/pic.png"]);
    });
  });

  it("SearchableSelect 支持方向键选区，按 Esc 仅关闭自身不冒泡", () => {
    const onChange = vi.fn();
    const onParentEsc = vi.fn();
    const groups = [
      {
        options: [
          { value: "a", label: "选项 A" },
          { value: "b", label: "选项 B" },
        ],
      },
    ];
    const { getByRole, getByPlaceholderText, queryByRole } = render(
      <div
        onKeyDown={(e) => {
          if (e.key === "Escape") onParentEsc();
        }}
      >
        <SearchableSelect value="a" groups={groups} onChange={onChange} />
      </div>,
    );
    const trigger = getByRole("button");
    fireEvent.click(trigger);
    expect(queryByRole("listbox")).toBeTruthy();
    const input = getByPlaceholderText("搜索…");
    fireEvent.keyDown(input, { key: "Escape" });
    expect(queryByRole("listbox")).toBeNull();
    expect(onParentEsc).not.toHaveBeenCalled();

    fireEvent.click(trigger);
    const input2 = getByPlaceholderText("搜索…");
    fireEvent.keyDown(input2, { key: "ArrowDown" });
    fireEvent.keyDown(input2, { key: "Enter" });
    expect(onChange).toHaveBeenCalledWith("b");
  });

  it("Hub 服务日志筛选按 Esc 仅清空筛选不关闭弹窗", async () => {
    const { findByText, getByPlaceholderText, getByRole, queryByText } = render(<HubServicePage />);
    fireEvent.click(getByRole("button", { name: "日志" }));
    await findByText(/MeshAgent Hub 已启动/);
    const filterInput = getByPlaceholderText("筛选日志…");
    fireEvent.change(filterInput, { target: { value: "INFO" } });
    fireEvent.keyDown(filterInput, { key: "Escape" });
    expect((filterInput as HTMLInputElement).value).toBe("");
    // 弹窗仍保持打开
    expect(queryByText("Hub 服务日志")).toBeTruthy();
  });

  it("resolveImageMime 兼容 Android 空 MIME 图片并拦截 HEIC", () => {
    const emptyMimeJpg = new File(["abc"], "photo.JPG", { type: "" });
    expect(resolveImageMime(emptyMimeJpg)).toEqual({ kind: "ok", mime: "image/jpeg" });
    const heic = new File(["abc"], "IMG_001.heic", { type: "image/heic" });
    expect(resolveImageMime(heic)).toEqual({ kind: "unsupported" });
    const pdf = new File(["abc"], "doc.pdf", { type: "application/pdf" });
    expect(resolveImageMime(pdf)).toEqual({ kind: "ignore" });
  });
});

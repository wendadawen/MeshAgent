// 全局搜索与筛选交互测试：SearchableSelect、Git 分支搜索、目录筛选跳转、会话内搜索、文件内搜索、日志筛选与多模型搜索。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { SearchableSelect } from "../src/components/SearchableSelect";
import { ToolCard } from "../src/components/ToolCard";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { Entry, ModelInfo } from "../src/state/types";
import { findMatchingEntryKeys } from "../src/views/chat/ChatSearchBar";
import { QuotaPopover } from "../src/views/chat/QuotaPopover";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { DirPicker } from "../src/views/dialogs/DirPicker";
import { HubServicePage } from "../src/views/settings/HubPages";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { findMatchingLineNumbers } from "../src/views/workspace/FileSearchBar";
import { GitTab } from "../src/views/workspace/GitTab";
import { ProcessesTab } from "../src/views/workspace/ProcessesTab";

describe("搜索与筛选能力", () => {
  let stopBoot: (() => void) | null = null;

  beforeEach(async () => {
    useMesh.setState({ panels: {}, mode: "chat" });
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

  it("SearchableSelect 支持多关键词分组筛选、键盘回车选择与 searchThreshold", () => {
    const onChange = vi.fn();
    const groups = [
      { label: "范围", options: [{ value: "__all__", label: "全部分支" }] },
      {
        label: "本地分支",
        options: [
          { value: "main", label: "main", meta: "当前" },
          {
            value: "backup/nvfp4-before-regroup-20261112",
            label: "backup/nvfp4-before-regroup-20261112",
          },
          { value: "backup/perf-before-cutlass", label: "backup/perf-before-cutlass" },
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
    fireEvent.change(input, { target: { value: "backup regroup" } });
    expect(queryByText("backup/nvfp4-before-regroup-20261112")).toBeTruthy();
    expect(queryByText("backup/perf-before-cutlass")).toBeNull();
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onChange).toHaveBeenCalledWith("backup/nvfp4-before-regroup-20261112");

    // 选项数低于 searchThreshold 时不渲染搜索框
    cleanup();
    const shortRes = render(
      <SearchableSelect
        value="a"
        title="短列表"
        searchThreshold={8}
        searchPlaceholder="不会出现"
        groups={[
          {
            options: [
              { value: "a", label: "A" },
              { value: "b", label: "B" },
            ],
          },
        ]}
      />,
    );
    fireEvent.click(shortRes.getByTitle("短列表"));
    expect(shortRes.queryByPlaceholderText("不会出现")).toBeNull();
  });

  it("GitTab 支持按关键词搜索并切换分支视图", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByTitle, getByPlaceholderText, findByText, queryByText } = render(
      <GitTab session={session} />,
    );
    const trigger = await findByTitle("全部分支");
    fireEvent.click(trigger);
    const input = getByPlaceholderText("搜索分支（支持多关键词）…");
    fireEvent.change(input, { target: { value: "origin" } });
    expect(queryByText("HEAD -> main")).toBeTruthy();
    fireEvent.click(await findByText("origin/main"));
    await waitFor(() => {
      expect(trigger.textContent).toContain("origin/main");
    });
  });

  it("DirPicker 支持目录关键词筛选与绝对路径直跳", async () => {
    const onSelect = vi.fn();
    const { findByPlaceholderText, findByText, queryByText } = render(
      <DirPicker value="" onSelect={onSelect} />,
    );
    const input = await findByPlaceholderText("筛选子目录，或粘贴路径回车跳转…");
    await findByText("Documents");
    fireEvent.change(input, { target: { value: "doc" } });
    expect(await findByText("Documents")).toBeTruthy();
    expect(queryByText("code")).toBeNull();

    fireEvent.change(input, { target: { value: "/Users/me/Documents" } });
    fireEvent.click(await findByText("跳转"));
    await waitFor(() => {
      expect((input as HTMLInputElement).value).toBe("");
    });
  });

  it("ChatSearchBar 的匹配函数支持消息、回复与工具内容多关键词匹配", () => {
    const entries: Entry[] = [
      { key: "u1", kind: "user", text: "帮我查一下 relay 加密握手", images: [] },
      {
        key: "t1",
        kind: "turn",
        done: true,
        parts: [
          { id: "p1", kind: "text", text: "已核对 X25519 密钥交换与防重放校验" },
          {
            id: "p2",
            kind: "tool",
            callId: "c1",
            name: "bash",
            category: "shell",
            input: "cargo test -p mesh-transport",
            output: "test result: ok",
            done: true,
            ok: true,
          },
        ],
      },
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

  it("ProcessesTab 后台任务日志与 Hub 服务日志均支持按关键词筛选", async () => {
    const session = useMesh.getState().sessions[0]!;
    const procView = render(<ProcessesTab session={session} />);
    fireEvent.click(await procView.findByText("日志"));
    await procView.findByText(/CI passed/);
    const procFilter = procView.getByPlaceholderText("筛选日志…");
    fireEvent.change(procFilter, { target: { value: "CI passed" } });
    await procView.findByText(/匹配 1 \/ \d+ 行/);
    fireEvent.change(procFilter, { target: { value: "not-found-xyz" } });
    await procView.findByText("（无匹配日志行）");
    cleanup();

    const hubView = render(<HubServicePage />);
    fireEvent.click(await hubView.findByText("查看"));
    await hubView.findByText(/MeshAgent Hub 已启动/);
    const hubFilter = hubView.getByPlaceholderText("筛选日志（多关键词用空格分隔）…");
    fireEvent.change(hubFilter, { target: { value: "INFO 已启动" } });
    await hubView.findByText(/匹配 1 \/ \d+ 行/);
  });

  it("ModelMenu 模型数达到 8 个时自动展示搜索框并过滤模型列表", () => {
    const session = useMesh.getState().sessions[0]!;
    const makeModel = (id: string, label: string): ModelInfo => ({
      id,
      label,
      efforts: [],
      default_effort: null,
      supports_fast: false,
      supports_thinking: false,
      default_thinking: false,
      supports_image: true,
    });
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
              source: "official",
              window: null,
              label: "Gemini · 7 天",
              remaining_percent: 100,
              resets_at: future,
              turns: 0,
              input_tokens: 0,
              output_tokens: 0,
              cache_read_tokens: 0,
              cost_usd_micros: 0,
              has_token_usage: false,
              detail: null,
            },
          ],
          updated_at: Date.now(),
        },
      ],
    });
    const { getAllByText, getByText } = render(
      <QuotaPopover currentProvider="agy" currentModel="gemini-3" onClose={() => {}} />,
    );
    // 厂商标题与重复 plan_label 去重后只出现一次 "Antigravity"
    expect(getAllByText("Antigravity").length).toBe(1);
    expect(getByText("Gemini · 7 天")).toBeTruthy();
    expect(getByText("剩余 100%")).toBeTruthy();
    expect(getByText(/6 天 23 小时后重置/)).toBeTruthy();
  });

  it("ToolCard 截断超长单行命令顶栏摘要与展开预览，防止 WebKit ellipsis 溢出空白", () => {
    const hugeCmd = `TAIJI_NO_HOT_RELOAD=1 uv run ${"A".repeat(40_000)}`;
    const { getByRole, getByText } = render(
      <ToolCard name="bash" input={hugeCmd} output="ok" ok={true} duration="1.4s" />,
    );
    const headBtn = getByRole("button");
    expect(headBtn.textContent).toContain("TAIJI_NO_HOT_RELOAD=1 uv run");
    expect((headBtn.textContent ?? "").length).toBeLessThan(300);

    fireEvent.click(headBtn);
    expect(getByText(/展开完整命令（共 40029 字）/)).toBeTruthy();
  });
});

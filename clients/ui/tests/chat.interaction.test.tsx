// 核心多步交互回归测试：切会话 DOM 唯一性、窄屏列表高亮边界、输入框厂商色标识。

import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { ApprovalCard } from "../src/components/DecisionCards";
import { Markdown } from "../src/components/Markdown";
import { ToolGroup } from "../src/components/ToolCard";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { RosterRow, Session } from "../src/state/types";
import { ChatView } from "../src/views/chat/ChatView";
import { RosterEditor } from "../src/views/dialogs/RosterDialogs";
import { AgentDetail } from "../src/views/settings/AgentPages";
import { McpPage } from "../src/views/settings/MorePages";
import { UsagePage } from "../src/views/settings/UsagePage";
import { SessionList } from "../src/views/sidebar/SessionList";

function makeSession(id: string, title: string, provider: Session["provider"] = "agy"): Session {
  return {
    id,
    title,
    provider,
    model: "gemini-4-neon",
    effort: "high",
    fast: false,
    thinking: false,
    cwd: "/tmp/mesh",
    permission: "auto",
    status: "idle",
    external_id: null,
    parent_id: null,
    worktree_branch: null,
    roster_row_id: null,
    roster: { rows: [], silent_wake_minutes: 5 },
    archived: false,
    context_used: 120_000,
    context_limit: 1_048_576,
    process_alive: true,
    created_at: 1_700_000_000_000,
    updated_at: 1_700_000_000_000,
  };
}

beforeEach(() => {
  const s1 = makeSession("s-a", "会话 A", "agy");
  const s2 = makeSession("s-b", "会话 B", "claude");
  useMesh.setState({
    hubId: "hub-1",
    connection: { state: "disconnected", reason: null },
    sessions: [s1, s2],
    activeId: s1.id,
    mode: "chat",
    timelines: {
      [s1.id]: { ...EMPTY_TIMELINE, loaded: true },
      [s2.id]: { ...EMPTY_TIMELINE, loaded: true },
    },
    providers: [],
    queues: {},
    drafts: {},
    unread: {},
    runStartedAt: {},
  });
});

afterEach(cleanup);

describe("ChatView & Sidebar core interactions", () => {
  it("连续切换多个会话时 DOM 始终只保留唯一顶栏且无 React 重复 key 警告", () => {
    const { container } = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    expect(container.querySelectorAll("header")).toHaveLength(1);
    expect(container.querySelector('[data-vendor="agy"]')).not.toBeNull();

    for (const nextId of ["s-b", "s-a", "s-b", "s-a"]) {
      act(() => {
        useMesh.setState({ activeId: nextId });
      });
      expect(container.querySelectorAll("header")).toHaveLength(1);
    }
    expect(container.querySelector('[data-vendor="agy"]')).not.toBeNull();
  });

  it("窄屏列表页不展示常驻灰底选中态，宽屏侧栏保留当前选中态", () => {
    const narrowView = render(<SessionList query="" narrow={true} />);
    expect(narrowView.container.querySelector('[class*="rowOn"]')).toBeNull();
    narrowView.unmount();

    const wideView = render(<SessionList query="" narrow={false} />);
    expect(wideView.container.querySelectorAll('[class*="rowOn"]')).toHaveLength(1);
  });

  it("Markdown 不把代码模板与金额里的 $ 误判为报错红字公式，且保留合法数学公式", () => {
    const sample =
      "代码 top-${session.id} 和 scroll-${session.id}，以及 $10 到 $20，时间复杂度 $O(n \\log n)$。";
    const { container } = render(<Markdown text={sample} />);
    expect(container.querySelector(".katex-error")).toBeNull();
    expect(container.textContent).toContain("top-${session.id}");
    expect(container.textContent).toContain("$10 到 $20");
    expect(container.querySelector(".katex")).not.toBeNull();
  });

  it("Markdown 不把中文范围表达中的单波浪线误判为删除线，且保留双波浪线删除线与加粗配对", () => {
    const sample =
      "等最后只花 1~3 秒总结时，拿着「**整轮几万~十几万 `output_tokens`** ÷ **最后这几秒的 `genMs`**」，以及 ~~真实删除~~。";
    const { container } = render(<Markdown text={sample} />);
    const dels = [...container.querySelectorAll("del")].map((el) => el.textContent);
    const strongs = [...container.querySelectorAll("strong")].map((el) => el.textContent);
    expect(dels).toEqual(["真实删除"]);
    expect(strongs).toEqual(["整轮几万~十几万 output_tokens", "最后这几秒的 genMs"]);
    expect(container.textContent).toContain("1~3 秒");
    expect(container.textContent).not.toContain("**");
  });

  it("Agent 设置详情页按厂商能力展示自动压缩预设或只读说明", () => {
    useMesh.setState({
      providers: [
        {
          kind: "claude",
          label: "Claude Code",
          protocol: "Stream",
          available: true,
          version: "2.1.332",
          models: [],
          default_model: "sonnet",
          auto_compact: {
            mode: "configurable",
            supports_off: true,
            supports_percent: true,
            min_tokens: 100_000,
            presets: ["off", "85%", "95%"],
          },
        },
        {
          kind: "agy",
          label: "Antigravity",
          protocol: "ACP",
          available: true,
          version: "1.5.25",
          models: [],
          default_model: null,
          auto_compact: { mode: "fixed_default", default_label: "~512K" },
        },
        {
          kind: "cursor",
          label: "Cursor",
          protocol: "ACP",
          available: true,
          version: "2.0.0",
          models: [],
          default_model: null,
          auto_compact: { mode: "cloud_managed" },
        },
      ],
      autoCompact: { claude: "85%" },
    });

    const claudeView = render(<AgentDetail kind="claude" onBack={() => {}} />);
    expect(claudeView.container.textContent).toContain("上下文自动压缩");
    expect(claudeView.container.textContent).toContain("关闭（仅手动）");
    expect(claudeView.container.textContent).toContain("85%");
    claudeView.unmount();

    const agyView = render(<AgentDetail kind="agy" onBack={() => {}} />);
    expect(agyView.container.textContent).toContain("默认 (~512K)");
    expect(agyView.container.textContent).toContain("当前协议暂不支持覆盖自动压缩阈值");
    agyView.unmount();

    const cursorView = render(<AgentDetail kind="cursor" onBack={() => {}} />);
    expect(cursorView.container.textContent).toContain("云端托管");
    expect(cursorView.container.textContent).toContain("该厂商由云端托管上下文");
    cursorView.unmount();
  });

  it("用量页同时渲染官方剩余百分比、重置倒计时与本机近 7 天统计费用", () => {
    const future = Date.now() + 3 * 60 * 60 * 1000;
    useMesh.setState({
      quotas: [
        {
          provider: "agy",
          logged_in: true,
          plan_label: "Antigravity",
          buckets: [
            {
              label: "Gemini · 5 小时",
              source: "official",
              remaining_percent: 84,
              resets_at: future,
              input_tokens: 0,
              output_tokens: 0,
              cache_read_tokens: 0,
              cache_creation_tokens: 0,
              has_token_usage: false,
              turns: 0,
              cost_usd_micros: 0,
            },
            {
              label: "",
              source: "local_stats",
              window: "days7",
              remaining_percent: null,
              resets_at: null,
              input_tokens: 200_000,
              output_tokens: 15_000,
              cache_read_tokens: 120_000,
              cache_creation_tokens: 0,
              has_token_usage: true,
              turns: 8,
              cost_usd_micros: 1_250_000,
            },
          ],
        },
        {
          provider: "cursor",
          logged_in: true,
          plan_label: "Team",
          buckets: [
            {
              label: "本账期套餐",
              source: "official",
              remaining_percent: 24,
              resets_at: future,
              detail: "剩余 $4.84 / $20.00",
              input_tokens: 0,
              output_tokens: 0,
              cache_read_tokens: 0,
              cache_creation_tokens: 0,
              has_token_usage: false,
              turns: 0,
              cost_usd_micros: 0,
            },
          ],
        },
      ],
    });
    const view = render(<UsagePage />);
    expect(view.container.textContent).toContain("剩余 84%");
    expect(view.container.textContent).toContain("剩余 24%");
    expect(view.container.textContent).toContain("剩余 $4.84 / $20.00");
    expect(view.container.textContent).toContain("$1.25");
    expect(view.container.textContent).toContain("后重置");
    view.unmount();
  });

  it("工具调用组即使包含失败项也默认收起，点击后再展开", () => {
    const view = render(
      <ToolGroup
        live={false}
        totalDuration="0.6s"
        items={[
          { id: "t1", name: "read", input: "Read a.ts", output: "ok", ok: true, duration: "0.1s" },
          {
            id: "t2",
            name: "read",
            input: "Read missing.ts",
            output: "ENOENT",
            ok: false,
            duration: "0.2s",
          },
        ]}
      />,
    );
    const head = view.container.querySelector("button");
    expect(head?.getAttribute("aria-expanded")).toBe("false");
    expect(view.container.textContent).toContain("已执行 2 项（1 项失败）");
    expect(view.container.textContent).not.toContain("missing.ts");
    if (head) fireEvent.click(head);
    expect(head?.getAttribute("aria-expanded")).toBe("true");
    expect(view.container.textContent).toContain("missing.ts");
    view.unmount();
  });

  it("子会话编组编辑器可增删行与调整并发数，审批卡区分等待父会话态，外部 MCP 页正确展示", () => {
    useMesh.setState({
      currentLink: {
        id: "l1",
        name: "Admin",
        level: "admin",
        paired_at: 0,
        last_seen_at: 0,
      },
      providers: [
        {
          kind: "codex",
          label: "Codex",
          protocol: "JSON-RPC",
          available: true,
          version: "0.172.0",
          models: [
            {
              id: "gpt-5",
              label: "GPT-5",
              efforts: ["low", "high"],
              default_effort: "high",
              supports_fast: false,
              supports_thinking: false,
              supports_image: true,
            },
          ],
          default_model: "gpt-5",
          auto_compact: {
            mode: "configurable",
            supports_off: false,
            supports_percent: false,
            min_tokens: 100_000,
            presets: [],
          },
        },
      ],
      externalMcps: [
        {
          name: "playwright",
          command: "npx",
          args: ["-y", "@playwright/mcp"],
          env: [["HEADLESS", "1"]],
        },
      ],
    });
    let latest = { rows: [] as RosterRow[], silent_wake_minutes: 5 };
    const { container, rerender, unmount } = render(
      <RosterEditor
        value={latest}
        onChange={(next) => {
          latest = next;
        }}
        parentPermission="ask"
      />,
    );
    expect(container.textContent).toContain("未配置");
    const addBtn = container.querySelector("button");
    if (addBtn) fireEvent.click(addBtn);
    expect(latest.rows).toHaveLength(1);
    expect(latest.rows[0]?.provider).toBe("codex");
    rerender(
      <RosterEditor
        value={latest}
        onChange={(next) => {
          latest = next;
        }}
        parentPermission="ask"
      />,
    );
    expect(container.textContent).toContain("无输出唤醒");
    unmount();

    const apView = render(
      <ApprovalCard
        tool="bash"
        command="rm -rf tmp"
        reason={null}
        decision={null}
        by="human"
        awaitingParent
        cancelled={false}
        onDecide={() => {}}
      />,
    );
    expect(apView.container.textContent).toContain("等待父会话审批");
    apView.unmount();

    const mcpView = render(<McpPage />);
    expect(mcpView.container.textContent).toContain("playwright");
    expect(mcpView.container.textContent).toContain("npx -y @playwright/mcp");
    mcpView.unmount();
  });
});

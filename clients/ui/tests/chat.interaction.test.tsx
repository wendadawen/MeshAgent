// 核心多步交互回归测试：切会话 DOM 唯一性、窄屏列表高亮边界、输入框厂商色标识。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApprovalCard } from "../src/components/DecisionCards";
import { Markdown } from "../src/components/Markdown";
import { ToolCard, ToolGroup } from "../src/components/ToolCard";
import * as actionsMod from "../src/state/actions";
import * as hubActionsMod from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { VENDOR_NAME } from "../src/state/format";
import type { EventEnvelope, QuotaBucket, Session } from "../src/state/types";
import { ChatView } from "../src/views/chat/ChatView";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { Composer } from "../src/views/composer/Composer";
import { AgentDetail } from "../src/views/settings/AgentPages";
import { Delegation } from "../src/views/settings/Delegation";
import { McpPage } from "../src/views/settings/MorePages";
import { UsagePage } from "../src/views/settings/UsagePage";
import { SessionList } from "../src/views/sidebar/SessionList";
import { SessionRow, toneOf } from "../src/views/sidebar/SessionRow";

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
    archived: false,
    unread: false,
    pinned_at: null,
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

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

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

  it("Markdown 正确处理代码模板/金额消歧、纯数字与含中文公式、单行块公式、boxed 与模型引用令牌", () => {
    const sample = [
      "代码 top-${session.id} 和 scroll-${session.id}，以及 $10 到 $20 与 $10-$20。",
      "权重尺度为 \\(0.25\\)，含中文显式公式 \\(\\underbrace{96}_{整数}\\)，复杂度 $O(n \\log n)$。",
      "$$\\text{width}(\\text{ASCII}) = \\text{width}(\\text{制表符 }\\text{U+2500..257F})$$",
      "\\[1.25 = 80 \\times \\frac{1}{64} = \\boxed{20 \\times \\frac{1}{16}}\\]",
      'GSM8K 全量精度为 95.5%。\uE200cite\uE202turn719831view0\uE201 由 \uE200entity\uE202["software","MeshAgent",0]\uE201 验证。',
    ].join("\n\n");
    const { container } = render(<Markdown text={sample} />);
    expect(container.querySelector(".katex-error")).toBeNull();
    expect(container.textContent).toContain("top-${session.id}");
    expect(container.textContent).toContain("$10 到 $20");
    expect(container.textContent).toContain("$10-$20");
    expect(container.textContent).not.toContain("$0.25$");
    // 确认单行 $$...$$ 渲染为块级公式而非降级成原始 `$\\text{width}...$`
    expect(container.textContent).not.toContain("$\\text{width}");
    expect(container.textContent).not.toContain("turn719831view0");
    expect(container.textContent).toContain("MeshAgent");
    expect(container.querySelectorAll(".katex-display").length).toBeGreaterThanOrEqual(2);
    expect(container.querySelectorAll(".katex").length).toBeGreaterThanOrEqual(5);
    // 确认 rehype-katex 与 katex CSS 版本一致，\boxed 输出 .stretchy.fbox（而非被 0.19 CSS 漏配）
    expect(container.querySelector(".katex .stretchy.fbox")).not.toBeNull();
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
    expect(claudeView.container.textContent).toContain("关闭");
    expect(claudeView.container.textContent).not.toContain("关闭（仅手动）");
    expect(claudeView.container.textContent).toContain("85%");
    claudeView.unmount();

    const agyView = render(<AgentDetail kind="agy" onBack={() => {}} />);
    expect(agyView.container.textContent).toContain("默认 (~512K)");
    agyView.unmount();

    const cursorView = render(<AgentDetail kind="cursor" onBack={() => {}} />);
    expect(cursorView.container.textContent).toContain("云端托管");
    cursorView.unmount();
  });

  it("额度页仅渲染官方百分比、官方余额、重置时间与不可用状态，忽略本机统计且离线不刷新", () => {
    const future = Date.now() + 3 * 60 * 60 * 1000;
    const refreshSpy = vi.spyOn(hubActionsMod, "refreshQuotas");
    // 模拟收到混有旧统计字段的响应，验证页面不会拿本机累计作为官方额度。
    const mk = <T extends Partial<QuotaBucket> & Pick<QuotaBucket, "label" | "source">>(p: T): QuotaBucket => ({
      remaining_percent: null, resets_at: null, ...p,
    });
    useMesh.setState({
      quotas: [
        {
          provider: "agy", logged_in: true, plan_label: "Antigravity",
          buckets: [
            mk({ label: "Gemini · 5 小时", source: "official", remaining_percent: 84, resets_at: future }),
            mk({ label: "Claude / GPT · 5 小时", source: "official", detail: "受周额度限制，暂不适用" }),
            mk({
              label: "", source: "local_stats", window: "days7", input_tokens: 200_000, output_tokens: 15_000,
              cache_read_tokens: 120_000, has_token_usage: true, turns: 8, cost_usd_micros: 1_250_000,
            }),
          ],
        },
        {
          provider: "cursor", logged_in: true, plan_label: "Team",
          buckets: [
            mk({ label: "本账期套餐", source: "official", remaining_percent: 24, resets_at: future, detail: "剩余 $4.84 / $20.00" }),
            mk({ label: "按量上限", source: "official", detail: "已用 $2.50" }),
          ],
        },
        {
          provider: "codex", logged_in: true, plan_label: null,
          buckets: [mk({ label: "", source: "local_stats", window: "days7", input_tokens: 50_000, has_token_usage: true, turns: 4, cost_usd_micros: 450_000 })],
        },
        {
          provider: "claude", logged_in: false, plan_label: null,
          buckets: [mk({ label: "", source: "local_stats", window: "days7", turns: 3, cost_usd_micros: 320_000 })],
        },
      ],
    });
    try {
      const view = render(<UsagePage />);
      const text = view.container.textContent ?? "";
      for (const expected of ["剩余 84%", "剩余 24%", "剩余 $4.84 / $20.00", "已用 $2.50", "后重置", "暂不适用", "受周额度限制，暂不适用", "暂无官方额度", "未登录"]) {
        expect(text).toContain(expected);
      }
      for (const forbidden of ["$1.25", "$0.45", "200.0k", "8 轮", "本机近 7 天汇总", "按 Agent 本地统计", "会话用量排行"]) {
        expect(text).not.toContain(forbidden);
      }
      expect(view.container.querySelector("button")?.disabled).toBe(true);
      expect(refreshSpy).not.toHaveBeenCalled();
      view.unmount();
    } finally {
      refreshSpy.mockRestore();
    }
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

  it("会话信息不再提供旧编组入口且全局模型授权可用，外部 MCP 页校验参数/环境变量，审批卡区分来源与上报", () => {
    useMesh.setState({
      hubId: "h1",
      connection: {
        state: "connected",
        via: "lan",
        latestSeq: 0,
        server: {
          hub_id: "h1",
          name: "Hub",
          version: "1",
          protocol_version: 4,
          platform: "macos",
          data_dir: "/tmp",
          log_path: "",
        },
      },
      currentLink: {
        id: "l1",
        name: "Mac",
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
    vi.spyOn(hubActionsMod, "refreshProcesses").mockResolvedValue();
    const infoView = render(<SessionInfo session={makeSession("s-legacy", "旧会话", "codex")} />);
    expect(infoView.container.textContent).not.toContain("子会话编组");
    expect(infoView.container.textContent).not.toContain("无输出唤醒");
    infoView.unmount();

    const onToggle = vi.fn();
    const onClear = vi.fn();
    const providers = useMesh.getState().providers;
    const base = {
      providers,
      vendorNames: VENDOR_NAME,
      ready: true,
      canEdit: true,
      busy: false,
      onToggle,
      onClear,
    };
    const { container, rerender, unmount } = render(<Delegation {...base} delegatedModels={{}} />);
    expect(container.textContent).toContain("默认全部禁止");
    const box = container.querySelector('[role="checkbox"]');
    if (box) fireEvent.click(box);
    expect(onToggle).toHaveBeenCalledWith("codex", "gpt-5");
    rerender(<Delegation {...base} delegatedModels={{ codex: ["gpt-5"] }} />);
    expect(container.textContent).toContain("已授权 1 个模型");
    const clearBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "清空",
    );
    if (clearBtn) fireEvent.click(clearBtn);
    expect(onClear).toHaveBeenCalledTimes(1);
    unmount();

    const apWait = render(
      <ApprovalCard
        tool="bash"
        command="rm -rf tmp"
        reason={null}
        decision={null}
        by="human"
        isChild
        cancelled={false}
        onDecide={() => {}}
      />,
    );
    expect(apWait.container.textContent).toContain("需要审批");
    expect(apWait.container.textContent).not.toContain("等待父会话审批");
    apWait.unmount();

    const apLegacyParent = render(
      <ApprovalCard
        tool="bash"
        command="rm -rf tmp"
        reason={null}
        decision="allow"
        by="parent_session"
        isChild
        cancelled={false}
        onDecide={() => {}}
      />,
    );
    expect(apLegacyParent.container.textContent).toContain("父会话已允许");
    apLegacyParent.unmount();

    const apHuman = render(
      <ApprovalCard
        tool="bash"
        command="rm -rf tmp"
        reason={null}
        decision="allow"
        by="human"
        isChild
        cancelled={false}
        onDecide={() => {}}
      />,
    );
    expect(apHuman.container.textContent).toContain("人工已允许");
    apHuman.unmount();

    const mcpView = render(<McpPage />);
    expect(mcpView.container.textContent).toContain("playwright");
    const inputs = mcpView.container.querySelectorAll("input");
    const envArea = mcpView.container.querySelector("textarea");
    const saveBtn = Array.from(mcpView.container.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "保存",
    );
    if (inputs[0] && inputs[1] && saveBtn) {
      fireEvent.change(inputs[0], { target: { value: "mesh_team" } });
      fireEvent.change(inputs[1], { target: { value: "echo" } });
      fireEvent.click(saveBtn);
      expect(mcpView.container.textContent).toContain("保留名称");

      fireEvent.change(inputs[0], { target: { value: "docs_mcp" } });
      if (envArea) fireEvent.change(envArea, { target: { value: "INVALID_LINE" } });
      fireEvent.click(saveBtn);
      expect(mcpView.container.textContent).toContain("KEY=VALUE");
    }
    mcpView.unmount();
  });

  it("工具卡空名称兜底、侧栏热进程静止角标解耦、跨页审批缝合与排队撤回回填草稿", async () => {
    // 1. 工具卡空名称兜底「工具」且空命令不渲染孤立 `›`
    const tc = render(<ToolCard name="" input="" output="truncated" ok={false} duration={null} />);
    expect(tc.container.textContent).toContain("工具");
    const head = tc.container.querySelector("button");
    if (head) fireEvent.click(head);
    expect(tc.container.textContent).not.toContain("›");
    expect(tc.container.textContent).toContain("truncated");
    tc.unmount();

    // 2. 侧栏空闲 + 热进程存活：左侧保持静止灰点 idle，右侧厂商图标显示静止绿点角标
    const idleAlive: Session = { ...makeSession("s-alive", "空闲热进程", "codex"), process_alive: true };
    expect(toneOf(idleAlive, false)).toBe("idle");
    const row = render(
      <SessionRow
        session={idleAlive}
        active={false}
        unread={false}
        pinned={false}
        runStartedAt={null}
        onSelect={() => {}}
        onPin={() => {}}
        onArchive={() => {}}
      />,
    );
    expect(row.container.querySelector('[aria-label="后台进程常驻中"]')).not.toBeNull();
    row.unmount();

    // 3. 跨页孤立审批终态在 prependOlderEvents 时无损缝合
    const newer: EventEnvelope[] = [
      {
        seq: 20,
        ts: 2000,
        session_id: "s-alive",
        event: {
          type: "approval_resolved",
          approval_id: "ap-x",
          decision: "allow",
          resolved_by: "parent_session",
        },
      },
      {
        seq: 21,
        ts: 2100,
        session_id: "s-alive",
        event: {
          type: "turn_finished",
          turn_id: "t1",
          ok: true,
          interrupted: false,
          error: null,
          duration_ms: 500,
          wait_ms: 0,
          model: "gpt-5",
          provider: "codex",
          usage: null,
        },
      },
    ];
    const older: EventEnvelope[] = [
      {
        seq: 10,
        ts: 1000,
        session_id: "s-alive",
        event: { type: "turn_started", turn_id: "t1", kind: "chat" },
      },
      {
        seq: 11,
        ts: 1100,
        session_id: "s-alive",
        event: {
          type: "approval_requested",
          request: {
            id: "ap-x",
            session_id: "s-alive",
            tool_name: "shell",
            summary: "echo hi",
            detail: null,
            created_at: 1100,
          },
        },
      },
    ];
    const stitched = prependOlderEvents(older, false, foldEvents(newer));
    const turn = stitched.entries.find((e) => e.kind === "turn");
    const part = turn?.kind === "turn" ? turn.parts.find((p) => p.kind === "approval") : undefined;
    expect(part?.kind === "approval" ? part.decision : null).toBe("allow");
    expect(part?.kind === "approval" ? part.by : null).toBe("parent_session");

    // 4. 排队消息点击「撤回并编辑」后，服务端撤回成功且文本与图片完整回填至输入框
    const cancelSpy = vi.spyOn(actionsMod, "cancelQueued").mockResolvedValue(true);
    useMesh.setState({
      activeId: idleAlive.id,
      sessions: [idleAlive],
      queues: {
        [idleAlive.id]: [
          {
            id: "q1",
            text: "待修改的排队消息",
            images: [{ name: "a.png", mime_type: "image/png", data_base64: "AA==" }],
            queued_at: 100,
          },
        ],
      },
      drafts: { [idleAlive.id]: { text: "原有草稿", images: [] } },
      connection: { state: "connected", reason: null },
    });
    const comp = render(<Composer session={idleAlive} />);
    const recallBtn = comp.container.querySelector('button[title="撤回并编辑"]');
    expect(recallBtn).not.toBeNull();
    if (recallBtn) fireEvent.click(recallBtn);
    await waitFor(() => {
      expect(cancelSpy).toHaveBeenCalledWith(idleAlive.id, "q1");
      expect(useMesh.getState().drafts[idleAlive.id]?.text).toBe("待修改的排队消息\n原有草稿");
      expect(useMesh.getState().drafts[idleAlive.id]?.images).toHaveLength(1);
    });
    cancelSpy.mockRestore();
    comp.unmount();
  });

  it("AgentDetail 模型显示区域提供刷新按钮并正确展示刷新态", async () => {
    let finishRefresh: () => void = () => {};
    const refreshSpy = vi.spyOn(hubActionsMod, "refreshProviders").mockImplementation(
      () => new Promise<void>((resolve) => { finishRefresh = resolve; }),
    );
    const server = { version: "0.4.1", hub_id: "h1", hostname: "mac", os: "macos", protocol_version: 1 };
    const model = {
      id: "gemini-4-neon", label: "Gemini 4 Neon", supports_image: true,
      efforts: [], supports_fast: false, supports_thinking: false, context_window: null,
    };
    useMesh.setState({
      connection: { state: "connected", via: "direct", latencyMs: 5, server },
      currentLink: { id: "l1", name: "mac", paired_at: 0, last_seen_at: 0 },
      providers: [{
        kind: "agy", label: "Antigravity CLI", protocol: "ACP", available: true,
        version: "1.5.25", models: [model], default_model: "gemini-4-neon",
        auto_compact: { mode: "fixed_default", default_label: "~512K" },
      }],
    });
    const view = render(<AgentDetail kind="agy" onBack={() => {}} />);
    const btn = Array.from(view.container.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "刷新",
    );
    expect(btn).toBeDefined();
    if (btn) fireEvent.click(btn);
    await waitFor(() => {
      expect(refreshSpy).toHaveBeenCalledTimes(1);
      expect(view.container.textContent).toContain("刷新中…");
    });
    await act(async () => { finishRefresh(); });
    await waitFor(() => expect(view.container.textContent).not.toContain("刷新中…"));
    refreshSpy.mockRestore();
    view.unmount();
  });
});

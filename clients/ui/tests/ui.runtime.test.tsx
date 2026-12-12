// 前端核心视图与状态机运行时测试：用 React 19 + jsdom 真实挂载组件，杜绝白屏死循环、跨端文案错位与富文本回归。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  BridgeCapabilities,
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubEntry,
} from "../src/bridge/interface";
import { ErrorBoundary } from "../src/components/ErrorBoundary";
import { Markdown } from "../src/components/Markdown";
import { Popover } from "../src/components/overlays";
import type { Command, LinkInfo, ProviderInfo, Reply } from "../src/protocol";
import { pairHub, startConnection } from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { NewChat } from "../src/views/chat/NewChat";
import { AgentDetail } from "../src/views/settings/AgentPages";
import { LinksPage } from "../src/views/settings/HubPages";
import { GeneralPage } from "../src/views/settings/LinkPages";
import { ProcessCard } from "../src/views/settings/ProcessCard";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { TurnView } from "../src/views/chat/TurnView";

const SAMPLE_HUB: HubEntry = {
  hubId: "hub-1",
  name: "主力 Mac",
  lanUrls: ["ws://192.168.1.2:4132/ws"],
  relayUrl: null,
  networkMode: "auto",
};

const SAMPLE_PROVIDERS: ProviderInfo[] = [
  {
    kind: "cursor",
    label: "Cursor",
    protocol: "ACP",
    available: true,
    version: "1.0.0",
    default_model: "claude-4",
    auto_compact: { mode: "cloud_managed" },
    models: [
      {
        id: "claude-4",
        label: "Claude 4",
        efforts: ["high"],
        default_effort: "high",
        supports_fast: false,
        supports_thinking: true,
        default_thinking: false,
        supports_image: true,
        context_tiers: [],
        default_context_tier: null,
      },
    ],
  },
];

const SAMPLE_LINKS: LinkInfo[] = [
  {
    id: "link-self",
    name: "Android 手机",
    level: "admin",
    paired_at: 1000,
    last_seen_at: 2000,
  },
  {
    id: "link-mac",
    name: "MacBook Pro",
    level: "admin",
    paired_at: 1000,
    last_seen_at: 2000,
  },
];

function makeFakeBridge(
  capsOverride: Partial<BridgeCapabilities> = {},
  onInvoke?: (command: Command) => Reply,
) {
  const listeners = new Set<(event: BridgeEvent) => void>();
  let state: HubConnectionState = {
    state: "connected",
    server: { node_id: "hub-1", name: "主力 Mac", version: "0.3.5", platform: "macos" },
    latestSeq: 1,
    latencyMs: 5,
    via: "lan",
  };
  const connect = vi.fn(async () => {
    state = {
      state: "connected",
      server: {
        node_id: "hub-1",
        name: "主力 Mac",
        version: "0.3.5",
        platform: "macos",
        data_dir: "/Users/me/.meshagent",
        log_path: "/Users/me/.meshagent/server.log",
      },
      latestSeq: 2,
      latencyMs: 4,
      via: "lan",
    };
    listeners.forEach((fn) => fn({ kind: "state_changed", hubId: "hub-1", connection: state }));
  });
  const invoke = vi.fn(async (_hubId: string, command: Command): Promise<Reply> => {
    if (onInvoke) return onInvoke(command);
    switch (command.type) {
      case "list_sessions":
        return { type: "sessions", sessions: [] };
      case "list_providers":
        return { type: "providers", providers: SAMPLE_PROVIDERS };
      case "get_hub_settings":
        return {
          type: "hub_settings",
          name: "主力 Mac",
          idle_minutes: 15,
          enabled_models: {},
          delegated_models: {},
          relay_url: null,
          auto_compact: {},
        };
      case "list_links":
        return { type: "links", links: SAMPLE_LINKS };
      case "current_link":
        return { type: "link", ...SAMPLE_LINKS[0]! };
      case "list_processes":
        return { type: "processes", processes: [] };
      case "probe_account_quotas":
        return { type: "quotas", quotas: [] };
      case "list_dirs":
        return { type: "dirs", current: "/tmp", parent: "/", entries: [] };
      default:
        return { type: "ok" };
    }
  });
  const bridge: ClientBridge = {
    capabilities: {
      platform: "macos",
      canStartLocalHub: true,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
      ...capsOverride,
    },
    listHubs: async () => [SAMPLE_HUB],
    pairHub: async () => SAMPLE_HUB,
    removeHub: async () => undefined,
    updateHubNetwork: async () => SAMPLE_HUB,
    connect,
    disconnect: async () => undefined,
    getHubState: async () => state,
    invoke,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    onBackRequest: () => () => undefined,
    onHostResume: () => () => undefined,
    localHubStatus: async () => ({ supported: false, running: false, pairingCode: null }),
    startLocalHub: async () => undefined,
    notify: async () => undefined,
    syncNotifyPrefs: async () => undefined,
    isIgnoringBatteryOptimizations: async () => true,
    requestIgnoreBatteryOptimizations: async () => undefined,
    requestCamera: async () => true,
    openExternal: async () => undefined,
    getUpdateState: async () => ({ status: "idle", current: "0.3.5" }),
    checkUpdate: async () => ({ status: "up_to_date", current: "0.3.5" }),
    installUpdate: async () => undefined,
    getUpdateConfig: async () => ({
      mode: "auto",
      customUrl: "",
      autoCheck: true,
      builtinMirrors: [],
    }),
    setUpdateConfig: async (input) => ({ ...input, builtinMirrors: [] }),
  };
  const emit = (event: BridgeEvent) => listeners.forEach((fn) => fn(event));
  return { bridge, connect, invoke, emit };
}

beforeEach(() => {
  Object.defineProperty(window, "matchMedia", {
    writable: true,
    value: vi.fn().mockImplementation((query: string) => ({
      matches: false,
      media: query,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })),
  });
  useMesh.setState({
    hubs: [SAMPLE_HUB],
    hubId: "hub-1",
    hubName: "主力 Mac",
    connection: {
      state: "connected",
      server: {
        node_id: "hub-1",
        name: "主力 Mac",
        version: "0.3.5",
        platform: "macos",
        data_dir: "/Users/me/.meshagent",
        log_path: "/Users/me/.meshagent/server.log",
      },
      latestSeq: 1,
      latencyMs: 5,
      via: "lan",
    },
    currentLink: SAMPLE_LINKS[0] ?? null,
    links: SAMPLE_LINKS,
    providers: SAMPLE_PROVIDERS,
    quotas: [],
    processes: [],
    sessions: [],
    enabledModels: {},
    autoCompact: {},
    modelPrefs: { by_provider: {} },
  });
  usePrefs.setState({ lastByHub: {} });
});

afterEach(() => {
  cleanup();
});

describe("核心页面与状态机运行时防回归", () => {
  it("点进 Agent 详情页和新建空白对话不触发 Zustand 无限重渲染白屏", () => {
    const { bridge } = makeFakeBridge();
    const stop = startConnection(bridge);
    try {
      const { unmount } = render(<AgentDetail kind="cursor" onBack={() => undefined} />);
      expect(screen.getAllByText("Cursor").length).toBeGreaterThanOrEqual(1);
      expect(screen.getByText("Claude 4")).toBeTruthy();
      unmount();

      render(<NewChat draftKey="local" narrow collapsed={false} onExpand={()=>{}} dir={null} noDir />);
      expect(screen.getByText("新建会话")).toBeTruthy();
      expect(screen.getByText("Claude 4")).toBeTruthy();
    } finally {
      stop();
    }
  });

  it("Link 列表禁止踢掉当前本机 Link，仅对其余设备展示踢下线按钮", () => {
    render(<LinksPage />);
    expect(screen.getByText("本 Link")).toBeTruthy();
    const kickButtons = screen.getAllByRole("button", { name: "踢下线" });
    expect(kickButtons).toHaveLength(1);
  });

  it("按宿主物理能力显隐发送快捷键设置：手机端隐藏，Windows 显示 Ctrl Enter", () => {
    const mobile = makeFakeBridge({ platform: "android", hasHardwareKeyboard: false });
    const stopMobile = startConnection(mobile.bridge);
    try {
      const { unmount } = render(<GeneralPage />);
      expect(screen.queryByText("发送消息")).toBeNull();
      unmount();
    } finally {
      stopMobile();
    }

    const win = makeFakeBridge({ platform: "windows", hasHardwareKeyboard: true });
    const stopWin = startConnection(win.bridge);
    try {
      render(<GeneralPage />);
      expect(screen.getByText("Ctrl Enter")).toBeTruthy();
    } finally {
      stopWin();
    }
  });

  it("被踢下线后重新扫码配对同一 Hub 会立即触发重连，且控制面广播可自动刷新 Link 列表", async () => {
    let linksSnapshot: LinkInfo[] = SAMPLE_LINKS;
    const { bridge, connect, emit } = makeFakeBridge({}, (command) => {
      if (command.type === "list_links") return { type: "links", links: linksSnapshot };
      if (command.type === "current_link") return { type: "link", ...SAMPLE_LINKS[0]! };
      if (command.type === "list_sessions") return { type: "sessions", sessions: [] };
      if (command.type === "list_providers") return { type: "providers", providers: SAMPLE_PROVIDERS };
      if (command.type === "get_hub_settings") {
        return {
          type: "hub_settings",
          name: "主力 Mac",
          idle_minutes: 15,
          enabled_models: {},
          delegated_models: {},
          relay_url: null,
          auto_compact: {},
        };
      }
      return { type: "ok" };
    });
    const stop = startConnection(bridge);
    try {
      connect.mockClear();
      useMesh.setState({
        hubId: "hub-1",
        connection: { state: "disconnected", reason: { code: "unauthorized", detail: "" } },
      });
      await pairHub("mesh://fake");
      expect(connect).toHaveBeenCalledWith("hub-1");

      linksSnapshot = [SAMPLE_LINKS[0]!];
      emit({
        kind: "envelope",
        hubId: "hub-1",
        envelope: {
          seq: 99,
          ts: Date.now(),
          session_id: null,
          event: { type: "hub_invalidated", scope: "links" },
        },
      });
      await waitFor(() => {
        expect(useMesh.getState().links).toHaveLength(1);
      });
    } finally {
      stop();
    }
  });

  it("进程管理按钮组渲染完整且异常边界可兜住子组件崩溃", () => {
    const { bridge } = makeFakeBridge();
    const stop = startConnection(bridge);
    try {
      render(<ProcessCard online />);
      expect(screen.getByRole("button", { name: "刷新" })).toBeTruthy();
      expect(screen.queryByRole("button", { name: "全部休眠空闲" })).toBeNull();
    } finally {
      stop();
    }

    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined);
    function Boom(): null {
      throw new Error("模拟子页异常");
    }
    try {
      render(
        <ErrorBoundary>
          <Boom />
        </ErrorBoundary>,
      );
      expect(screen.getByText("当前页面遇到异常")).toBeTruthy();
      expect(screen.getByText("模拟子页异常")).toBeTruthy();
    } finally {
      consoleError.mockRestore();
    }
  });

  it("Markdown 支持宽表、LaTeX 公式、受控折叠块（拦截脚本注入）与 Mermaid 块", () => {
    const sample = [
      "| ID | 服务名称 | 状态 |",
      "| --- | --- | --- |",
      "| `SVC-001` | `api-gateway-core` | Running |",
      "",
      "行内公式：$E = mc^2$，以及 \\(a^2 + b^2 = c^2\\)。",
      "",
      "\\[\\sum_{i=1}^{n} i = \\frac{n(n+1)}{2}\\]",
      "",
      "<details><summary>展开明细</summary><p>内部说明</p><script>window.__xss=1</script></details>",
      "",
      "```mermaid",
      "flowchart LR",
      "  A[开始] --> B[结束]",
      "```",
    ].join("\n");

    const { container } = render(<Markdown text={sample} streaming />);
    expect(container.querySelector("table")).toBeTruthy();
    expect(container.querySelectorAll(".katex").length).toBeGreaterThanOrEqual(3);
    expect(container.querySelector("details > summary")?.textContent).toBe("展开明细");
    expect(container.querySelector("script")).toBeNull();
    expect(screen.getByText("mermaid")).toBeTruthy();
  });

  it("分页起点为孤立 TurnStarted 时不被误吞为压缩注记，且 /clear 后停止向前翻页", () => {
    const page = foldEvents(
      [
        { seq: 50, ts: 1, session_id: "s1", event: { type: "turn_started", turn_id: "t50", kind: "chat" } },
        { seq: 51, ts: 2, session_id: "s1", event: { type: "text_delta", text: "完整正文回答" } },
        {
          seq: 52,
          ts: 3,
          session_id: "s1",
          event: {
            type: "turn_finished",
            turn_id: "t50",
            ok: true,
            interrupted: false,
            error: null,
            duration_ms: 10,
            wait_ms: 0,
            model: "claude-4",
            provider: "cursor",
            usage: null,
          },
        },
      ],
      EMPTY_TIMELINE,
    );
    expect(page.entries).toHaveLength(1);
    expect(page.entries[0]?.kind).toBe("turn");

    const afterClear = prependOlderEvents(
      [{ seq: 40, ts: 0, session_id: "s1", event: { type: "session_cleared" } }],
      true,
      { ...page, hasMore: true },
    );
    expect(afterClear.cleared).toBe(true);
    expect(afterClear.hasMore).toBe(false);
  });

  it("Popover 通过 Portal 挂到 document.body 顶层，避免被父容器 overflow 裁切", () => {
    const { container } = render(
      <div className="clipped">
        <Popover placement="below-end">
          <div>顶层弹层内容</div>
        </Popover>
      </div>,
    );
    expect(container.textContent).not.toContain("顶层弹层内容");
    expect(document.body.textContent).toContain("顶层弹层内容");
  });

  it("Markdown 正确渲染中文紧邻全角标点的加粗，且不插入零宽字符", () => {
    const text = "简单说，缓存分**「存进去」**和**「用上它」**两步，另测**（括号）**正常。";
    const { container } = render(<Markdown text={text} />);
    const strongs = [...container.querySelectorAll("strong")].map((el) => el.textContent);
    expect(strongs).toEqual(["「存进去」", "「用上它」", "（括号）"]);
    expect(container.textContent).not.toContain("**");
    expect(container.textContent).not.toContain("\u200b");
  });

  it("Hub 改名广播同步刷新本地 hubs 列表，Providers 广播刷新厂商清单，且页脚展示缓存命中", async () => {
    const nextProviders: ProviderInfo[] = [
      { ...SAMPLE_PROVIDERS[0]!, version: "2.0.0" },
    ];
    const { bridge, emit } = makeFakeBridge({}, (command) => {
      if (command.type === "get_hub_settings") {
        return {
          type: "hub_settings",
          name: "客厅 Mac Mini",
          idle_minutes: 15,
          enabled_models: {},
          delegated_models: {},
          relay_url: null,
          auto_compact: {},
        };
      }
      if (command.type === "list_providers") {
        return { type: "providers", providers: nextProviders };
      }
      if (command.type === "list_sessions") return { type: "sessions", sessions: [] };
      if (command.type === "list_links") return { type: "links", links: SAMPLE_LINKS };
      if (command.type === "current_link") return { type: "link", ...SAMPLE_LINKS[0]! };
      return { type: "ok" };
    });
    const stop = startConnection(bridge);
    try {
      emit({
        kind: "envelope",
        hubId: "hub-1",
        envelope: {
          seq: 101,
          ts: Date.now(),
          session_id: null,
          event: { type: "hub_invalidated", scope: "settings" },
        },
      });
      emit({
        kind: "envelope",
        hubId: "hub-1",
        envelope: {
          seq: 102,
          ts: Date.now(),
          session_id: null,
          event: { type: "hub_invalidated", scope: "providers" },
        },
      });
      await waitFor(() => {
        expect(useMesh.getState().hubs[0]?.name).toBe("客厅 Mac Mini");
        expect(useMesh.getState().providers[0]?.version).toBe("2.0.0");
      });

      const { container } = render(
        <TurnFooter
          sessionId="s1"
          isLast
          turn={{
            kind: "turn",
            id: "t1",
            ts: 1000,
            finishedAt: 3000,
            durationMs: 2000,
            waitMs: 0,
            state: "done",
            error: null,
            retry: null,
            provider: "cursor",
            model: "claude-4",
            usage: {
              input_tokens: 16200,
              output_tokens: 820,
              total_tokens: 17020,
              cache_read_tokens: 12800,
              cache_creation_tokens: 900,
            },
            parts: [{ kind: "text", text: "ok" }],
            genMs: 2000,
            genEstTokens: 0,
            lastStreamAt: null,
            streamSamples: [],
          }}
        />,
      );
      expect(container.textContent).toContain("16.2k 输入（含 12.8k 缓存）· 820 输出");
      expect(container.textContent).toContain("410 tok/s");
      expect(container.querySelector('[title*="缓存写入 900"]')).toBeTruthy();
    } finally {
      stop();
    }
  });

  it("连续工具调用自动聚合折叠，生成速率按扣除工具耗时后的真实模型耗时计算", () => {
    const tl = foldEvents([
      { seq: 1, ts: 1000, session_id: "s1", event: { type: "turn_started", turn_id: "t1", kind: "chat" } },
      { seq: 2, ts: 1200, session_id: "s1", event: { type: "thinking_delta", text: "分析代码" } },
      {
        seq: 3,
        ts: 1500,
        session_id: "s1",
        event: { type: "tool_started", call_id: "c1", name: "read", input_summary: "a.ts" },
      },
      {
        seq: 4,
        ts: 6500,
        session_id: "s1",
        event: { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" },
      },
      {
        seq: 5,
        ts: 6600,
        session_id: "s1",
        event: { type: "tool_started", call_id: "c2", name: "bash", input_summary: "ls" },
      },
      {
        seq: 6,
        ts: 6800,
        session_id: "s1",
        event: { type: "tool_finished", call_id: "c2", ok: true, output_summary: "ok" },
      },
      { seq: 7, ts: 7000, session_id: "s1", event: { type: "text_delta", text: "第一段输出内容测试" } },
      { seq: 8, ts: 8000, session_id: "s1", event: { type: "text_delta", text: "第二段输出内容测试" } },
      {
        seq: 9,
        ts: 8100,
        session_id: "s1",
        event: {
          type: "turn_finished",
          turn_id: "t1",
          ok: true,
          interrupted: false,
          error: null,
          duration_ms: 7100,
          wait_ms: 0,
          model: "claude-4",
          provider: "cursor",
          usage: {
            input_tokens: 100,
            output_tokens: 50,
            total_tokens: 150,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
          },
        },
      },
    ]);
    const turn = tl.entries[0];
    expect(turn?.kind).toBe("turn");
    if (turn?.kind === "turn") {
      // 整轮 7100ms 扣除 5200ms 工具执行耗时 => 1900ms 真实模型耗时，50 / 1.9s ≈ 26 tok/s
      expect(turn.genMs).toBe(1000);
      const { container } = render(<TurnView sessionId="s1" turn={turn} isLast />);
      expect(container.textContent).toContain("已执行 2 项操作");
      expect(container.textContent).toContain("读取 ×1 · 终端 ×1");
      expect(container.textContent).toContain("26 tok/s");
      // 默认折叠，点击展开全部工具
      expect(container.textContent).not.toContain("a.ts");
      fireEvent.click(screen.getByRole("button", { name: /已执行 2 项操作/ }));
      expect(container.textContent).toContain("a.ts");
    }
  });
});

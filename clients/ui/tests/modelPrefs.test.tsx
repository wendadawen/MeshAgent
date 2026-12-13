// 跨端模型偏好（§6.4）：双 Link 同 Hub 按 Agent 记忆、切 Hub 不串台、浏览不写、模型下线回落与草稿/已有会话保护。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { BridgeEvent, ClientBridge, HubEntry } from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import type { Command, ModelPrefs, Reply, Session } from "../src/protocol";
import { openNewChat, selectSession, setModel, startChat, switchSessionAgent } from "../src/state/actions";
import { connectHub, startConnection } from "../src/state/connection";
import {
  EMPTY_MODEL_PREFS,
  rememberModelPref,
  resolveNewChatChoice,
  toModelPref,
} from "../src/state/modelPrefs";
import { resolveLastChoice, usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { ChatView } from "../src/views/chat/ChatView";
import { NewChat } from "../src/views/chat/NewChat";
import { ModelMenu } from "../src/views/composer/ModelMenu";

interface HubNode {
  entry: HubEntry;
  mock: ClientBridge;
  modelPrefs: ModelPrefs;
  omitModelPrefs?: boolean;
}

async function makeHub(
  id: string,
  name: string,
  modelPrefs: ModelPrefs = { by_provider: {} },
): Promise<HubNode> {
  const mock = createMockBridge();
  await mock.pairHub("ma1-mock-first");
  await mock.connect(MOCK_HUB_ID);
  return {
    entry: {
      hubId: id,
      name,
      lanUrls: [`ws://127.0.0.1/${id}`],
      relayUrl: null,
      networkMode: "auto",
    },
    mock,
    modelPrefs,
  };
}

function makeMultiHubBridge(nodes: HubNode[], onGetSettings?: (hubId: string) => Promise<void>) {
  const byId = new Map(nodes.map((n) => [n.entry.hubId, n]));
  const listeners = new Set<(event: BridgeEvent) => void>();
  const commands: { hubId: string; command: Command }[] = [];
  let seq = 0;

  const emitSettings = (hubId: string) => {
    seq += 1;
    listeners.forEach((fn) =>
      fn({
        kind: "envelope",
        hubId,
        envelope: {
          seq,
          ts: Date.now(),
          session_id: null,
          event: { type: "hub_invalidated", scope: "settings" },
        },
      }),
    );
  };

  const stateOf = async (hubId: string) => {
    const n = byId.get(hubId)!;
    const st = await n.mock.getHubState(MOCK_HUB_ID);
    return st.state === "connected"
      ? { ...st, server: { ...st.server, node_id: hubId, name: n.entry.name } }
      : st;
  };

  const record = (
    n: HubNode,
    s: Pick<Session, "provider" | "model" | "effort" | "fast" | "thinking" | "context_tier">,
  ) => {
    n.modelPrefs = rememberModelPref(n.modelPrefs, s.provider, toModelPref(s));
    emitSettings(n.entry.hubId);
  };

  const bridge: ClientBridge = {
    ...nodes[0]!.mock,
    listHubs: async () => nodes.map((n) => n.entry),
    connect: async (hubId) => {
      const connection = await stateOf(hubId);
      listeners.forEach((fn) => fn({ kind: "state_changed", hubId, connection }));
    },
    disconnect: async () => undefined,
    getHubState: stateOf,
    subscribe: (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    invoke: async (hubId, command): Promise<Reply> => {
      commands.push({ hubId, command });
      const n = byId.get(hubId)!;
      if (command.type === "get_hub_settings") {
        await onGetSettings?.(hubId);
        const reply = await n.mock.invoke(MOCK_HUB_ID, command);
        if (reply.type !== "hub_settings") return reply;
        if (n.omitModelPrefs) {
          const { model_prefs: _omit, ...legacy } = reply;
          return { ...legacy, name: n.entry.name };
        }
        return { ...reply, name: n.entry.name, model_prefs: n.modelPrefs };
      }
      const reply = await n.mock.invoke(MOCK_HUB_ID, command);
      if (
        (command.type === "create_session" || command.type === "switch_session_agent") &&
        reply.type === "session"
      ) {
        record(n, reply);
      } else if (
        command.type === "set_session_model" &&
        (reply.type === "ok" || reply.type === "session")
      ) {
        const list = await n.mock.invoke(MOCK_HUB_ID, {
          type: "list_sessions",
          include_archived: true,
          query: null,
        });
        const s =
          list.type === "sessions"
            ? list.sessions.find((x) => x.id === command.session_id)
            : undefined;
        if (s) record(n, s);
      }
      return reply;
    },
  };

  return { bridge, commands, emitSettings };
}

beforeEach(() => {
  useMesh.setState({
    hubs: [],
    hubId: null,
    connection: { state: "disconnected", reason: null },
    providers: [],
    sessions: [],
    activeId: null,
    newChat: null,
    mode: "chat",
    drafts: {},
    enabledModels: {},
    modelPrefs: EMPTY_MODEL_PREFS,
    currentLink: null,
  });
  usePrefs.setState({ lastHubId: null, last: { permission: "auto", dir: null }, lastByHub: {} });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("跨端模型偏好与本机隔离", () => {
  it("双 Link 同 Hub 按 Agent 记忆，切 Hub 不串台且拦截过时回包", async () => {
    const hubA = await makeHub("hub-a", "主力 Mac");
    const hubB = await makeHub("hub-b", "远程工作站", {
      last_provider: "agy",
      by_provider: {
        agy: { model: "gemini-4-neon", effort: "xhigh", fast: false, thinking: false },
      },
    });
    let releaseSlowA: (() => void) | null = null;
    let holdA = false;
    const { bridge, emitSettings } = makeMultiHubBridge([hubA, hubB], async (hubId) => {
      if (hubId === "hub-a" && holdA) await new Promise<void>((r) => (releaseSlowA = r));
    });

    // Link A 在 hub-a 显式提交：新建 Claude、换 Agent 到 Cursor、改模。
    const stopA = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
      await waitFor(() => expect(useMesh.getState().providers.length).toBeGreaterThan(0));
      openNewChat({ dir: "/Users/me/code/MeshAgent", noDir: false });
      await startChat(
        useMesh.getState().newChat!.key,
        {
          provider: "claude",
          model: "sonnet",
          effort: "max",
          fast: false,
          thinking: false,
          contextTier: "1m",
          dir: "/Users/me/code/MeshAgent",
          permission: "ask",
        },
        { text: "hi", images: [] },
      );
      const sid = useMesh.getState().sessions[0]!.id;
      await switchSessionAgent({
        sessionId: sid,
        provider: "cursor",
        model: "composer-2.5",
        effort: null,
        fast: true,
        thinking: false,
        contextTier: null,
      });
      await setModel(sid, "grok-4.7", "xhigh", true, false, "256k");
      expect(usePrefs.getState().lastByHub["hub-a"]).toEqual({
        permission: "ask",
        dir: "/Users/me/code/MeshAgent",
      });
    } finally {
      stopA();
    }

    // Link B（全新本地状态）连上 hub-a：跨端恢复各 Agent 模型，本机 dir/permission 独立。
    useMesh.setState({ hubId: null, providers: [], sessions: [], modelPrefs: EMPTY_MODEL_PREFS });
    usePrefs.setState({
      lastHubId: "hub-a",
      last: { permission: "auto", dir: null },
      lastByHub: {},
    });
    const stopB = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().modelPrefs.last_provider).toBe("cursor"));
      const { unmount } = render(
        <NewChat
          draft={{ key: "b-draft", dir: null, noDir: true }}
          narrow={false}
          collapsed={false}
          onExpand={() => {}}
        />,
      );
      expect(screen.getByText("Grok 4.7")).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: /Grok 4\.7/ }));
      fireEvent.click(screen.getByRole("tab", { name: "Claude Code" }));
      expect(screen.getByRole("radio", { name: "1M" }).getAttribute("aria-checked")).toBe("true");
      expect(screen.getByRole("radio", { name: "max" }).getAttribute("aria-checked")).toBe("true");
      unmount();

      // hub-a 的 settings 回包在途时切往 hub-b，放行后不得污染 hub-b，且不串用 hub-a 目录。
      holdA = true;
      act(() => emitSettings("hub-a"));
      await waitFor(() => expect(releaseSlowA).not.toBeNull());
      usePrefs
        .getState()
        .setLastForHub("hub-a", { permission: "ask", dir: "/Users/me/only-hub-a" });
      await connectHub("hub-b");
      await waitFor(() => expect(useMesh.getState().modelPrefs.last_provider).toBe("agy"));
      releaseSlowA?.();
      await Promise.resolve();
      expect(useMesh.getState().modelPrefs.last_provider).toBe("agy");
      expect(useMesh.getState().modelPrefs.by_provider.claude).toBeUndefined();
      expect(
        resolveLastChoice(usePrefs.getState().lastByHub["hub-b"], usePrefs.getState().last).dir,
      ).toBeNull();
    } finally {
      stopB();
    }
  });

  it("仅浏览不提交；远端偏好更新不覆盖新建手选草稿与草稿正文", async () => {
    const hubA = await makeHub("hub-a", "主力 Mac", {
      last_provider: "cursor",
      by_provider: {
        cursor: {
          model: "grok-4.7",
          effort: "high",
          fast: false,
          thinking: false,
          context_tier: "256k",
        },
        codex: { model: "gpt-5.6-mini", effort: "high", fast: false, thinking: false },
      },
    });
    const { bridge, commands, emitSettings } = makeMultiHubBridge([hubA]);
    const stop = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().modelPrefs.last_provider).toBe("cursor"));
      openNewChat({ noDir: true });
      const view = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);

      const before = commands.length;
      fireEvent.click(screen.getByRole("button", { name: /Grok 4\.7/ }));
      fireEvent.click(screen.getByRole("tab", { name: "Codex" }));
      expect(commands.slice(before)).toEqual([]);
      expect(useMesh.getState().modelPrefs.last_provider).toBe("cursor");

      fireEvent.click(screen.getByRole("button", { name: "使用此模型" }));
      fireEvent.change(screen.getByRole("textbox"), { target: { value: "保留我的草稿" } });
      expect(commands.slice(before)).toEqual([]);

      hubA.modelPrefs = {
        last_provider: "claude",
        by_provider: {
          claude: {
            model: "sonnet",
            effort: "low",
            fast: false,
            thinking: false,
            context_tier: "200k",
          },
        },
      };
      act(() => emitSettings("hub-a"));
      await waitFor(() => expect(useMesh.getState().modelPrefs.last_provider).toBe("claude"));

      expect(screen.getByText("GPT-5.6 Mini")).toBeTruthy();
      const draftKey = useMesh.getState().newChat?.key;
      view.unmount();
      const active = useMesh.getState().sessions[0]!;
      selectSession(active.id);
      openNewChat();
      expect(useMesh.getState().newChat?.key).toBe(draftKey);
      render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
      expect(screen.getByText("GPT-5.6 Mini")).toBeTruthy();
      expect((screen.getByRole("textbox") as HTMLTextAreaElement).value).toBe("保留我的草稿");
    } finally {
      stop();
    }
  });

  it("已有会话与自身 agent_profiles 优先于远端偏好；未用过的 Agent 仅预览不提交", () => {
    const existing = makeSession({
      id: "s-keep",
      title: "已有会话",
      provider: "cursor",
      model: "grok-4.7",
      effort: "low",
      agent_profiles: [
        {
          provider: "claude",
          model: "sonnet",
          effort: "high",
          fast: false,
          thinking: false,
          context_tier: "1m",
          external_id: "claude-native",
          through_seq: 10,
        },
      ],
    });
    useMesh.setState({
      hubId: "hub-a",
      providers: PROVIDERS,
      enabledModels: {},
      sessions: [existing],
      modelPrefs: {
        last_provider: "claude",
        by_provider: {
          cursor: { model: "composer-2.5", fast: true, thinking: false },
          claude: {
            model: "sonnet",
            effort: "low",
            fast: false,
            thinking: false,
            context_tier: "200k",
          },
          codex: { model: "gpt-5.6-mini", effort: "high", fast: false, thinking: false },
        },
      },
    });
    render(<ModelMenu session={existing} busy={false} />);
    expect(screen.getByRole("radio", { name: "low" }).getAttribute("aria-checked")).toBe("true");
    fireEvent.click(screen.getByRole("tab", { name: "Claude Code" }));
    expect(screen.getByRole("radio", { name: "1M" }).getAttribute("aria-checked")).toBe("true");
    expect(screen.getByRole("radio", { name: "high" }).getAttribute("aria-checked")).toBe("true");
    fireEvent.click(screen.getByRole("tab", { name: "Codex" }));
    expect(screen.getByRole("radio", { name: "high" }).getAttribute("aria-checked")).toBe("true");
    expect(screen.getByRole("button", { name: "确认切换" })).toBeTruthy();
  });

  it("模型下线、参数失效与旧 Hub 缺省安全回落默认档位", async () => {
    const offline = resolveNewChatChoice(
      PROVIDERS,
      { cursor: ["grok-4.7"] },
      {
        last_provider: "cursor",
        by_provider: {
          cursor: {
            model: "retired",
            effort: "ultra",
            fast: true,
            thinking: true,
            context_tier: "999m",
          },
        },
      },
      null,
    );
    expect(offline?.choice).toEqual({
      provider: "cursor",
      model: "grok-4.7",
      effort: "medium",
      fast: false,
      thinking: false,
      context_tier: "256k",
    });

    const badParams = resolveNewChatChoice(
      PROVIDERS,
      {},
      {
        last_provider: "codex",
        by_provider: {
          codex: {
            model: "gpt-5.6-mini",
            effort: "invalid",
            fast: true,
            thinking: true,
            context_tier: "1m",
          },
        },
      },
      null,
    );
    expect(badParams?.choice).toEqual({
      provider: "codex",
      model: "gpt-5.6-mini",
      effort: "medium",
      fast: false,
      thinking: false,
      context_tier: null,
    });

    const legacy = await makeHub("hub-old", "旧版 Hub");
    legacy.omitModelPrefs = true;
    const { bridge } = makeMultiHubBridge([legacy]);
    const stop = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-old"));
      await waitFor(() => expect(useMesh.getState().providers.length).toBeGreaterThan(0));
      expect(useMesh.getState().modelPrefs).toEqual(EMPTY_MODEL_PREFS);
    } finally {
      stop();
    }
  });
});

it("v4 首次不继承旧主机和权限偏好，同代重开后恢复新选择", async () => {
  const before = usePrefs.getState();
  const old = JSON.stringify({
    state: { lastHubId: "v3-hub", last: { dir: "/old", permission: "ask" } },
    version: 2,
  });
  const key = usePrefs.persist.getOptions().name;
  const previous = localStorage.getItem(key);
  try {
    localStorage.removeItem(key);
    usePrefs.setState(usePrefs.getInitialState(), true);
    localStorage.setItem("meshagent.prefs", old);
    await usePrefs.persist.rehydrate();
    expect(usePrefs.getState().lastHubId).toBeNull();
    expect(usePrefs.getState().last.dir).toBeNull();
    usePrefs.getState().set({ lastHubId: "v4-hub" });
    const fresh = localStorage.getItem(key);
    usePrefs.setState(usePrefs.getInitialState(), true);
    localStorage.setItem(key, fresh ?? "");
    await usePrefs.persist.rehydrate();
    expect(usePrefs.getState().lastHubId).toBe("v4-hub");
    expect(localStorage.getItem("meshagent.prefs")).toBe(old);
  } finally {
    usePrefs.setState(before, true);
    localStorage.removeItem("meshagent.prefs");
    if (previous === null) localStorage.removeItem(key);
    else localStorage.setItem(key, previous);
  }
});

// 浏览器模拟桥的初始数据：三家 CLI（Antigravity、Codex、Claude Code）与最小示例会话。

import type { DirEntryInfo, Event, ModelInfo, ProviderInfo, Reply, Session } from "../protocol";

export const HOME = "/Users/me";
const PROJECT = `${HOME}/code/MeshAgent`;
export const MOCK_DATA_DIR = `${HOME}/.meshagent/v4`;
export const MOCK_LOG_PATH = `${MOCK_DATA_DIR}/server.log`;

export function turnDoneEvent(
  turnId: string,
  s: Session | undefined,
  opts: {
    ok: boolean;
    interrupted: boolean;
    durationMs: number;
    waitMs?: number;
    model?: string | null;
  },
): Event {
  return {
    type: "turn_finished",
    turn_id: turnId,
    ok: opts.ok,
    interrupted: opts.interrupted,
    error: null,
    duration_ms: opts.durationMs,
    wait_ms: opts.waitMs ?? 0,
    model:
      opts.model !== undefined
        ? opts.model
        : s
          ? [
              s.model,
              s.context_tier,
              s.effort,
              s.thinking ? "thinking" : null,
              s.fast ? "fast" : null,
            ]
              .filter(Boolean)
              .join(" · ")
          : null,
    provider: s?.provider ?? null,
    usage: null,
  };
}

const STD_EFFORTS = ["low", "medium", "high", "xhigh"];

const mkModel = (id: string, label: string, extra?: Partial<ModelInfo>): ModelInfo => ({
  id,
  label,
  efforts: [],
  default_effort: null,
  supports_fast: false,
  supports_thinking: false,
  default_thinking: false,
  supports_image: true,
  context_tiers: [],
  default_context_tier: null,
  ...extra,
});

export const PROVIDERS: ProviderInfo[] = [
  {
    kind: "agy",
    native_steer: false,
    native_compact: true,
    label: "Antigravity CLI",
    protocol: "ACP",
    available: true,
    version: "1.5.25",
    default_model: "gemini-2.5-pro",
    auto_compact: { mode: "fixed_default", default_label: "~512K" },
    models: [
      mkModel("gemini-2.5-pro", "Gemini 2.5 Pro", { efforts: STD_EFFORTS, default_effort: "high" }),
    ],
  },
  {
    kind: "codex",
    native_steer: true,
    native_compact: true,
    label: "Codex CLI",
    protocol: "JSON-RPC",
    available: true,
    version: "codex-cli 0.172.0",
    default_model: "gpt-5",
    auto_compact: {
      mode: "configurable",
      supports_off: true,
      supports_percent: false,
      presets: ["off", "900000"],
    },
    models: [
      mkModel("gpt-5", "GPT-5", { efforts: STD_EFFORTS, default_effort: "medium" }),
      mkModel("gpt-5-mini", "GPT-5 Mini", {
        efforts: ["minimal", "low", "medium", "high"],
        default_effort: "medium",
        supports_image: false,
      }),
    ],
  },
  {
    kind: "claude",
    native_steer: false,
    native_compact: true,
    label: "Claude Code",
    protocol: "Stream",
    available: true,
    version: "2.1.332 (Claude Code)",
    default_model: "sonnet",
    auto_compact: {
      mode: "configurable",
      supports_off: true,
      supports_percent: true,
      presets: ["off", "85%", "95%"],
    },
    models: [
      mkModel("sonnet", "Sonnet", {
        efforts: [...STD_EFFORTS, "max"],
        default_effort: "high",
        context_tiers: ["200k", "1m"],
        default_context_tier: "200k",
      }),
    ],
  },
];

export const DIRS: Record<string, DirEntryInfo[]> = {
  [HOME]: [
    { name: "code", path: `${HOME}/code` },
    { name: "Documents", path: `${HOME}/Documents` },
  ],
  [`${HOME}/code`]: [{ name: "MeshAgent", path: PROJECT }],
};

export function makeSession(
  partial: Pick<Session, "id" | "title" | "provider" | "model"> & Partial<Session>,
): Session {
  const now = Date.now();
  return {
    effort: "medium",
    fast: false,
    thinking: false,
    context_tier: null,
    cwd: PROJECT,
    permission: "auto",
    status: "idle",
    external_id: null,
    parent_id: null,
    archived: false,
    unread: false,
    pinned_at: null,
    context_used: 0,
    context_limit: 0,
    process_alive: false,
    active_bg_tasks: 0,
    running_commands: 0,
    created_at: now - 3_600_000,
    updated_at: now - 120_000,
    ...partial,
  };
}

export function initialSessions(): Session[] {
  const ago = (min: number) => Date.now() - min * 60_000;
  return [
    makeSession({
      id: "s-agy",
      title: "梳理 CLI 配置",
      provider: "agy",
      model: "gemini-2.5-pro",
      effort: "high",
      context_used: 24_800,
      updated_at: ago(2),
    }),
    makeSession({
      id: "s-codex",
      title: "审批测试",
      provider: "codex",
      model: "gpt-5",
      permission: "ask",
      context_used: 61_200,
      updated_at: ago(9),
    }),
    makeSession({
      id: "s-claude",
      title: "迁移 schema",
      provider: "claude",
      model: "sonnet",
      status: "error",
      updated_at: ago(1500),
    }),
    makeSession({
      id: "s-old",
      title: "旧的调研",
      provider: "codex",
      model: "gpt-5-mini",
      archived: true,
      updated_at: ago(20_000),
    }),
  ];
}

/** 最小种子历史：供模拟桥首屏及单测审批示例复用。 */
export function seedEvents(): { sessionId: string; event: Event }[] {
  return [
    { sessionId: "s-agy", event: { type: "user_message", text: "检查配置", images: [] } },
    { sessionId: "s-agy", event: { type: "turn_started", turn_id: "c1", kind: "chat" } },
    { sessionId: "s-agy", event: { type: "text_delta", text: "配置正常。" } },
    {
      sessionId: "s-agy",
      event: turnDoneEvent("c1", undefined, {
        ok: true,
        interrupted: false,
        durationMs: 1200,
        model: "gemini-2.5-pro · high",
      }),
    },
    {
      sessionId: "s-codex",
      event: {
        type: "approval_requested",
        request: {
          id: "ap0",
          session_id: "s-codex",
          tool_name: "shell",
          summary: "uname -m",
          detail: "示例审批",
          created_at: 0,
        },
      },
    },
    {
      sessionId: "s-codex",
      event: { type: "approval_resolved", approval_id: "ap0", decision: "allow" },
    },
  ];
}

export function mockProcesses(sessions: Session[]): Reply {
  return {
    type: "processes",
    processes: sessions
      .filter((s) => s.process_alive)
      .map((s, idx) => ({
        session_id: s.id,
        session_title: s.title,
        provider: s.provider,
        model: s.model,
        status: s.status,
        pid: 42000 + idx,
        memory_bytes: 128 * 1024 * 1024,
        last_active_at: s.updated_at,
        started_at: s.updated_at - 60_000,
      })),
  };
}

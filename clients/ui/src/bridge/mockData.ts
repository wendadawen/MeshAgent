// 浏览器模拟桥的初始数据：四家厂商、示例会话与历史事件。

import type {
  Reply,
  DirEntryInfo,
  Event,
  ModelInfo,
  ProviderInfo,
  QuestionItem,
  Session,
} from "../protocol";

type TurnUsage = NonNullable<Extract<Event, { type: "turn_finished" }>["usage"]>;

export const HOME = "/Users/me";
export const PROJECT = `${HOME}/code/MeshAgent`;

export const DEMO_USAGE: TurnUsage = {
  input_tokens: 3200,
  output_tokens: 420,
  total_tokens: 3620,
  cache_read_tokens: 2400,
  cache_creation_tokens: 0,
};

export const DEMO_QUESTION_ITEMS: QuestionItem[] = [
  {
    id: "q-0",
    prompt: "要继续修改文件吗？",
    options: [
      { id: "a", label: "继续修改" },
      { id: "b", label: "先不改" },
    ],
    multi_select: false,
  },
];

export const DEMO_REPLY_OK =
  "## 结论\n\n目录结构清晰，入口在 `crates/server`：\n\n```12:15:crates/server/src/lib.rs\npub fn start() {}\n```\n\n- 共 4 个包\n- **没有**循环依赖";

export function turnDoneEvent(
  turnId: string,
  s: Session | undefined,
  opts: {
    ok: boolean;
    interrupted: boolean;
    durationMs: number;
    waitMs?: number;
    model?: string | null;
    usage: TurnUsage | null;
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
    usage: opts.usage,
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
    kind: "cursor",
    native_steer: false,
    native_compact: false,
    label: "Cursor CLI",
    protocol: "ACP",
    available: true,
    version: "2026.12.04-3564be9",
    default_model: "grok-4.7",
    auto_compact: { mode: "cloud_managed" },
    models: [
      mkModel("grok-4.7", "Grok 4.7", {
        efforts: STD_EFFORTS,
        default_effort: "medium",
        supports_fast: true,
        context_tiers: ["256k"],
        default_context_tier: "256k",
      }),
      mkModel("composer-2.5", "Composer 2.5", { supports_fast: true }),
    ],
  },
  {
    kind: "agy",
    native_steer: false,
    native_compact: true,
    label: "Antigravity CLI",
    protocol: "ACP",
    available: true,
    version: "1.5.25",
    default_model: "gemini-4-neon",
    auto_compact: { mode: "fixed_default", default_label: "~512K" },
    models: [
      mkModel("gemini-4-neon", "Gemini 4 Neon", { efforts: STD_EFFORTS, default_effort: "high" }),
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
    default_model: "gpt-5.6-sol",
    auto_compact: {
      mode: "configurable",
      supports_off: true,
      supports_percent: false,
      presets: ["off", "900000"],
    },
    models: [
      mkModel("gpt-5.6-sol", "GPT-5.6 Sol", { efforts: STD_EFFORTS, default_effort: "medium" }),
      mkModel("gpt-5.6-mini", "GPT-5.6 Mini", {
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
  [`${HOME}/code`]: [
    { name: "MeshAgent", path: PROJECT },
    { name: "api-gateway", path: `${HOME}/code/api-gateway` },
  ],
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
    created_at: now - 3_600_000,
    updated_at: now - 120_000,
    ...partial,
  };
}

export function initialSessions(): Session[] {
  const ago = (min: number) => Date.now() - min * 60_000;
  return [
    makeSession({
      id: "s-cursor",
      title: "梳理 CLI 配置",
      provider: "cursor",
      model: "grok-4.7",
      context_used: 24_800,
      updated_at: ago(2),
    }),
    makeSession({
      id: "s-codex",
      title: "连续三次审批测试",
      provider: "codex",
      model: "gpt-5.6-sol",
      permission: "ask",
      context_used: 61_200,
      updated_at: ago(9),
    }),
    makeSession({
      id: "s-claude",
      title: "迁移 schema 失败",
      provider: "claude",
      model: "sonnet",
      status: "error",
      updated_at: ago(1500),
    }),
    makeSession({
      id: "s-loose",
      title: "Rust 生命周期",
      provider: "agy",
      model: "gemini-4-neon",
      effort: "high",
      cwd: null,
      updated_at: ago(300),
    }),
    makeSession({
      id: "s-old",
      title: "旧的调研",
      provider: "codex",
      model: "gpt-5.6-mini",
      archived: true,
      updated_at: ago(20_000),
    }),
  ];
}

const CITATION_REPLY =
  '配置文件在这里：\n\n```1:7:/Users/me/.cursor/cli-config.json\n{\n  "permissions": { "allow": ["Shell(ls)"] }\n}\n```\n\n- `permissions.allow` 控制无需确认的命令\n- 改完后**重启会话**生效';

/** 每个会话的示例历史事件。 */
export function seedEvents(): { sessionId: string; event: Event }[] {
  const out: { sessionId: string; event: Event }[] = [];
  const add = (sessionId: string, events: Event[]) =>
    events.forEach((event) => out.push({ sessionId, event }));
  const done = (turnId: string, ms: number, model: string): Event => ({
    type: "turn_finished",
    turn_id: turnId,
    ok: true,
    interrupted: false,
    error: null,
    duration_ms: ms,
    wait_ms: 0,
    model,
    provider: null,
    usage: {
      input_tokens: 16_200,
      output_tokens: 820,
      total_tokens: 17_020,
      cache_read_tokens: 12_800,
      cache_creation_tokens: 900,
    },
  });
  const tool = (id: string, name: string, input: string, ok: boolean, output: string): Event[] => [
    { type: "tool_started", call_id: id, name, input_summary: input },
    { type: "tool_finished", call_id: id, ok, output_summary: output },
  ];

  add("s-cursor", [
    { type: "user_message", text: "cli 的权限配置在哪里？", images: [] },
    { type: "turn_started", turn_id: "c1", kind: "chat" },
    { type: "thinking_delta", text: "先读取 Cursor CLI 的配置文件，确认权限字段的位置。" },
    ...tool(
      "c1-read",
      "read",
      "Read /Users/me/.cursor/cli-config.json",
      true,
      '{\n  "permissions": { "allow": ["Shell(ls)"] }\n}',
    ),
    { type: "text_delta", text: CITATION_REPLY },
    done("c1", 12_400, "grok-4.7 · medium"),
  ]);

  const appr: Event[] = [
    { type: "user_message", text: "连续发起 3 次权限审批", images: [] },
    { type: "turn_started", turn_id: "x1", kind: "chat" },
  ];
  [
    ["uname -m", "arm64"],
    ["sw_vers -productVersion", "27.0"],
    ["date +%Y-%m-%d", "2026-12-05"],
  ].forEach(([cmd, res], i) => {
    const id = `ap${i}`;
    const summary = `/bin/zsh -lc '${cmd}'`;
    appr.push(
      {
        type: "approval_requested",
        request: {
          id,
          session_id: "s-codex",
          tool_name: "shell",
          summary,
          detail: `第 ${i + 1} 次审批`,
          created_at: 0,
        },
      },
      { type: "approval_resolved", approval_id: id, decision: "allow" },
      ...tool(`x1-${i}`, "shell", summary, true, res ?? ""),
      { type: "text_delta", text: `第 ${i + 1} 次审批通过。\n\n` },
    );
  });
  appr.push(done("x1", 37_700, "gpt-5.6-sol · medium"));
  add("s-codex", appr);

  add("s-claude", [
    { type: "user_message", text: "把 storage 的 schema 迁移到 v7。", images: [] },
    { type: "turn_started", turn_id: "e1", kind: "chat" },
    ...tool(
      "e1-sh",
      "Bash",
      "cargo run -p mesh-server -- migrate --to 7",
      false,
      "error: migration 0007_threads.sql failed\n  duplicate column name: thread_id",
    ),
    { type: "text_delta", text: "迁移失败：`thread_id` 列已存在，需要先把迁移改为幂等写法。" },
    {
      type: "turn_finished",
      turn_id: "e1",
      ok: false,
      interrupted: false,
      error: { code: "turn_failed", detail: "进程退出码 101" },
      duration_ms: 4_100,
      wait_ms: 0,
      model: "sonnet · high",
      provider: "claude",
      usage: null,
    },
  ]);

  add("s-loose", [
    { type: "user_message", text: "什么时候必须显式写生命周期标注？", images: [] },
    { type: "turn_started", turn_id: "l1", kind: "chat" },
    {
      type: "text_delta",
      text: "当函数返回引用、且编译器无法推断它借用自哪个参数时，必须显式标注：\n\n```rust\nfn longest<'a>(a: &'a str, b: &'a str) -> &'a str {\n    if a.len() > b.len() { a } else { b }\n}\n```",
    },
    done("l1", 6_300, "gemini-4-neon · high"),
  ]);

  return out;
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

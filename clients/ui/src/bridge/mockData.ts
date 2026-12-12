// 浏览器模拟桥的初始数据：四家厂商、示例会话与历史事件（含 Cursor 代码引用格式等真实内容）。

import type { DirEntryInfo, Event, ProviderInfo, Session } from "../protocol";

export const HOME = "/Users/me";
export const PROJECT = `${HOME}/code/MeshAgent`;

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
      {
        id: "grok-4.7",
        label: "Grok 4.7",
        efforts: ["low", "medium", "high", "xhigh"],
        default_effort: "medium",
        supports_fast: true,
        supports_thinking: false,
        default_thinking: false,
        supports_image: true,
        context_tiers: ["256k"],
        default_context_tier: "256k",
      },
      {
        id: "composer-2.5",
        label: "Composer 2.5",
        efforts: [],
        default_effort: null,
        supports_fast: true,
        supports_thinking: false,
        default_thinking: false,
        supports_image: true,
        context_tiers: [],
        default_context_tier: null,
      },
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
      {
        id: "gemini-4-neon",
        label: "Gemini 4 Neon",
        efforts: ["low", "medium", "high", "xhigh"],
        default_effort: "high",
        supports_fast: false,
        supports_thinking: false,
        default_thinking: false,
        supports_image: true,
        context_tiers: [],
        default_context_tier: null,
      },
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
      min_tokens: 1000,
      presets: ["off", "900000"],
    },
    models: [
      {
        id: "gpt-5.6-sol",
        label: "GPT-5.6 Sol",
        efforts: ["low", "medium", "high", "xhigh"],
        default_effort: "medium",
        supports_fast: false,
        supports_thinking: false,
        default_thinking: false,
        supports_image: true,
        context_tiers: [],
        default_context_tier: null,
      },
      {
        id: "gpt-5.6-mini",
        label: "GPT-5.6 Mini",
        efforts: ["minimal", "low", "medium", "high"],
        default_effort: "medium",
        supports_fast: false,
        supports_thinking: false,
        default_thinking: false,
        supports_image: false,
        context_tiers: [],
        default_context_tier: null,
      },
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
      min_tokens: 100_000,
      presets: ["off", "85%", "95%"],
    },
    models: [
      {
        id: "sonnet",
        label: "Sonnet",
        efforts: ["low", "medium", "high", "xhigh", "max"],
        default_effort: "high",
        supports_fast: false,
        supports_thinking: false,
        default_thinking: false,
        supports_image: true,
        context_tiers: ["200k", "1m"],
        default_context_tier: "200k",
      },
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
    worktree_branch: null,
    worktree_base_branch: null,
    roster_row_id: null,
    roster: { rows: [], silent_wake_minutes: 5 },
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
      status: "idle",
      updated_at: ago(20_000),
    }),
  ];
}

const CITATION_REPLY = [
  "配置文件在这里：",
  "",
  "```1:7:/Users/me/.cursor/cli-config.json",
  "{",
  '  "permissions": { "allow": ["Shell(ls)"] }',
  "}",
  "```",
  "",
  "## ",
  "",
  "- `permissions.allow` 控制无需确认的命令",
  "- 改完后**重启会话**生效",
].join("\n");

/** 每个会话的历史事件（时间戳在回放时按顺序生成）。 */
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
  add("s-cursor", [
    { type: "user_message", text: "cli 的权限配置在哪里？", images: [] },
    { type: "turn_started", turn_id: "c1", kind: "chat" },
    { type: "thinking_delta", text: "先读取 Cursor CLI 的配置文件，确认权限字段的位置。" },
    {
      type: "tool_started",
      call_id: "c1-read",
      name: "read",
      input_summary: "Read /Users/me/.cursor/cli-config.json",
    },
    {
      type: "tool_finished",
      call_id: "c1-read",
      ok: true,
      output_summary: '{\n  "permissions": { "allow": ["Shell(ls)"] }\n}',
    },
    { type: "text_delta", text: CITATION_REPLY },
    done("c1", 12_400, "grok-4.7 · medium"),
  ]);
  const appr: Event[] = [
    { type: "user_message", text: "连续发起 3 次权限审批", images: [] },
    { type: "turn_started", turn_id: "x1", kind: "chat" },
  ];
  ["uname -m", "sw_vers -productVersion", "date +%Y-%m-%d"].forEach((cmd, i) => {
    const id = `ap${i}`;
    appr.push(
      {
        type: "approval_requested",
        request: {
          id,
          session_id: "s-codex",
          tool_name: "shell",
          summary: `/bin/zsh -lc '${cmd}'`,
          detail: `第 ${i + 1} 次审批`,
          awaiting_parent: false,
          created_at: 0,
        },
      },
      { type: "approval_resolved", approval_id: id, decision: "allow", resolved_by: "human" },
      {
        type: "tool_started",
        call_id: `x1-${i}`,
        name: "shell",
        input_summary: `/bin/zsh -lc '${cmd}'`,
      },
      {
        type: "tool_finished",
        call_id: `x1-${i}`,
        ok: true,
        output_summary: ["arm64", "27.0", "2026-12-05"][i] ?? "",
      },
      { type: "text_delta", text: `第 ${i + 1} 次审批通过。\n\n` },
    );
  });
  appr.push(done("x1", 37_700, "gpt-5.6-sol · medium"));
  add("s-codex", appr);
  add("s-claude", [
    { type: "user_message", text: "把 storage 的 schema 迁移到 v7。", images: [] },
    { type: "turn_started", turn_id: "e1", kind: "chat" },
    {
      type: "tool_started",
      call_id: "e1-sh",
      name: "Bash",
      input_summary: "cargo run -p mesh-server -- migrate --to 7",
    },
    {
      type: "tool_finished",
      call_id: "e1-sh",
      ok: false,
      output_summary:
        "error: migration 0007_threads.sql failed\n  duplicate column name: thread_id",
    },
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
      text: "当函数返回引用、且编译器无法推断它借用自哪个参数时，必须显式标注：\n\n```rust\nfn longest<'a>(a: &'a str, b: &'a str) -> &'a str {\n    // 返回值与两个参数活得一样久\n    if a.len() > b.len() { a } else { b }\n}\n```",
    },
    done("l1", 6_300, "gemini-4-neon · high"),
  ]);
  return out;
}

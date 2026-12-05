// 内存模拟桥的初始厂商、目录与示例会话数据。

import type { DirEntryInfo, Event, ProviderInfo, Session } from "../protocol";

export const MOCK_HOME = "/Users/me";
export const MOCK_ROOT = `${MOCK_HOME}/code/MeshAgent`;

export const MOCK_PROVIDERS: ProviderInfo[] = [
  {
    kind: "cursor",
    label: "Cursor CLI",
    available: true,
    version: "2.4.1",
    default_model: "grok-4.7",
    models: [
      { id: "grok-4.7", label: "Grok 4.7", context_limit: 256_000, efforts: ["low", "medium", "high", "xhigh"], default_effort: "medium", supports_fast: true, supports_image: true },
      { id: "composer-2.5", label: "Composer 2.5", context_limit: 200_000, efforts: [], default_effort: null, supports_fast: true, supports_image: true },
    ],
  },
  {
    kind: "agy",
    label: "Antigravity CLI",
    available: true,
    version: "1.5.21",
    default_model: "gemini-4-neon",
    models: [
      { id: "gemini-4-neon", label: "Gemini 4 Neon", context_limit: 1_048_576, efforts: ["low", "medium", "high", "xhigh"], default_effort: "high", supports_fast: false, supports_image: true },
      { id: "claude-opus-5-5", label: "Claude Opus 5.5", context_limit: 200_000, efforts: ["low", "medium", "high"], default_effort: "high", supports_fast: false, supports_image: true },
    ],
  },
  {
    kind: "codex",
    label: "Codex CLI",
    available: true,
    version: "0.172.0",
    default_model: "gpt-5.6-sol",
    models: [
      { id: "gpt-5.6-sol", label: "GPT-5.6 Sol", context_limit: 272_000, efforts: ["low", "medium", "high"], default_effort: "high", supports_fast: false, supports_image: true },
    ],
  },
  {
    kind: "claude",
    label: "Claude Code",
    available: true,
    version: "2.1.332",
    default_model: "sonnet",
    models: [
      { id: "sonnet", label: "Claude Sonnet", context_limit: 200_000, efforts: ["low", "medium", "high", "xhigh", "max"], default_effort: "high", supports_fast: false, supports_image: true },
      { id: "opus", label: "Claude Opus", context_limit: 200_000, efforts: ["low", "medium", "high", "xhigh", "max"], default_effort: "high", supports_fast: false, supports_image: true },
    ],
  },
];

export const MOCK_DIRS: Record<string, DirEntryInfo[]> = {
  [MOCK_HOME]: [
    { name: "code", path: `${MOCK_HOME}/code`, is_dir: true },
    { name: "docs", path: `${MOCK_HOME}/docs`, is_dir: true },
  ],
  [`${MOCK_HOME}/code`]: [{ name: "MeshAgent", path: MOCK_ROOT, is_dir: true }],
  [MOCK_ROOT]: [],
  [`${MOCK_HOME}/docs`]: [],
};

export function makeMockSession(
  partial: Pick<Session, "id" | "title" | "provider" | "model" | "archived"> & Partial<Session>,
): Session {
  const now = Date.now();
  return {
    effort: "medium",
    fast: false,
    cwd: MOCK_ROOT,
    permission: "auto",
    status: partial.archived ? "archived" : "idle",
    account_id: null,
    external_id: partial.id,
    parent_id: null,
    worktree_branch: null,
    roster_row_id: null,
    context_used: 18400,
    context_limit: 256_000,
    created_at: now - 86_400_000,
    updated_at: now - 300_000,
    ...partial,
  };
}

export function initialMockSessions(): Session[] {
  return [
    makeMockSession({ id: "s-cursor", title: "修复会话流式体验", provider: "cursor", model: "grok-4.7", archived: false }),
    makeMockSession({ id: "s-codex", title: "检查 Rust 并发安全", provider: "codex", model: "gpt-5.6-sol", effort: "high", archived: false }),
    makeMockSession({ id: "s-noproj", title: "随手问个架构问题", provider: "agy", model: "gemini-4-neon", cwd: null, effort: "high", archived: false }),
    makeMockSession({ id: "s-old", title: "已归档的旧实验", provider: "claude", model: "sonnet", archived: true }),
  ];
}

export function seedMockEvents(push: (sessionId: string | null, event: Event) => void) {
  const events: Event[] = [
    { type: "user_message", text: "帮我检查全量测试和流式性能状态", images: [] },
    { type: "turn_started", turn_id: "t-seed" },
    { type: "thinking_delta", text: "先跑一遍 workspace 测试确认四层驱动与网关并发都绿灯，再汇总关键结果。" },
    { type: "text_delta", text: "我先跑一下全量测试确认当前状态。" },
    { type: "tool_started", call_id: "c-seed", name: "shell", input_summary: "cargo test --workspace" },
    { type: "tool_finished", call_id: "c-seed", ok: true, output_summary: "test result: ok. 87 passed; 0 failed" },
    {
      type: "text_delta",
      text: "## 检查完成\n\n全量 **87 项测试** 均已通过，4 家常驻驱动运行稳定。\n\n```rust\npub fn status() -> &'static str {\n    \"all green\"\n}\n```\n\n- ACP 与 JSON-RPC 热进程复用正常\n- **64KB 原文落盘**保留完整工具输出",
    },
    {
      type: "turn_finished",
      turn_id: "t-seed",
      ok: true,
      interrupted: false,
      error: null,
      duration_ms: 4280,
      wait_ms: 0,
      model: "grok-4.7 · medium",
      usage: { input_tokens: 16200, output_tokens: 214, total_tokens: 16414 },
    },
  ];
  for (const event of events) push("s-cursor", event);
}

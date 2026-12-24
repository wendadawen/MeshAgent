// 工具调用语义分类、命令标题清洗与分组摘要：统一三家驱动与历史记录，彻底消除裸露英文 `other`。

import type { IconName } from "./Icon";

export interface ToolKindMeta {
  label: string;
  prompt: string;
  icon: IconName;
}

const GENERIC_TOOL_NAME_RE =
  /^(?:other|tool|mcp|unknown|default|function|call_mcp_tool|call|run|invoke|use)$/i;

const FILLER_PREFIX_RE = /^(?:run|call|invoke|use|execute|mcp|tool)(?:\s+(?:mcp|tool))?\s+/i;

const KINDS: { match: RegExp; label: string; prompt: string; icon: IconName }[] = [
  {
    match: /(?:fetch|webfetch|browser|playwright|navigate|read_url_content)/i,
    label: "浏览器",
    prompt: "◎",
    icon: "globe",
  },
  {
    match: /(?:mesh_team|subagent|swarm|run_workflow|send_message)|^(?:agent|task|team)$/i,
    label: "协作",
    prompt: "◈",
    icon: "branch",
  },
  {
    match: /(?:mesh_bg|schedule|manage_task|background)/i,
    label: "后台",
    prompt: "⏱",
    icon: "server",
  },
  {
    match: /(?:update_steps|todowrite|todoread|task_boundary|enterplanmode|exitplanmode)|^todo$/i,
    label: "计划",
    prompt: "✓",
    icon: "check",
  },
  {
    match: /(?:ask_question|askuserquestion|request_user_input)/i,
    label: "提问",
    prompt: "?",
    icon: "help",
  },
  {
    match:
      /^(?:shell|execute|bash|terminal|command|run_command|command_status|send_command_input|zsh|sh)$/i,
    label: "终端",
    prompt: "$",
    icon: "cpu",
  },
  {
    match:
      /^(?:edit|write|edit_file|write_file|create_file|delete_file|update_file|replace_file_content|multi_replace_file_content|str_replace_editor|multiedit|notebookedit|delete|move|patch|apply_patch|file_change|write_to_file)$/i,
    label: "编辑",
    prompt: "±",
    icon: "compose",
  },
  {
    match:
      /^(?:read|view|cat|ls|read_file|view_file|view_file_outline|view_code_item|list_dir|list_resources|read_resource|notebookread)$/i,
    label: "读取",
    prompt: "›",
    icon: "folder",
  },
  {
    match:
      /^(?:search|grep|glob|websearch|search_web|find|find_by_name|grep_search|toolsearch|ctx_search|ctx_batch)$/i,
    label: "搜索",
    prompt: "⌕",
    icon: "search",
  },
  {
    match: /^(?:skill|load_skill)$/i,
    label: "技能",
    prompt: "✦",
    icon: "spark",
  },
  {
    match: /^(?:mcp[_:-]|call_mcp_tool|mcp$)|^[a-z0-9_-]+:[a-z0-9_.-]+$/i,
    label: "MCP",
    prompt: "⚡",
    icon: "plug",
  },
];

function extractToolHint(input?: string): string {
  if (!input) return "";
  let line = input.trim().split("\n")[0]?.trim() ?? "";
  if (!line) return "";
  line = line.replace(/^`([^`]*)`$/, "$1").trim();
  const stripped = line.replace(FILLER_PREFIX_RE, "").trim();
  const token = stripped.split(/\s+/)[0]?.replace(/^[`"'(:[]+|[`"'):,\]]+$/g, "") ?? "";
  if (/^update\s+steps$/i.test(stripped)) return "update_steps";
  return token;
}

function matchKind(candidate: string): ToolKindMeta | null {
  if (!candidate) return null;
  const hit = KINDS.find((k) => k.match.test(candidate));
  return hit ? { label: hit.label, prompt: hit.prompt, icon: hit.icon } : null;
}

/** 综合工具名与输入摘要识别语义类别，确保新旧记录均归类为简洁中文而不裸露 `other`。 */
export function kindOf(name: string, input?: string): ToolKindMeta {
  const trimmed = name.trim();
  const isGeneric = !trimmed || GENERIC_TOOL_NAME_RE.test(trimmed);
  if (!isGeneric) {
    const direct = matchKind(trimmed);
    if (direct) return direct;
  }
  const hint = extractToolHint(input);
  if (hint) {
    const inferred = matchKind(hint);
    if (inferred) return inferred;
  }
  if (trimmed.toLowerCase() === "mcp") {
    return { label: "MCP", prompt: "⚡", icon: "plug" };
  }
  if (isGeneric) {
    return { label: "工具", prompt: "›", icon: "info" };
  }
  return { label: trimmed, prompt: "›", icon: "info" };
}

function tidyToolToken(token: string): string {
  // 简化 `mcp__server__tool` 与 `mcp_server_tool` 重复前缀，保留核心可读工具名。
  const doubleMatch = /^mcp__([a-z0-9-]+)__(.+)$/i.exec(token);
  if (doubleMatch?.[1] && doubleMatch[2]) {
    const server = doubleMatch[1];
    const tool = doubleMatch[2];
    return tool.toLowerCase().startsWith(`${server.toLowerCase()}_`) ? tool : `${server}:${tool}`;
  }
  const singleMatch = /^mcp_(browser|mesh_team|mesh_bg)_(.+)$/i.exec(token);
  if (singleMatch?.[2]) return singleMatch[2];
  const genericMcp = /^mcp_([a-z0-9-]+)_(.+)$/i.exec(token);
  if (genericMcp?.[1] && genericMcp[2]) {
    const server = genericMcp[1];
    const tool = genericMcp[2];
    return tool.toLowerCase().startsWith(`${server.toLowerCase()}_`) ? tool : `${server}:${tool}`;
  }
  return token;
}

/** 去掉各家标题里与类别重复的英文动词、`Run mcp_*` 噪声、反引号与 `zsh -lc '…' / "…"` 外壳，只留核心命令。 */
export function commandOf(input: string): string {
  let unwrapped = input.trim().replace(/^`([^`]*)`$/s, "$1");
  const shellMatch = /^\/bin\/(?:zsh|bash|sh) -l?c ([\s\S]+)$/.exec(unwrapped);
  if (shellMatch?.[1]) {
    unwrapped = shellMatch[1].trim();
  }
  if (unwrapped.length >= 2 && unwrapped.startsWith("'") && unwrapped.endsWith("'")) {
    unwrapped = unwrapped.slice(1, -1);
  } else if (unwrapped.length >= 2 && unwrapped.startsWith('"') && unwrapped.endsWith('"')) {
    unwrapped = unwrapped.slice(1, -1).replace(/\\"/g, '"');
  }
  const runToolMatch =
    /^(?:Run|Call|Invoke)\s+((?:mcp[_:][a-z0-9_.:-]+|[a-z][a-z0-9-]*_[a-z0-9_-]+)(?::[a-z0-9_.-]+)?)([\s\S]*)$/i.exec(
      unwrapped,
    );
  if (runToolMatch?.[1]) {
    return `${tidyToolToken(runToolMatch[1])}${runToolMatch[2] ?? ""}`;
  }
  const bareMcpMatch = /^(mcp[_:][a-z0-9_.:-]+)([\s\S]*)$/i.exec(unwrapped);
  if (bareMcpMatch?.[1]) {
    return `${tidyToolToken(bareMcpMatch[1])}${bareMcpMatch[2] ?? ""}`;
  }
  const rest = unwrapped.replace(
    /^(?:Read|Edit|Write|Create|Update|Delete|Move|Find|Grep|Search|Fetch)(?:\s+File)?\s+/i,
    "",
  );
  return rest || unwrapped;
}

/** 同一套计数用于进行中的工具组与完成后的整轮摘要。 */
export function toolSummary(
  items: readonly { name: string; input?: string; ok: boolean | null }[],
) {
  const runningCount = items.filter((item) => item.ok === null).length;
  const failedCount = items.filter((item) => item.ok === false).length;
  const doneCount = items.length - runningCount;

  const counts = new Map<string, number>();
  for (const item of items) {
    const label = kindOf(item.name, item.input).label;
    counts.set(label, (counts.get(label) ?? 0) + 1);
  }
  const breakdown = [...counts.entries()].map(([label, n]) => `${label} ×${n}`).join(" · ");

  const title =
    runningCount > 0
      ? `执行中 · 已完成 ${doneCount}/${items.length} 项`
      : failedCount > 0
        ? `已执行 ${items.length} 项 · ${failedCount} 项失败`
        : `已执行 ${items.length} 项操作`;

  return { runningCount, failedCount, title, breakdown };
}

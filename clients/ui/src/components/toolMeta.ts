// 工具调用语义分类、命令标题清洗与分组摘要：统一三家驱动与历史记录，彻底消除裸露英文 `other`。

import { sliceUtf16Safe } from "../lib/format";
import type { IconName } from "./Icon";

interface ToolKindMeta {
  label: string;
  prompt: string;
  icon: IconName;
}

const GENERIC_TOOL_NAME_RE =
  /^(?:other|tool|mcp|unknown|default|function|call_mcp_tool|call|run|invoke|use)$/i;

const FILLER_PREFIX_RE =
  /^(?:(?:run|call|invoke|use|execute|mcp|tool):?(?:\s+(?:mcp|tool):?)?\s+)+/i;

const KINDS: { match: RegExp; label: string; prompt: string; icon: IconName }[] = [
  {
    match: /(?:fetch|webfetch|browser|playwright|navigate|read_url_content|open_browser_url)/i,
    label: "浏览器",
    prompt: "◎",
    icon: "globe",
  },
  {
    match:
      /(?:mesh_team|subagent|swarm|run_workflow|send_message|collab_agent|teamcreate|teamdelete|spawn_agent|close_agent)|^(?:agent|task|team)$/i,
    label: "协作",
    prompt: "◈",
    icon: "branch",
  },
  {
    match:
      /(?:mesh_bg|schedule|manage_task|background|taskoutput|taskstop|task_status|killshell|bashoutput)/i,
    label: "后台",
    prompt: "⏱",
    icon: "server",
  },
  {
    match:
      /(?:update_steps|update_plan|todowrite|todoread|task_boundary|enterplanmode|exitplanmode|taskcreate|taskupdate|tasklist|taskget)|^todo$/i,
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
      /^(?:shell|shell_command|local_shell|exec_command|write_stdin|command_execution|commandexecution|execute|bash|terminal|command|run_command|command_status|send_command_input|read_terminal|zsh|sh)$/i,
    label: "终端",
    prompt: "$",
    icon: "cpu",
  },
  {
    match:
      /^(?:edit|write|edit_file|write_file|create_file|delete_file|update_file|replace_file_content|multi_replace_file_content|str_replace_editor|multiedit|notebookedit|delete|move|patch|apply_patch|file_change|filechange|write_to_file)$/i,
    label: "编辑",
    prompt: "±",
    icon: "compose",
  },
  {
    match:
      /^(?:read|view|cat|ls|read_file|read_file_chunk|view_file|view_file_outline|view_code_item|view_image|list_dir|list_resources|read_resource|list_mcp_resources|read_mcp_resource|notebookread)$/i,
    label: "读取",
    prompt: "›",
    icon: "folder",
  },
  {
    match:
      /^(?:search|grep|glob|rg|websearch|web_search|search_web|find|find_by_name|find_files|grep_search|search_files|list_files|toolsearch|ctx_search|ctx_batch|ctx_index|ctx_execute|ctx_stats|ctx_doctor)$/i,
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
    match: /^(?:mcp[_:-]|call_mcp_tool|mcp_tool_call|mcptoolcall|mcp$)|^[a-z0-9_-]+:[a-z0-9_.-]+$/i,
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
  if (/^update\s+(?:steps|plan)$/i.test(stripped))
    return stripped.toLowerCase().replace(/\s+/, "_");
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
  // 简化 `mcp__server__tool`、`mcp_server_tool` 与 `server:server_tool` 重复前缀，保留核心可读工具名。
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
  const colonMatch = /^([a-z0-9_-]+):(.+)$/i.exec(token);
  if (colonMatch?.[1] && colonMatch[2]) {
    const server = colonMatch[1];
    const tool = colonMatch[2];
    return tool.toLowerCase().startsWith(`${server.toLowerCase()}_`) ? tool : `${server}:${tool}`;
  }
  return token;
}

/** 还原 `zsh -lc` 后的整段参数。命令里同时有两种引号时，它会被拆成多段引号拼接。 */
function unquoteShellArg(raw: string): string {
  let out = "";
  for (let i = 0; i < raw.length; i += 1) {
    const c = raw[i]!;
    if (c === "'") {
      const end = raw.indexOf("'", i + 1);
      if (end < 0) return out + raw.slice(i + 1);
      out += raw.slice(i + 1, end);
      i = end;
    } else if (c === '"') {
      for (i += 1; i < raw.length && raw[i] !== '"'; i += 1) {
        if (raw[i] === "\\" && /["\\$`]/.test(raw[i + 1] ?? "")) i += 1;
        out += raw[i];
      }
    } else if (c === "\\") {
      i += 1;
      out += raw[i] ?? "";
    } else out += c;
  }
  return out;
}

/** 去掉各家标题里与类别重复的英文动词、`MCP:`/`Tool:`/`Run mcp_*` 噪声、反引号与 `zsh -lc` 外壳，只留核心命令。 */
export function commandOf(input: string, kindLabel?: string): string {
  let unwrapped = input.trim().replace(/^`([^`]*)`$/s, "$1");
  const shellMatch = /^\/bin\/(?:zsh|bash|sh) -l?c ([\s\S]+)$/.exec(unwrapped);
  if (shellMatch?.[1]) {
    const arg = shellMatch[1].trim();
    unwrapped = /^['"]/.test(arg) ? unquoteShellArg(arg).trim() : arg;
  } else if (unwrapped.length >= 2 && unwrapped.startsWith("'") && unwrapped.endsWith("'")) {
    unwrapped = unwrapped.slice(1, -1);
  } else if (unwrapped.length >= 2 && unwrapped.startsWith('"') && unwrapped.endsWith('"')) {
    unwrapped = unwrapped.slice(1, -1).replace(/\\"/g, '"');
  }
  const labeledToolMatch = /^(?:MCP|Tool):\s*`?([a-z0-9_.-]+(?::[a-z0-9_.-]+)?)`?([\s\S]*)$/i.exec(
    unwrapped,
  );
  if (labeledToolMatch?.[1]) {
    return `${tidyToolToken(labeledToolMatch[1])}${labeledToolMatch[2] ?? ""}`;
  }
  const runToolMatch =
    /^(?:Run|Call|Invoke)\s+`?((?:mcp[_:][a-z0-9_.:-]+|[a-z][a-z0-9-]*_[a-z0-9_-]+)(?::[a-z0-9_.-]+)?)`?([\s\S]*)$/i.exec(
      unwrapped,
    );
  if (runToolMatch?.[1]) {
    return `${tidyToolToken(runToolMatch[1])}${runToolMatch[2] ?? ""}`;
  }
  const bareMcpMatch = /^(mcp[_:][a-z0-9_.:-]+)([\s\S]*)$/i.exec(unwrapped);
  if (bareMcpMatch?.[1]) {
    return `${tidyToolToken(bareMcpMatch[1])}${bareMcpMatch[2] ?? ""}`;
  }
  // 终端命令与小写 shell 命令（grep / find / read 等）绝不剥离首词；仅剥离非终端卡片的首字母大写冗余英文标题前缀。
  if (kindLabel !== "终端" && !shellMatch) {
    const rest = unwrapped.replace(
      /^(?:(?:Read|Edit|Write|Create|Update|Delete|Move|Find|Grep|Search|Fetch)(?:\s+File)?|File)\s+/,
      "",
    );
    if (rest) return rest;
  }
  return unwrapped;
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

const INLINE_DIFF_MAX_CHARS = 120_000;
const HEAD_SUMMARY_CHARS = 240;
const UNIFIED_HUNK_RE = /^@{2,}\s+(?:-\d+(?:,\d+)?\s+)+\+\d+(?:,\d+)?\s+@{2,}/m;
const DIFF_GIT_HEADER_RE = /^diff --(?:git|cc|combined) /m;
const UNIFIED_OLD_RE = /^--- /m;
const UNIFIED_NEW_RE = /^\+\+\+ /m;

/** 识别适合直接内联渲染结构化 Diff 的工具输出（避免把超长二进制日志塞给 Diff 解析器）。 */
export function extractInlineDiff(kindLabel: string, output: string): string | null {
  if (!output || output.length > INLINE_DIFF_MAX_CHARS) return null;
  if (DIFF_GIT_HEADER_RE.test(output)) return output;
  if (UNIFIED_HUNK_RE.test(output)) {
    if (kindLabel === "编辑") return output;
    if (UNIFIED_OLD_RE.test(output) && UNIFIED_NEW_RE.test(output)) return output;
  }
  return null;
}

export function guessDiffFilePath(command: string): string {
  const firstLine = command.trim().split("\n")[0]?.trim() ?? "";
  if (!firstLine || firstLine.length > 240 || /[\s|;&<>`"'$()]/.test(firstLine)) return "";
  return firstLine.includes("/") || firstLine.includes(".") ? firstLine : "";
}

export function clipHeadSummary(text: string): string {
  const trimmed = text.trimStart();
  const head = sliceUtf16Safe(trimmed, HEAD_SUMMARY_CHARS * 4);
  const flat = head.replace(/\s+/g, " ").trim();
  if (flat.length <= HEAD_SUMMARY_CHARS && trimmed.length <= HEAD_SUMMARY_CHARS * 4) {
    return flat;
  }
  return `${sliceUtf16Safe(flat, HEAD_SUMMARY_CHARS)}…`;
}

export function firstNonEmptyLine(text: string): string {
  let start = 0;
  while (start < text.length) {
    const nl = text.indexOf("\n", start);
    const end = nl === -1 ? text.length : nl;
    const trimmed = text.slice(start, end).trim();
    if (trimmed.length > 0) return trimmed;
    if (nl === -1) break;
    start = nl + 1;
  }
  return "";
}

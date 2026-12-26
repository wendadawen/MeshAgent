// 工作区「任务」标签页纯工具函数：内置进程识别、时间/资源格式化、短进程名提取与进程树层级计算。

import type { BgTaskInfo, SessionProcessEntry } from "../../state/types";

/** MeshAgent 内置基础设施进程特征，默认在进程树中收起。 */
const INTERNAL_PROC_PATTERNS = [
  "mcp-bridge",
  "browser-mcp",
  "bg-mcp",
  "@playwright/mcp",
  "playwright-mcp",
] as const;

const LAUNCHERS = new Set(["node", "nodejs", "npx", "pnpm", "yarn", "bun", "meshagent"]);

function tokenHitsInfra(token: string, pat: string): boolean {
  const lower = token.toLowerCase();
  if (lower === pat || lower.startsWith(`${pat}@`)) return true;
  return lower.split(/[/\\]/).some((part) => part === pat || part.startsWith(`${pat}@`));
}

/** 只把基础设施可执行文件本身收起，避免用户命令里偶然出现同名参数被隐藏。 */
export function isInternalInfraProcess(command: string): boolean {
  const tokens = command.trim().split(/\s+/).filter(Boolean);
  const argv0 = tokens[0];
  if (!argv0) return false;
  const base = argv0.split(/[/\\]/).pop()?.toLowerCase() ?? "";
  const candidates = [argv0];
  if (LAUNCHERS.has(base)) {
    const script = tokens.slice(1).find((tok) => !tok.startsWith("-"));
    if (script) candidates.push(script);
  }
  return candidates.some((token) =>
    INTERNAL_PROC_PATTERNS.some((pat) => tokenHitsInfra(token, pat)),
  );
}

export function cpuText(tenths: number): string {
  return `${(tenths / 10).toFixed(1)}%`;
}

function formatDurationMs(ms: number, ceilSeconds = false): string {
  if (!Number.isFinite(ms)) return "—";
  const secs = Math.max(0, ceilSeconds ? Math.ceil(ms / 1000) : Math.floor(ms / 1000));
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  if (mins < 60) return `${mins}m ${String(rem).padStart(2, "0")}s`;
  const hrs = Math.floor(mins / 60);
  return `${hrs}h ${String(mins % 60).padStart(2, "0")}m`;
}

export function bgTimingText(task: BgTaskInfo, now: number): string {
  if (task.status === "running" && task.kind === "timer" && task.fire_at !== null) {
    if (!Number.isFinite(task.fire_at) || !Number.isFinite(now)) return "—";
    const left = task.fire_at - now;
    return left > 0 ? `剩余 ${formatDurationMs(left, true)}` : "即将唤醒";
  }
  const end = task.finished_at ?? now;
  return formatDurationMs(end - task.started_at);
}

/** 校验并去重合法监听端口（1..65535 的整数）。 */
export function validListeningPorts(ports?: readonly number[]): number[] {
  if (!ports || ports.length === 0) return [];
  const seen = new Set<number>();
  const out: number[] = [];
  for (const port of ports) {
    if (Number.isInteger(port) && port >= 1 && port <= 65535 && !seen.has(port)) {
      seen.add(port);
      out.push(port);
    }
  }
  return out;
}

/** 从完整命令行提取易读短进程名（兼容 macOS 含空格 `.app` 路径）。 */
export function shortProcessName(command: string): string {
  const trimmed = command.trim();
  if (!trimmed) return "进程";
  const appMatch = trimmed.match(/^(\/[^\n]*?\.app\/[^\s]+)/);
  const appPath = appMatch?.[1];
  let bin: string;
  let rest: string;
  if (appMatch && appPath) {
    bin = appPath.split("/").pop() || appPath;
    rest = trimmed.slice(appMatch[0].length).trim();
  } else {
    const idx = trimmed.search(/\s/);
    const first = idx === -1 ? trimmed : trimmed.slice(0, idx);
    bin = first.split("/").pop() || first;
    rest = idx === -1 ? "" : trimmed.slice(idx).trim();
  }
  const next = rest.split(/\s+/)[0] ?? "";
  const sub = next && !next.startsWith("-") ? next.split("/").pop() || "" : "";
  return sub ? `${bin} ${sub}` : bin;
}

/** 按 ppid 计算每个进程在完整列表中的嵌套层级（最多缩进 3 级，防环且不向 memo 写入环污染值）。 */
export function processDepths(
  fullList: SessionProcessEntry[],
  visibleList: SessionProcessEntry[] = fullList,
): Map<number, number> {
  const byPid = new Map(fullList.map((p) => [p.pid, p]));
  const memo = new Map<number, number>();
  const depthOf = (pid: number, seen: Set<number>): { depth: number; cyclic: boolean } => {
    const hit = memo.get(pid);
    if (hit !== undefined) return { depth: hit, cyclic: false };
    if (seen.has(pid)) return { depth: 0, cyclic: true };
    const item = byPid.get(pid);
    if (!item || item.is_root || !byPid.has(item.ppid)) {
      memo.set(pid, 0);
      return { depth: 0, cyclic: false };
    }
    seen.add(pid);
    const parent = depthOf(item.ppid, seen);
    seen.delete(pid);
    const d = parent.cyclic ? 0 : Math.min(3, parent.depth + 1);
    if (!parent.cyclic) memo.set(pid, d);
    return { depth: d, cyclic: parent.cyclic };
  };
  const out = new Map<number, number>();
  for (const p of visibleList) {
    out.set(p.pid, depthOf(p.pid, new Set()).depth);
  }
  return out;
}

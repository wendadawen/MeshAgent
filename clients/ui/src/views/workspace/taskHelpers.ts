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

export function isInternalInfraProcess(command: string): boolean {
  const lower = command.toLowerCase();
  return INTERNAL_PROC_PATTERNS.some((pat) => lower.includes(pat));
}

export function cpuText(tenths: number): string {
  return `${(tenths / 10).toFixed(1)}%`;
}

export function formatDurationMs(ms: number): string {
  const secs = Math.max(0, Math.floor(ms / 1000));
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  if (mins < 60) return `${mins}m ${String(rem).padStart(2, "0")}s`;
  const hrs = Math.floor(mins / 60);
  return `${hrs}h ${String(mins % 60).padStart(2, "0")}m`;
}

export function bgTimingText(task: BgTaskInfo, now: number): string {
  if (task.status === "running" && task.kind === "timer" && task.fire_at !== null) {
    const left = task.fire_at - now;
    return left > 0 ? `剩余 ${formatDurationMs(left)}` : "即将唤醒";
  }
  const end = task.finished_at ?? now;
  return formatDurationMs(end - task.started_at);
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

/** 按 ppid 计算每个进程在当前列表中的嵌套层级（最多缩进 3 级）。 */
export function processDepths(list: SessionProcessEntry[]): Map<number, number> {
  const byPid = new Map(list.map((p) => [p.pid, p]));
  const memo = new Map<number, number>();
  const depthOf = (pid: number, seen = new Set<number>()): number => {
    const hit = memo.get(pid);
    if (hit !== undefined) return hit;
    const item = byPid.get(pid);
    if (!item || item.is_root || seen.has(pid) || !byPid.has(item.ppid)) {
      memo.set(pid, 0);
      return 0;
    }
    seen.add(pid);
    const d = Math.min(3, depthOf(item.ppid, seen) + 1);
    memo.set(pid, d);
    return d;
  };
  for (const p of list) depthOf(p.pid);
  return memo;
}

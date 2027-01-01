// 后台任务单行展示卡片、展开日志面板与任务/进程树纯辅助工具（内聚合并减少碎片文件）。

import { memo, useEffect, useMemo, useRef, useState } from "react";
import { FilterInput, filterLogLines } from "../../components/FilterInput";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { errorLine } from "../../state/errors";
import type { BgTaskInfo, SessionProcessEntry } from "../../state/types";
import { readBgTaskLog } from "../../state/workspace";
import styles from "./TasksTab.module.css";

const INTERNAL_PROC_PATTERNS = [
  "mcp-bridge",
  "browser-mcp",
  "bg-mcp",
  "@playwright/mcp",
  "playwright-mcp",
] as const;

const LAUNCHERS = new Set(["node", "nodejs", "npx", "pnpm", "yarn", "bun", "meshagent"]);
const LOG_POLL_INTERVAL_MS = 2000;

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

/** 每个展开的任务独占日志状态；按任务稳定字段与刷新信号触发读取，轮询与补读串行。 */
export function TaskLog({
  task,
  active = true,
  syncTick = 0,
}: {
  task: BgTaskInfo & { owner: string };
  active?: boolean;
  syncTick?: number;
}) {
  const { owner, id, status, finished_at: finishedAt, exit_code: exitCode } = task;
  const [log, setLog] = useState({ text: "", truncated: false });
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [logFilter, setLogFilter] = useState("");
  const inFlight = useRef<Promise<void> | null>(null);
  const filteredLog = useMemo(() => filterLogLines(log.text, logFilter), [log.text, logFilter]);

  useEffect(() => {
    setLog({ text: "", truncated: false });
    setError(null);
    setLoading(true);
  }, [owner, id]);

  useEffect(() => {
    if (!active) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const read = async () => {
      try {
        const res = await readBgTaskLog(owner, id);
        if (!disposed) {
          setError(null);
          setLog((prev) =>
            prev.text === res.log && prev.truncated === res.truncated
              ? prev
              : { text: res.log, truncated: res.truncated },
          );
        }
      } catch (err) {
        if (!disposed) {
          const detail = errorLine(err);
          setError(detail ? `日志读取失败：${detail}` : "日志读取失败，请点击刷新重试");
        }
      } finally {
        if (!disposed) {
          setLoading(false);
          if (status === "running") timer = setTimeout(schedule, LOG_POLL_INTERVAL_MS);
        }
      }
    };
    const schedule = () => {
      const next = () => (disposed ? undefined : read());
      const pending = inFlight.current ? inFlight.current.then(next) : read();
      inFlight.current = pending;
      void pending.then(() => {
        if (inFlight.current === pending) inFlight.current = null;
      });
    };
    schedule();
    return () => {
      disposed = true;
      clearTimeout(timer);
    };
  }, [active, owner, id, status, finishedAt, exitCode, syncTick, refresh]);

  return (
    <div className={styles.logBox}>
      <div className={styles.logBar}>
        <span className={styles.logMeta}>
          {loading ? "读取日志中…" : log.truncated ? "尾部日志" : "日志"}
          {filteredLog.active ? ` · 匹配 ${filteredLog.matched} / ${filteredLog.total} 行` : ""}
        </span>
        <IconButton
          size="sm"
          title="刷新日志"
          aria-label="刷新日志"
          disabled={loading}
          onClick={() => {
            setLoading(true);
            setRefresh((n) => n + 1);
          }}
        >
          <Icon name="refresh" size={14} />
        </IconButton>
      </div>
      <FilterInput
        variant="compact"
        value={logFilter}
        placeholder="筛选日志…"
        ariaLabel="筛选后台任务日志"
        clearLabel="清空筛选"
        onChange={setLogFilter}
      />
      {error && log.text ? (
        <div className={styles.statusErr} role="alert">
          刷新失败：{error}
        </div>
      ) : null}
      <pre className={styles.logPre}>
        {error && !log.text
          ? error
          : !log.text
            ? "暂无输出"
            : filteredLog.active && filteredLog.matched === 0
              ? "无匹配日志行"
              : filteredLog.text}
      </pre>
    </div>
  );
}

export type OwnedBgTask = BgTaskInfo & { owner: string; key: string };

function bgStatusMeta(task: BgTaskInfo): {
  label: string;
  dotCls: string | undefined;
  err?: boolean;
} {
  if (task.status === "pending") return { label: "待送达", dotCls: styles.dotTimer };
  if (task.status === "running") {
    return task.kind === "timer"
      ? { label: "定时中", dotCls: styles.dotTimer }
      : { label: "运行中", dotCls: styles.dotRunning };
  }
  if (task.status === "completed") return { label: "已完成", dotCls: styles.dotDone };
  if (task.status === "failed") return { label: "失败", dotCls: styles.dotFailed, err: true };
  return { label: "已停止", dotCls: styles.dotStopped };
}

export const TaskItemRow = memo(function TaskItemRow(props: {
  task: OwnedBgTask;
  now: number;
  active: boolean;
  connected: boolean;
  readOnly?: boolean;
  ownerLabel: string | null;
  logOpen: boolean;
  logSyncTick: number;
  confirmArmed: boolean;
  stopBusy: boolean;
  onToggleLog: (taskKey: string) => void;
  onStopClick: (task: OwnedBgTask) => void;
}) {
  const {
    task,
    now,
    active,
    connected,
    readOnly = false,
    ownerLabel,
    logOpen,
    logSyncTick,
    confirmArmed,
    stopBusy,
    onToggleLog,
    onStopClick,
  } = props;
  const status = bgStatusMeta(task);
  const isRunning = task.status === "running" || task.status === "pending";
  const stopLabel = task.kind === "timer" ? "取消" : "停止";

  return (
    <div className={styles.taskItem}>
      <div className={styles.taskRow}>
        <span
          className={[styles.dot, status.dotCls].filter(Boolean).join(" ")}
          aria-hidden="true"
        />
        <span className={styles.taskName} title={task.command}>
          {task.name}
        </span>
        <span className={styles.taskTime}>{bgTimingText(task, now)}</span>
        <div className={styles.actions}>
          {task.kind === "command" ? (
            <button
              type="button"
              className={logOpen ? `${styles.actionBtn} ${styles.actionBtnOn}` : styles.actionBtn}
              disabled={!connected}
              onClick={() => onToggleLog(task.key)}
            >
              {logOpen ? "收起" : "日志"}
            </button>
          ) : null}
          {isRunning ? (
            <button
              type="button"
              className={
                confirmArmed ? `${styles.actionBtn} ${styles.actionDanger}` : styles.actionBtn
              }
              disabled={!connected || readOnly || stopBusy}
              onClick={() => onStopClick(task)}
            >
              {stopBusy ? "处理中…" : confirmArmed ? `确认${stopLabel}` : stopLabel}
            </button>
          ) : null}
        </div>
      </div>
      <div className={styles.taskSub}>
        {ownerLabel ? <span className={styles.owner}>{ownerLabel}</span> : null}
        <span className={status.err ? styles.statusErr : styles.statusText}>{status.label}</span>
        {task.exit_code !== null && task.exit_code !== 0 ? (
          <span className={styles.statusErr}>退出 {task.exit_code}</span>
        ) : null}
        <span className={styles.cmdSnippet} title={task.command}>
          {task.command}
        </span>
      </div>
      {logOpen ? <TaskLog task={task} active={active} syncTick={logSyncTick} /> : null}
    </div>
  );
});

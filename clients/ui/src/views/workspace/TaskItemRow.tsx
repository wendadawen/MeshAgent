// 后台任务单行、展开后的命令与日志、任务/进程树纯辅助工具（内聚合并减少碎片文件）。

import { memo, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { relCompact } from "../../lib/format";
import type { BgTaskInfo, SessionProcessEntry } from "../../state/types";
import { readBgTaskLog } from "../../state/workspace";
import { paneErrorText, PaneError } from "./fileReviewHelpers";
import styles from "./TasksTab.module.css";

/** 离底部这么近就算在看最新日志，继续跟随。 */
const BOTTOM_EPSILON = 36;

const INTERNAL_PROC_PATTERNS = [
  "mcp-bridge",
  "browser-mcp",
  "bg-mcp",
  "@playwright/mcp",
  "playwright-mcp",
] as const;

const LAUNCHERS = new Set(["node", "nodejs", "npx", "pnpm", "yarn", "bun", "meshagent"]);
const BROWSER_CLI = "/@playwright/mcp/cli.js";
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
  // 内置浏览器实际以 `node [-e 适配脚本] …/@playwright/mcp/cli.js` 启动，入口不一定紧跟在 node 后面。
  if (LAUNCHERS.has(base) && tokens.some((tok) => tok.endsWith(BROWSER_CLI))) return true;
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
  if (mins < 60) return `${mins}m${String(rem).padStart(2, "0")}s`;
  const hrs = Math.floor(mins / 60);
  return `${hrs}h${String(mins % 60).padStart(2, "0")}m`;
}

export function bgTimingText(task: BgTaskInfo, now: number): string {
  if (task.status === "running" && task.kind === "timer" && task.fire_at !== null) {
    if (!Number.isFinite(task.fire_at) || !Number.isFinite(now)) return "—";
    const left = task.fire_at - now;
    return left > 0 ? `剩余 ${formatDurationMs(left, true)}` : "即将唤醒";
  }
  if (task.status === "running" || task.status === "pending") {
    const end = task.finished_at ?? now;
    return formatDurationMs(end - task.started_at);
  }
  const dur =
    task.finished_at !== null &&
    Number.isFinite(task.finished_at) &&
    Number.isFinite(task.started_at)
      ? formatDurationMs(task.finished_at - task.started_at)
      : null;
  const rel =
    task.finished_at !== null &&
    Number.isFinite(task.finished_at) &&
    Number.isFinite(now) &&
    now > 0
      ? relCompact(task.finished_at, now)
      : null;
  const ago = rel && rel !== "—" ? `${rel} 前` : null;
  return [dur, ago].filter(Boolean).join(" · ");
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

/** 展开任务的日志：打开停在最底部并跟随，往上滑就不动；轮询与补读串行。 */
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
  // null：尚未读到日志。
  const [log, setLog] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [retryTick, setRetryTick] = useState(0);
  const inFlight = useRef<Promise<void> | null>(null);
  const preRef = useRef<HTMLPreElement>(null);
  const followRef = useRef(true);
  const latestRef = useRef("");

  useEffect(() => {
    if (!active) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const read = async () => {
      try {
        const res = await readBgTaskLog(owner, id);
        if (!disposed) {
          setError(null);
          latestRef.current = res.log;
          // 长日志只返回末尾一段，开头被裁掉时换上去会让正在看的行移位，回到底部再换。
          setLog((prev) =>
            followRef.current || prev === null || res.log.startsWith(prev) ? res.log : prev,
          );
        }
      } catch (err) {
        if (!disposed) setError(`日志读取失败：${paneErrorText(err)}`);
      } finally {
        if (!disposed && status === "running") {
          timer = setTimeout(schedule, LOG_POLL_INTERVAL_MS);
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
  }, [active, owner, id, status, finishedAt, exitCode, syncTick, retryTick]);

  useLayoutEffect(() => {
    const el = preRef.current;
    if (el && followRef.current) el.scrollTop = el.scrollHeight;
  }, [log, active]);

  const onScroll = () => {
    const el = preRef.current;
    if (!el) return;
    followRef.current = el.scrollHeight - el.scrollTop - el.clientHeight <= BOTTOM_EPSILON;
    if (followRef.current && log !== null) setLog(latestRef.current);
  };

  // 运行中的任务会自己接着轮询，结束了的只能手动再读。
  const retry =
    status === "running"
      ? undefined
      : () => {
          setError(null);
          setRetryTick((t) => t + 1);
        };

  return (
    <>
      {error ? <PaneError text={error} onRetry={retry} /> : null}
      {error && !log ? null : (
        <pre ref={preRef} className={styles.logPre} onScroll={onScroll}>
          {log ? log : log === null ? "读取中…" : "暂无输出"}
        </pre>
      )}
    </>
  );
}

export type OwnedBgTask = BgTaskInfo & { owner: string; key: string };

function bgStatusMeta(task: BgTaskInfo): { label: string; dotCls: string | undefined } {
  if (task.status === "pending") return { label: "待送达", dotCls: styles.dotTimer };
  if (task.status === "running") {
    return task.kind === "timer"
      ? { label: "定时中", dotCls: styles.dotTimer }
      : { label: "运行中", dotCls: styles.dotRunning };
  }
  if (task.status === "completed") return { label: "已完成", dotCls: styles.dotDone };
  if (task.status === "failed") return { label: "失败", dotCls: styles.dotFailed };
  return { label: "已停止", dotCls: styles.dotStopped };
}

export const TaskItemRow = memo(function TaskItemRow(props: {
  task: OwnedBgTask;
  now: number;
  active: boolean;
  connected: boolean;
  readOnly?: boolean;
  ownerLabel: string | null;
  open: boolean;
  logSyncTick: number;
  confirmArmed: boolean;
  stopBusy: boolean;
  onToggle: (taskKey: string) => void;
  onStopClick: (task: OwnedBgTask) => void;
}) {
  const {
    task,
    now,
    active,
    connected,
    readOnly = false,
    ownerLabel,
    open,
    logSyncTick,
    confirmArmed,
    stopBusy,
    onToggle,
    onStopClick,
  } = props;
  const status = bgStatusMeta(task);
  const isRunning = task.status === "running" || task.status === "pending";
  const stopLabel = task.kind === "timer" ? "取消" : "停止";
  const timing = bgTimingText(task, now);

  return (
    <div className={styles.taskItem}>
      <div className={styles.taskRow}>
        <button
          type="button"
          className={styles.taskMain}
          aria-expanded={open}
          onClick={() => onToggle(task.key)}
        >
          <span
            className={[styles.dot, status.dotCls].filter(Boolean).join(" ")}
            role="img"
            aria-label={status.label}
          />
          <span className={styles.taskName} title={task.command}>
            {task.name}
          </span>
          {ownerLabel ? <span className={styles.owner}>{ownerLabel}</span> : null}
          {task.status === "pending" ? (
            <span className={styles.statusText}>{status.label}</span>
          ) : null}
          {task.status === "failed" ? (
            <span className={styles.statusErr}>
              {task.exit_code ? `退出 ${task.exit_code}` : status.label}
            </span>
          ) : null}
          {timing ? <span className={styles.taskTime}>{timing}</span> : null}
        </button>
        {isRunning ? (
          <button
            type="button"
            className={confirmArmed ? `${styles.stopBtn} ${styles.actionDanger}` : styles.stopBtn}
            title={stopLabel}
            aria-label={confirmArmed ? `确认${stopLabel}` : stopLabel}
            disabled={!connected || readOnly || stopBusy}
            onClick={() => onStopClick(task)}
          >
            {stopBusy ? "处理中…" : confirmArmed ? stopLabel : <Icon name="stop" size={18} />}
          </button>
        ) : null}
      </div>
      {open ? (
        <div className={styles.taskDetail}>
          <div className={styles.taskCmd}>{task.command}</div>
          {task.kind === "command" ? (
            <TaskLog task={task} active={active} syncTick={logSyncTick} />
          ) : null}
        </div>
      ) : null}
    </div>
  );
});

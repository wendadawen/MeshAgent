// 工作区「任务」标签页：统一展示 Hub 托管后台任务/定时器与会话真实 OS 进程树，支持日志查看与安全停止。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTaskOwnerIds } from "../../state/selectors";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { isComposing } from "../../components/keys";
import { reportError } from "../../state/errors";
import { memorySize, titleOf } from "../../state/format";
import { useMesh } from "../../state/store";
import type { BgTaskInfo, Session, SessionProcessEntry } from "../../state/types";
import {
  killSessionProcess,
  listBgTasks,
  listSessionProcessTree,
  onWorkspaceEvent,
  readBgTaskLog,
  stopBgTask,
} from "../../state/workspace";
import { useConfirmAction } from "../hooks";
import styles from "./TasksTab.module.css";

function cpuText(tenths: number): string {
  return `${(tenths / 10).toFixed(1)}%`;
}

function formatDurationMs(ms: number): string {
  const secs = Math.max(0, Math.floor(ms / 1000));
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  if (mins < 60) return `${mins}m ${String(rem).padStart(2, "0")}s`;
  const hrs = Math.floor(mins / 60);
  return `${hrs}h ${String(mins % 60).padStart(2, "0")}m`;
}

function bgStatusMeta(task: BgTaskInfo): { label: string; cls: string | undefined } {
  if (task.status === "running") {
    return task.kind === "timer"
      ? { label: "定时中", cls: styles.badgeTimer }
      : { label: "运行中", cls: styles.badgeRunning };
  }
  if (task.status === "completed") return { label: "已完成", cls: styles.badgeDone };
  if (task.status === "failed") return { label: "失败", cls: styles.badgeFailed };
  return { label: "已停止", cls: styles.badgeStopped };
}

function bgTimingText(task: BgTaskInfo, now: number): string {
  if (task.status === "running" && task.kind === "timer" && task.fire_at !== null) {
    const left = task.fire_at - now;
    return left > 0 ? `剩余 ${formatDurationMs(left)}` : "即将唤醒";
  }
  const end = task.finished_at ?? now;
  const elapsed = formatDurationMs(end - task.started_at);
  return task.status === "running" ? `已运行 ${elapsed}` : `耗时 ${elapsed}`;
}

/** 从完整命令行提取易读短进程名（兼容 macOS 含空格 `.app` 路径）。 */
function shortProcessName(command: string): string {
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
function processDepths(list: SessionProcessEntry[]): Map<number, number> {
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

type Task = BgTaskInfo & { owner: string; key: string };

/** 主会话只汇总直接子会话。所有后续日志与取消仍发往任务的原始会话。 */
export function TasksTab(props: { session: Session }) {
  const { session } = props;
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const connected = useMesh((s) => s.connection.state === "connected");
  const [list, setList] = useState<SessionProcessEntry[]>([]);
  const [bgTasks, setBgTasks] = useState<Task[]>([]);
  const [treeOpen, setTreeOpen] = useState(false);
  const owners = useTaskOwnerIds(session.id);
  const sessions = useMesh((s) => s.sessions);
  const loadTasks = useCallback(async () => {
    const groups = await Promise.allSettled(
      owners.map(async (owner) => {
        const tasks = await listBgTasks(owner);
        return tasks.map((task) => ({ ...task, owner, key: `${owner}:${task.id}` }));
      }),
    );
    const items: Task[] = [];
    for (const group of groups) {
      if (group.status === "fulfilled") items.push(...group.value);
      else if (mountedRef.current) reportError(group.reason);
    }
    return items.sort(
      (a, b) =>
        Number(b.status === "running") - Number(a.status === "running") ||
        b.started_at - a.started_at,
    );
  }, [owners]);
  const [loading, setLoading] = useState(false);
  const [killingPid, setKillingPid] = useState<number | null>(null);
  const [stoppingTaskId, setStoppingTaskId] = useState<string | null>(null);
  const [expandedLog, setExpandedLog] = useState<Task | null>(null);
  const [logText, setLogText] = useState<string>("");
  const [logTruncated, setLogTruncated] = useState(false);
  const [logLoading, setLogLoading] = useState(false);
  const [logFilter, setLogFilter] = useState("");
  const [now, setNow] = useState(() => Date.now());
  const killConfirm = useConfirmAction();
  const mountedRef = useRef(true);
  const reqRef = useRef(0);
  const logReqRef = useRef(0);
  const expandedRef = useRef<Task | null>(null);

  expandedRef.current = expandedLog;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadLog = useCallback(
    async (task: Task) => {
      if (!connected) return;
      const seq = (logReqRef.current += 1);
      setLogLoading(true);
      try {
        const res = await readBgTaskLog(task.owner, task.id);
        if (
          mountedRef.current &&
          logReqRef.current === seq &&
          expandedRef.current?.key === task.key
        ) {
          setLogText(res.log);
          setLogTruncated(res.truncated);
        }
      } catch (err) {
        if (mountedRef.current && logReqRef.current === seq) reportError(err);
      } finally {
        if (mountedRef.current && logReqRef.current === seq) setLogLoading(false);
      }
    },
    [session.id, connected],
  );

  const refresh = useCallback(async () => {
    if (!connected) return;
    const seq = ++reqRef.current;
    setLoading(true);
    try {
      const items = await loadTasks();
      if (!mountedRef.current || reqRef.current !== seq) return;
      setBgTasks(items);
      const current = expandedRef.current;
      if (current && items.some((t) => t.key === current.key)) void loadLog(current);
      else if (current) setExpandedLog(null);
    } finally {
      if (mountedRef.current && reqRef.current === seq) setLoading(false);
    }
  }, [connected, loadTasks, loadLog]);

  const refreshTree = useCallback(async () => {
    if (!treeOpen || !connected) return;
    try {
      const processes = await listSessionProcessTree(session.id);
      if (mountedRef.current) setList(processes);
    } catch (err) {
      if (mountedRef.current) reportError(err);
    }
  }, [session.id, connected, treeOpen]);
  useEffect(() => {
    void refreshTree();
  }, [refreshTree]);
  useEffect(() => {
    void refresh();
    if (!connected) return;
    const off = onWorkspaceEvent((env) => {
      if (
        env.session_id &&
        owners.includes(env.session_id) &&
        env.event.type === "bg_tasks_changed"
      )
        void refresh();
    });
    return () => {
      off();
      reqRef.current += 1;
      logReqRef.current += 1;
    };
  }, [connected, owners, refresh]);

  const runningBgCount = bgTasks.filter((t) => t.status === "running").length;

  useEffect(() => {
    if (runningBgCount === 0) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [runningBgCount]);

  const handleKill = async (pid: number) => {
    setKillingPid(pid);
    try {
      await killSessionProcess(session.id, pid);
      await refreshTree();
    } catch (err) {
      reportError(err);
    } finally {
      if (mountedRef.current) setKillingPid(null);
    }
  };

  const handleStopBg = async (task: Task) => {
    setStoppingTaskId(task.key);
    try {
      await stopBgTask(task.owner, task.id);
      await refresh();
    } catch (err) {
      reportError(err);
    } finally {
      if (mountedRef.current) setStoppingTaskId(null);
    }
  };

  const toggleLog = (task: Task) => {
    if (expandedLog?.key === task.key) {
      expandedRef.current = null;
      logReqRef.current += 1;
      setExpandedLog(null);
      setLogLoading(false);
      setLogFilter("");
      return;
    }
    expandedRef.current = task;
    setExpandedLog(task);
    setLogText("");
    setLogTruncated(false);
    setLogFilter("");
    void loadLog(task);
  };

  const filteredLog = useMemo(() => {
    const tokens = logFilter.trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (tokens.length === 0 || !logText) {
      return { active: false, text: logText, matched: 0, total: 0 };
    }
    const lines = logText.split("\n");
    const kept = lines.filter((line) => {
      const lower = line.toLowerCase();
      return tokens.every((tok) => lower.includes(tok));
    });
    return { active: true, text: kept.join("\n"), matched: kept.length, total: lines.length };
  }, [logText, logFilter]);

  const summaryParts: string[] = [];
  if (runningBgCount > 0) summaryParts.push(`${runningBgCount} 个后台任务`);
  if (treeOpen && list.length > 0) summaryParts.push(`${list.length} 个进程`);
  const summaryText = summaryParts.length > 0 ? summaryParts.join(" · ") : "任务与定时器";

  return (
    <div className={styles.root}>
      <div className={styles.header}>
        <span className={styles.summary}>{summaryText}</span>
        <IconButton
          title="刷新"
          disabled={loading || !connected}
          onClick={() => {
            void refresh();
            void refreshTree();
          }}
        >
          <Icon name="refresh" size={14} />
        </IconButton>
      </div>

      <div className={styles.list}>
        {bgTasks.length > 0 ? (
          <div className={styles.section}>
            <div className={styles.sectionTitle}>托管后台任务（{bgTasks.length}）</div>
            {bgTasks.map((task) => {
              const badge = bgStatusMeta(task);
              const stopKey = `bg:${task.key}`;
              const armed = killConfirm.armed === stopKey;
              const isOpen = expandedLog?.key === task.key;
              const isRunning = task.status === "running";
              const stopLabel = task.kind === "timer" ? "取消" : "停止";
              return (
                <div key={task.key} className={styles.row}>
                  <div className={styles.rowTop}>
                    <span className={[styles.badge, badge.cls].filter(Boolean).join(" ")}>
                      {badge.label}
                    </span>
                    <span className={styles.procName} title={task.name}>
                      {task.name}
                    </span>
                    <div className={styles.actions}>
                      {task.kind === "command" ? (
                        <Button size="xs" onClick={() => toggleLog(task)}>
                          {isOpen ? "收起日志" : "日志"}
                        </Button>
                      ) : null}
                      {isRunning && isAdmin ? (
                        <Button
                          size="xs"
                          variant={armed ? "danger" : undefined}
                          disabled={stoppingTaskId === task.key}
                          onClick={() =>
                            killConfirm.trigger(stopKey, () => void handleStopBg(task))
                          }
                        >
                          {stoppingTaskId === task.key
                            ? "处理中…"
                            : armed
                              ? `确认${stopLabel}`
                              : stopLabel}
                        </Button>
                      ) : null}
                    </div>
                  </div>
                  <div className={styles.statsRow}>
                    {owners.length > 1 ? (
                      <span className={styles.stat}>
                        {task.owner === session.id
                          ? "本会话"
                          : titleOf(sessions.find((s) => s.id === task.owner))}
                      </span>
                    ) : null}
                    <span className={styles.pid}>{task.id}</span>
                    {task.pid !== null ? <span className={styles.stat}>PID {task.pid}</span> : null}
                    <span className={styles.stat}>{bgTimingText(task, now)}</span>
                    {task.exit_code !== null ? (
                      <span className={styles.stat}>退出码 {task.exit_code}</span>
                    ) : null}
                  </div>
                  <div className={styles.cmd}>{task.command}</div>
                  {!isOpen && task.log_preview ? (
                    <div className={styles.logPreview}>{task.log_preview}</div>
                  ) : null}
                  {isOpen ? (
                    <div className={styles.logBox}>
                      <div className={styles.logBar}>
                        <span className={styles.logMeta}>
                          {logLoading
                            ? "读取日志中…"
                            : logTruncated
                              ? "尾部日志（已截断）"
                              : "输出日志"}
                          {filteredLog.active
                            ? ` · 匹配 ${filteredLog.matched} / ${filteredLog.total} 行`
                            : ""}
                        </span>
                        <Button size="xs" disabled={logLoading} onClick={() => void loadLog(task)}>
                          刷新
                        </Button>
                      </div>
                      <div className={styles.logFilter}>
                        <Icon name="search" size={12} />
                        <input
                          type="text"
                          value={logFilter}
                          placeholder="筛选日志…"
                          aria-label="筛选后台任务日志"
                          onChange={(e) => setLogFilter(e.target.value)}
                          onKeyDown={(e) => {
                            if (e.key === "Escape" && !isComposing(e) && logFilter) {
                              e.preventDefault();
                              e.stopPropagation();
                              setLogFilter("");
                            }
                          }}
                        />
                        {logFilter ? (
                          <button
                            type="button"
                            className={styles.logFilterClear}
                            aria-label="清空筛选"
                            onClick={() => setLogFilter("")}
                          >
                            <Icon name="x" size={11} />
                          </button>
                        ) : null}
                      </div>
                      <pre className={styles.logPre}>
                        {!logText
                          ? "（暂无输出）"
                          : filteredLog.active && filteredLog.matched === 0
                            ? "（无匹配日志行）"
                            : filteredLog.text}
                      </pre>
                    </div>
                  ) : null}
                </div>
              );
            })}
          </div>
        ) : null}

        {!loading && !bgTasks.length ? (
          <div className={styles.empty}>暂无后台任务或定时器</div>
        ) : null}
        <div className={styles.section}>
          <button
            type="button"
            aria-expanded={treeOpen}
            onClick={() => setTreeOpen((v) => !v)}
            className={styles.treeToggle}
          >
            <Icon name={treeOpen ? "chevD" : "chevR"} size={14} />
            会话进程树
          </button>
          {!treeOpen ? null : loading && list.length === 0 ? (
            <div className={styles.empty}>正在扫描…</div>
          ) : list.length === 0 ? (
            <div className={styles.empty}>暂无活跃进程</div>
          ) : (
            (() => {
              const depths = processDepths(list);
              return list.map((p) => {
                const key = String(p.pid);
                const armed = killConfirm.armed === key;
                const depth = depths.get(p.pid) ?? 0;
                const depthCls =
                  depth >= 2 ? styles.grandChildRow : depth === 1 ? styles.childRow : "";
                return (
                  <div key={p.pid} className={depthCls ? `${styles.row} ${depthCls}` : styles.row}>
                    <div className={styles.rowTop}>
                      <span className={styles.procName}>{shortProcessName(p.command)}</span>
                      {!p.is_root && isAdmin ? (
                        <Button
                          size="xs"
                          variant={armed ? "danger" : undefined}
                          disabled={killingPid === p.pid}
                          onClick={() => killConfirm.trigger(key, () => void handleKill(p.pid))}
                        >
                          {killingPid === p.pid ? "终止中…" : armed ? "确认终止" : "终止"}
                        </Button>
                      ) : null}
                    </div>
                    <div className={styles.statsRow}>
                      <span className={styles.pid}>PID {p.pid}</span>
                      <span className={styles.stat}>CPU {cpuText(p.cpu_percent_tenths)}</span>
                      <span className={styles.stat}>{memorySize(p.memory_bytes)}</span>
                      <span className={styles.stat}>{p.elapsed}</span>
                    </div>
                    <div className={styles.cmd}>{p.command}</div>
                  </div>
                );
              });
            })()
          )}
        </div>
      </div>
    </div>
  );
}

// 工作区「任务」标签页：精简列表展示 Hub 托管后台任务/定时器与可折叠会话进程树，默认隐藏内置基础设施进程。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { reportError } from "../../state/errors";
import { memorySize, titleOf } from "../../state/format";
import { useTaskOwnerIds } from "../../state/selectors";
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
import { useConfirmAction, useNow } from "../hooks";
import { FilterInput, filterLogLines } from "./FilterInput";
import {
  bgTimingText,
  cpuText,
  isInternalInfraProcess,
  processDepths,
  shortProcessName,
} from "./taskHelpers";
import styles from "./TasksTab.module.css";

function bgStatusMeta(task: BgTaskInfo): {
  label: string;
  dotCls: string | undefined;
  err?: boolean;
} {
  if (task.status === "running") {
    return task.kind === "timer"
      ? { label: "定时中", dotCls: styles.dotTimer }
      : { label: "运行中", dotCls: styles.dotRunning };
  }
  if (task.status === "completed") return { label: "已完成", dotCls: styles.dotDone };
  if (task.status === "failed") return { label: "失败", dotCls: styles.dotFailed, err: true };
  return { label: "已停止", dotCls: styles.dotStopped };
}

type Task = BgTaskInfo & { owner: string; key: string };
type LogState = { task: Task; text: string; truncated: boolean; loading: boolean; filter: string };

const LOG_POLL_INTERVAL_MS = 2000;
const taskKey = (owner: string, id: string) => `${owner}\0${id}`;
const procKeyOf = (pid: number) => `proc:${pid}`;
const emptyLog = (task: Task): LogState => ({
  task,
  text: "",
  truncated: false,
  loading: false,
  filter: "",
});

/** 外壳按 Hub、会话与连接态设 key，切换时由 React 卸载重挂，天然丢弃跨作用域局部状态。 */
export function TasksTab(props: { session: Session }) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const scopeKey = `${hubId ?? ""}\0${props.session.id}\0${connected ? "1" : "0"}`;
  return <TasksPane key={scopeKey} session={props.session} connected={connected} />;
}

/** 主会话只汇总直接子会话。所有后续日志与取消仍发往任务的原始会话。 */
function TasksPane(props: { session: Session; connected: boolean }) {
  const { session, connected } = props;
  const owners = useTaskOwnerIds(session.id);
  const sessions = useMesh((s) => s.sessions);
  const [bgTasks, setBgTasks] = useState<Task[]>([]);
  const [list, setList] = useState<SessionProcessEntry[]>([]);
  const [treeOpen, setTreeOpen] = useState(false);
  const [showInternal, setShowInternal] = useState(false);
  const [expandedPids, setExpandedPids] = useState<number[]>([]);
  const [loading, setLoading] = useState(false);
  const [treeLoading, setTreeLoading] = useState(false);
  const [busyKeys, setBusyKeys] = useState<string[]>([]);
  const [logState, setLogState] = useState<LogState | null>(null);
  const {
    armed: confirmArmed,
    trigger: triggerConfirm,
    disarm: disarmConfirm,
  } = useConfirmAction();

  const runningBgCount = bgTasks.filter((t) => t.status === "running").length;
  const now = useNow(runningBgCount > 0 ? 1000 : null);

  const mountedRef = useRef(true);
  const seqRef = useRef({ tasks: 0, log: 0, tree: 0 });
  const logInFlightKeyRef = useRef<string | null>(null);
  const liveRef = useRef({
    log: logState,
    owners,
    confirmArmed,
    refresh: async () => undefined as void,
    refreshTree: async () => undefined as void,
  });
  liveRef.current.log = logState;
  liveRef.current.owners = owners;
  liveRef.current.confirmArmed = confirmArmed;

  const disarmMissing = useCallback(
    (prefix: string, keep: boolean) => {
      if (liveRef.current.confirmArmed?.startsWith(prefix) && !keep) disarmConfirm();
    },
    [disarmConfirm],
  );

  const closeLog = useCallback(() => {
    liveRef.current.log = null;
    logInFlightKeyRef.current = null;
    seqRef.current.log += 1;
    setLogState(null);
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      logInFlightKeyRef.current = null;
      seqRef.current.tasks += 1;
      seqRef.current.log += 1;
      seqRef.current.tree += 1;
    };
  }, []);

  const loadLog = useCallback(
    async (task: Pick<Task, "owner" | "id" | "key">, silent = false) => {
      const seq = (seqRef.current.log += 1);
      if (!connected) return;
      logInFlightKeyRef.current = task.key;
      if (!silent) setLogState((p) => (p ? { ...p, loading: true } : p));
      try {
        const res = await readBgTaskLog(task.owner, task.id);
        if (
          mountedRef.current &&
          seqRef.current.log === seq &&
          liveRef.current.owners.includes(task.owner) &&
          liveRef.current.log?.task.key === task.key
        ) {
          setLogState((p) =>
            p && (p.text !== res.log || p.truncated !== res.truncated)
              ? { ...p, text: res.log, truncated: res.truncated }
              : p,
          );
        }
      } catch (err) {
        if (!silent && mountedRef.current && seqRef.current.log === seq) reportError(err);
      } finally {
        if (seqRef.current.log === seq) logInFlightKeyRef.current = null;
        if (!silent && mountedRef.current && seqRef.current.log === seq) {
          setLogState((p) => (p ? { ...p, loading: false } : p));
        }
      }
    },
    [connected],
  );

  const refresh = useCallback(async () => {
    if (!connected) return;
    const seq = (seqRef.current.tasks += 1);
    setLoading(true);
    try {
      const groups = await Promise.allSettled(
        owners.map(async (owner) => {
          const tasks = await listBgTasks(owner);
          return tasks.map((task) => ({ ...task, owner, key: taskKey(owner, task.id) }));
        }),
      );
      if (!mountedRef.current || seqRef.current.tasks !== seq) return;
      const items: Task[] = [];
      for (const g of groups) {
        if (g.status === "fulfilled") items.push(...g.value);
        else reportError(g.reason);
      }
      items.sort(
        (a, b) =>
          Number(b.status === "running") - Number(a.status === "running") ||
          b.started_at - a.started_at,
      );
      setBgTasks(items);
      const curLog = liveRef.current.log;
      if (curLog) {
        const latest = items.find((t) => t.key === curLog.task.key);
        if (latest) {
          setLogState((p) => (p && p.task.key === latest.key ? { ...p, task: latest } : p));
          void loadLog(latest, true);
        } else closeLog();
      }
      disarmMissing(
        "bg:",
        items.some((t) => t.status === "running" && `bg:${t.key}` === liveRef.current.confirmArmed),
      );
    } finally {
      if (mountedRef.current && seqRef.current.tasks === seq) setLoading(false);
    }
  }, [connected, owners, loadLog, closeLog, disarmMissing]);

  const refreshTree = useCallback(async () => {
    if (!treeOpen || !connected) return;
    const seq = (seqRef.current.tree += 1);
    setTreeLoading(true);
    try {
      const processes = await listSessionProcessTree(session.id);
      if (!mountedRef.current || seqRef.current.tree !== seq) return;
      setList(processes);
      disarmMissing(
        "proc:",
        processes.some((p) => procKeyOf(p.pid) === liveRef.current.confirmArmed),
      );
    } catch (err) {
      if (mountedRef.current && seqRef.current.tree === seq) reportError(err);
    } finally {
      if (mountedRef.current && seqRef.current.tree === seq) setTreeLoading(false);
    }
  }, [session.id, connected, treeOpen, disarmMissing]);

  liveRef.current.refresh = refresh;
  liveRef.current.refreshTree = refreshTree;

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
      seqRef.current.tasks += 1;
    };
  }, [connected, owners, refresh]);

  const runAction = async (
    key: string,
    action: () => Promise<void>,
    onDone: () => Promise<void>,
  ) => {
    if (!connected) return;
    setBusyKeys((cur) => (cur.includes(key) ? cur : [...cur, key]));
    try {
      await action();
      if (mountedRef.current) await onDone();
    } catch (err) {
      if (mountedRef.current) reportError(err);
    } finally {
      if (mountedRef.current) setBusyKeys((cur) => cur.filter((k) => k !== key));
    }
  };

  const setLogFilter = (filter: string) => setLogState((cur) => (cur ? { ...cur, filter } : cur));

  const pollTask =
    connected && logState
      ? bgTasks.find(
          (t) => t.key === logState.task.key && t.status === "running" && t.kind === "command",
        )
      : undefined;
  const pollKey = pollTask?.key ?? null;
  const pollOwner = pollTask?.owner ?? null;
  const pollId = pollTask?.id ?? null;

  // 运行中任务展开日志时按固定周期静默轮询新输出，收起、切换、任务结束或卸载时立即停止。
  useEffect(() => {
    if (!pollOwner || !pollId || !pollKey) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const schedule = () => {
      if (cancelled) return;
      timer = setTimeout(() => {
        timer = null;
        if (cancelled) return;
        if (logInFlightKeyRef.current === pollKey) return schedule();
        void loadLog({ owner: pollOwner, id: pollId, key: pollKey }, true).finally(schedule);
      }, LOG_POLL_INTERVAL_MS);
    };
    schedule();
    return () => {
      cancelled = true;
      if (timer !== null) clearTimeout(timer);
    };
  }, [pollOwner, pollId, pollKey, loadLog]);

  const toggleLog = (task: Task) => {
    if (logState?.task.key === task.key) return closeLog();
    const next = emptyLog(task);
    liveRef.current.log = next;
    setLogState(next);
    void loadLog(task);
  };

  const toggleTree = () => {
    if (treeOpen) {
      seqRef.current.tree += 1;
      setTreeLoading(false);
      setList([]);
      setExpandedPids([]);
      setShowInternal(false);
      setTreeOpen(false);
      disarmMissing("proc:", false);
      return;
    }
    setTreeOpen(true);
  };

  const togglePid = (pid: number) => {
    setExpandedPids((cur) => (cur.includes(pid) ? cur.filter((id) => id !== pid) : [...cur, pid]));
  };

  const stopTask = (task: Task) =>
    void runAction(
      `bg:${task.key}`,
      () => stopBgTask(task.owner, task.id),
      () => liveRef.current.refresh(),
    );

  const killProc = (pid: number) =>
    void runAction(
      procKeyOf(pid),
      () => killSessionProcess(session.id, pid),
      () => liveRef.current.refreshTree(),
    );

  const logText = logState?.text ?? "";
  const logFilter = logState?.filter ?? "";
  const filteredLog = useMemo(() => filterLogLines(logText, logFilter), [logText, logFilter]);

  const hiddenInternalCount = useMemo(
    () => list.filter((p) => isInternalInfraProcess(p.command)).length,
    [list],
  );
  const visibleProcs = useMemo(
    () => (showInternal ? list : list.filter((p) => !isInternalInfraProcess(p.command))),
    [list, showInternal],
  );
  const depths = useMemo(() => processDepths(visibleProcs), [visibleProcs]);

  const summaryParts: string[] = [];
  if (runningBgCount > 0) summaryParts.push(`${runningBgCount} 个运行中`);
  if (treeOpen && visibleProcs.length > 0) summaryParts.push(`${visibleProcs.length} 个进程`);
  const summaryText = summaryParts.length > 0 ? summaryParts.join(" · ") : "后台任务";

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
            <div className={styles.sectionHead}>
              <span>后台任务</span>
              <span className={styles.sectionCount}>{bgTasks.length}</span>
            </div>
            <div className={styles.rows}>
              {bgTasks.map((task) => {
                const status = bgStatusMeta(task);
                const stopKey = `bg:${task.key}`;
                const armed = confirmArmed === stopKey;
                const isOpen = logState?.task.key === task.key;
                const isRunning = task.status === "running";
                const stopLabel = task.kind === "timer" ? "取消" : "停止";
                return (
                  <div key={task.key} className={styles.taskItem}>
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
                            className={
                              isOpen
                                ? `${styles.actionBtn} ${styles.actionBtnOn}`
                                : styles.actionBtn
                            }
                            disabled={!connected}
                            onClick={() => toggleLog(task)}
                          >
                            {isOpen ? "收起" : "日志"}
                          </button>
                        ) : null}
                        {isRunning ? (
                          <button
                            type="button"
                            className={
                              armed
                                ? `${styles.actionBtn} ${styles.actionDanger}`
                                : styles.actionBtn
                            }
                            disabled={!connected || busyKeys.includes(stopKey)}
                            onClick={() => triggerConfirm(stopKey, () => stopTask(task))}
                          >
                            {busyKeys.includes(stopKey)
                              ? "处理中…"
                              : armed
                                ? `确认${stopLabel}`
                                : stopLabel}
                          </button>
                        ) : null}
                      </div>
                    </div>
                    <div className={styles.taskSub}>
                      {owners.length > 1 ? (
                        <span className={styles.owner}>
                          {task.owner === session.id
                            ? "本会话"
                            : titleOf(sessions.find((s) => s.id === task.owner))}
                        </span>
                      ) : null}
                      <span className={status.err ? styles.statusErr : styles.statusText}>
                        {status.label}
                      </span>
                      {task.exit_code !== null && task.exit_code !== 0 ? (
                        <span className={styles.statusErr}>退出 {task.exit_code}</span>
                      ) : null}
                      <span className={styles.cmdSnippet} title={task.command}>
                        {task.command}
                      </span>
                    </div>
                    {isOpen && logState ? (
                      <div className={styles.logBox}>
                        <div className={styles.logBar}>
                          <span className={styles.logMeta}>
                            {logState.loading
                              ? "读取日志中…"
                              : logState.truncated
                                ? "尾部日志"
                                : "日志"}
                            {filteredLog.active
                              ? ` · 匹配 ${filteredLog.matched} / ${filteredLog.total} 行`
                              : ""}
                          </span>
                          <Button
                            size="xs"
                            disabled={logState.loading || !connected}
                            onClick={() => void loadLog(task)}
                          >
                            刷新
                          </Button>
                        </div>
                        <FilterInput
                          variant="compact"
                          value={logFilter}
                          placeholder="筛选日志…"
                          ariaLabel="筛选后台任务日志"
                          clearLabel="清空筛选"
                          onChange={setLogFilter}
                        />
                        <pre className={styles.logPre}>
                          {!logText
                            ? "暂无输出"
                            : filteredLog.active && filteredLog.matched === 0
                              ? "无匹配日志行"
                              : filteredLog.text}
                        </pre>
                      </div>
                    ) : null}
                  </div>
                );
              })}
            </div>
          </div>
        ) : !loading ? (
          <div className={styles.empty}>暂无后台任务</div>
        ) : null}

        <div className={styles.treeSection}>
          <button
            type="button"
            aria-expanded={treeOpen}
            onClick={toggleTree}
            className={styles.treeToggle}
          >
            <Icon name={treeOpen ? "chevD" : "chevR"} size={13} />
            <span>会话进程树</span>
            {treeOpen && !treeLoading && visibleProcs.length > 0 ? (
              <span className={styles.sectionCount}>{visibleProcs.length}</span>
            ) : null}
          </button>

          {!treeOpen ? null : treeLoading && list.length === 0 ? (
            <div className={styles.treeEmpty}>正在扫描…</div>
          ) : list.length === 0 ? (
            <div className={styles.treeEmpty}>暂无活跃进程</div>
          ) : (
            <div className={styles.procList}>
              {visibleProcs.length === 0 ? (
                <div className={styles.treeEmpty}>暂无用户进程</div>
              ) : (
                visibleProcs.map((p) => {
                  const procKey = procKeyOf(p.pid);
                  const armed = confirmArmed === procKey;
                  const expanded = expandedPids.includes(p.pid);
                  const depth = depths.get(p.pid) ?? 0;
                  const depthCls = depth >= 2 ? styles.depth2 : depth === 1 ? styles.depth1 : "";
                  return (
                    <div
                      key={p.pid}
                      className={depthCls ? `${styles.procItem} ${depthCls}` : styles.procItem}
                    >
                      <div className={styles.procRow}>
                        <button
                          type="button"
                          className={styles.procSummary}
                          aria-expanded={expanded}
                          onClick={() => togglePid(p.pid)}
                        >
                          <Icon
                            name={expanded ? "chevD" : "chevR"}
                            size={11}
                            className={styles.procChev}
                          />
                          <span className={styles.procName} title={p.command}>
                            {shortProcessName(p.command)}
                          </span>
                          <span className={styles.procMetric}>
                            {cpuText(p.cpu_percent_tenths)} · {memorySize(p.memory_bytes)}
                          </span>
                        </button>
                        {!p.is_root ? (
                          <button
                            type="button"
                            className={
                              armed
                                ? `${styles.actionBtn} ${styles.actionDanger}`
                                : styles.actionBtn
                            }
                            disabled={!connected || busyKeys.includes(procKey)}
                            onClick={() => triggerConfirm(procKey, () => killProc(p.pid))}
                          >
                            {busyKeys.includes(procKey) ? "终止中…" : armed ? "确认终止" : "终止"}
                          </button>
                        ) : null}
                      </div>
                      {expanded ? (
                        <div className={styles.procDetail}>
                          <div className={styles.procMeta}>
                            <span>PID {p.pid}</span>
                            <span>{p.elapsed}</span>
                          </div>
                          <div className={styles.procCmd}>{p.command}</div>
                        </div>
                      ) : null}
                    </div>
                  );
                })
              )}
              {hiddenInternalCount > 0 ? (
                <button
                  type="button"
                  className={styles.infraToggle}
                  onClick={() => setShowInternal((v) => !v)}
                >
                  {showInternal
                    ? `隐藏内置进程（${hiddenInternalCount}）`
                    : `显示内置进程（${hiddenInternalCount}）`}
                </button>
              ) : null}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}

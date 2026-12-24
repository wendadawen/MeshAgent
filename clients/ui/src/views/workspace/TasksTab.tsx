// 工作区「任务」标签页：精简列表展示 Hub 托管后台任务/定时器与可折叠会话进程树，默认隐藏内置基础设施进程。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { useSlotGuard } from "../../components/asyncHooks";
import { IconButton } from "../../components/controls";
import { RPC_FANOUT_CONCURRENCY, runWithConcurrency } from "../../state/concurrency";
import { reportError, toError } from "../../state/errors";
import { memorySize, titleOf } from "../../state/format";
import { useTaskOwnerIds } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { BgTaskInfo, Session, SessionProcessEntry } from "../../state/types";
import { copyText } from "../../state/ui";
import {
  killSessionProcess,
  listBgTasks,
  listSessionProcessTree,
  onWorkspaceEvent,
  stopBgTask,
} from "../../state/workspace";
import { useConfirmAction, useNow } from "../hooks";
import { openLocalUrlInWebTab } from "./openWebUrl";
import { TaskLog } from "./TaskLog";
import {
  bgTimingText,
  cpuText,
  isInternalInfraProcess,
  processDepths,
  shortProcessName,
} from "./taskHelpers";
import styles from "./TasksTab.module.css";
import chrome from "./workspaceChrome.module.css";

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
const taskKey = (owner: string, id: string) => `${owner}\0${id}`;
const procKeyOf = (pid: number) => `proc:${pid}`;

function sortTasks(items: Task[]): Task[] {
  return items.sort(
    (a, b) =>
      Number(b.status === "running") - Number(a.status === "running") ||
      b.started_at - a.started_at,
  );
}

/** 外壳按 Hub、会话与连接态设 key，切换时由 React 卸载重挂，天然丢弃跨作用域局部状态。 */
export function TasksTab(props: { session: Session; active?: boolean }) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const scopeKey = `${hubId ?? ""}\0${props.session.id}\0${connected ? "1" : "0"}`;
  return (
    <TasksPane
      key={scopeKey}
      session={props.session}
      connected={connected}
      active={props.active ?? true}
    />
  );
}

/** 主会话只汇总直接子会话。所有后续日志与取消仍发往任务的原始会话。 */
function TasksPane(props: { session: Session; connected: boolean; active: boolean }) {
  const { session, connected, active } = props;
  const owners = useTaskOwnerIds(session.id);
  const sessions = useMesh((s) => s.sessions);
  const [taskSnapshot, setTaskSnapshot] = useState<Task[]>([]);
  const [list, setList] = useState<SessionProcessEntry[]>([]);
  const [treeOpen, setTreeOpen] = useState(false);
  const [showHistory, setShowHistory] = useState(false);
  const [showInternal, setShowInternal] = useState(false);
  const [expandedPids, setExpandedPids] = useState<number[]>([]);
  const [loading, setLoading] = useState(false);
  const [treeLoading, setTreeLoading] = useState(false);
  const [busyKeys, setBusyKeys] = useState<string[]>([]);
  const [openLogKey, setOpenLogKey] = useState<string | null>(null);
  const {
    armed: confirmArmed,
    trigger: triggerConfirm,
    disarm: disarmConfirm,
  } = useConfirmAction();

  // 归属变更后立即卸载已移出会话的日志，不等下一轮任务列表 RPC 返回。
  const bgTasks = useMemo(() => {
    const currentOwners = new Set(owners);
    return taskSnapshot.filter((task) => currentOwners.has(task.owner));
  }, [taskSnapshot, owners]);

  const runningTasks = useMemo(() => bgTasks.filter((t) => t.status === "running"), [bgTasks]);
  const historyTasks = useMemo(() => bgTasks.filter((t) => t.status !== "running"), [bgTasks]);
  const runningBgCount = runningTasks.length;
  const now = useNow(active && runningBgCount > 0 ? 1000 : null);

  // 若用户正在查看某条运行中任务日志，它结束归入历史时自动展开历史卡，避免日志突然被收起。
  useEffect(() => {
    if (openLogKey && historyTasks.some((t) => t.key === openLogKey)) {
      setShowHistory(true);
    }
  }, [openLogKey, historyTasks]);

  const guard = useSlotGuard();
  const ownersRef = useRef(owners);
  ownersRef.current = owners;
  const snapshotRef = useRef<Task[]>([]);
  const liveRef = useRef({
    confirmArmed,
    refresh: async () => undefined as void,
    refreshOwner: async (_owner: string) => undefined as void,
    refreshTree: async () => undefined as void,
  });
  liveRef.current.confirmArmed = confirmArmed;

  const disarmMissing = useCallback(
    (prefix: string, keep: boolean) => {
      if (liveRef.current.confirmArmed?.startsWith(prefix) && !keep) disarmConfirm();
    },
    [disarmConfirm],
  );

  const syncTaskUi = useCallback(
    (items: Task[]) => {
      setOpenLogKey((key) => (key && items.some((item) => item.key === key) ? key : null));
      disarmMissing(
        "bg:",
        items.some((t) => t.status === "running" && `bg:${t.key}` === liveRef.current.confirmArmed),
      );
    },
    [disarmMissing],
  );

  const refresh = useCallback(async () => {
    if (!connected) return;
    const alive = guard.begin("tasks");
    const targetOwners = [...owners];
    const ownerAlive = new Map(targetOwners.map((owner) => [owner, guard.begin(`owner:${owner}`)]));
    setLoading(true);
    try {
      const fetched = new Map<string, Task[]>();
      const errors: unknown[] = [];
      const seenErr = new Set<string>();
      // 限制多子会话并发扇出，避免一次性触发服务端单连接在途并发上限。
      await runWithConcurrency(
        targetOwners,
        RPC_FANOUT_CONCURRENCY,
        async (owner) => {
          if (!ownerAlive.get(owner)?.()) return;
          try {
            const tasks = await listBgTasks(owner);
            fetched.set(
              owner,
              tasks.map((task) => ({ ...task, owner, key: taskKey(owner, task.id) })),
            );
          } catch (err) {
            const parsed = toError(err);
            const sig = `${parsed.code}\0${parsed.detail}`;
            if (!seenErr.has(sig)) {
              seenErr.add(sig);
              errors.push(err);
            }
          }
        },
        alive,
      );
      if (!alive()) return;
      for (const err of errors) reportError(err);
      const prev = snapshotRef.current;
      const next: Task[] = [];
      for (const owner of targetOwners) {
        if (ownerAlive.get(owner)?.() && fetched.has(owner)) {
          next.push(...(fetched.get(owner) ?? []));
        } else {
          next.push(...prev.filter((t) => t.owner === owner));
        }
      }
      const merged = sortTasks(next);
      snapshotRef.current = merged;
      setTaskSnapshot(merged);
      syncTaskUi(merged);
    } finally {
      if (alive()) setLoading(false);
    }
  }, [connected, owners, syncTaskUi, guard]);

  /** 增量刷新单个会话的后台任务：响应 `bg_tasks_changed` 时仅发 1 次 RPC，避免全组重拉。 */
  const refreshOwner = useCallback(
    async (owner: string) => {
      if (!connected) return;
      const alive = guard.begin(`owner:${owner}`);
      try {
        const tasks = await listBgTasks(owner);
        if (!alive() || !ownersRef.current.includes(owner)) return;
        const fresh = tasks.map((task) => ({ ...task, owner, key: taskKey(owner, task.id) }));
        const merged = sortTasks([
          ...snapshotRef.current.filter((t) => t.owner !== owner),
          ...fresh,
        ]);
        snapshotRef.current = merged;
        setTaskSnapshot(merged);
        syncTaskUi(merged);
      } catch (err) {
        if (alive()) reportError(err);
      }
    },
    [connected, syncTaskUi, guard],
  );

  const refreshTree = useCallback(async () => {
    if (!treeOpen || !connected) return;
    const alive = guard.begin("tree");
    setTreeLoading(true);
    try {
      const processes = await listSessionProcessTree(session.id);
      if (!alive()) return;
      setList(processes);
      disarmMissing(
        "proc:",
        processes.some((p) => procKeyOf(p.pid) === liveRef.current.confirmArmed),
      );
    } catch (err) {
      if (alive()) reportError(err);
    } finally {
      if (alive()) setTreeLoading(false);
    }
  }, [session.id, connected, treeOpen, disarmMissing, guard]);

  liveRef.current.refresh = refresh;
  liveRef.current.refreshOwner = refreshOwner;
  liveRef.current.refreshTree = refreshTree;

  useEffect(() => {
    if (active) void refreshTree();
  }, [active, refreshTree]);

  useEffect(() => {
    if (!active) return;
    void refresh();
    if (!connected) return;
    const off = onWorkspaceEvent((env) => {
      if (
        env.session_id &&
        owners.includes(env.session_id) &&
        env.event.type === "bg_tasks_changed"
      )
        void refreshOwner(env.session_id);
    });
    return () => {
      off();
      guard.invalidate("tasks");
    };
  }, [active, connected, owners, refresh, refreshOwner, guard]);

  const runAction = async (
    key: string,
    action: () => Promise<void>,
    onDone: () => Promise<void>,
  ) => {
    if (!connected) return;
    setBusyKeys((cur) => (cur.includes(key) ? cur : [...cur, key]));
    try {
      await action();
      if (guard.isMounted()) await onDone();
    } catch (err) {
      if (guard.isMounted()) reportError(err);
    } finally {
      if (guard.isMounted()) setBusyKeys((cur) => cur.filter((k) => k !== key));
    }
  };

  const toggleTree = () => {
    if (treeOpen) {
      guard.invalidate("tree");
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
      () => liveRef.current.refreshOwner(task.owner),
    );

  const killProc = (pid: number) =>
    void runAction(
      procKeyOf(pid),
      () => killSessionProcess(session.id, pid),
      () => liveRef.current.refreshTree(),
    );

  const openPort = (port: number) => {
    const key = `port:${port}`;
    if (!connected || busyKeys.includes(key)) return;
    setBusyKeys((cur) => (cur.includes(key) ? cur : [...cur, key]));
    void openLocalUrlInWebTab(session.id, `http://127.0.0.1:${port}`).finally(() => {
      if (guard.isMounted()) setBusyKeys((cur) => cur.filter((k) => k !== key));
    });
  };

  const userProcs = useMemo(() => list.filter((p) => !isInternalInfraProcess(p.command)), [list]);
  const hiddenInternalCount = list.length - userProcs.length;
  const visibleProcs = showInternal ? list : userProcs;
  const listeningPortCount = useMemo(
    () => visibleProcs.reduce((sum, p) => sum + (p.listening_ports?.length ?? 0), 0),
    [visibleProcs],
  );
  const depths = useMemo(() => processDepths(visibleProcs), [visibleProcs]);

  const summaryParts: string[] = [];
  if (runningBgCount > 0) summaryParts.push(`${runningBgCount} 个运行中`);
  if (treeOpen && visibleProcs.length > 0) summaryParts.push(`${visibleProcs.length} 个进程`);
  if (treeOpen && listeningPortCount > 0) summaryParts.push(`${listeningPortCount} 个端口`);
  const summaryText = summaryParts.length > 0 ? summaryParts.join(" · ") : "后台任务";

  const renderTaskItem = (task: Task) => {
    const status = bgStatusMeta(task);
    const stopKey = `bg:${task.key}`;
    const armed = confirmArmed === stopKey;
    const isOpen = openLogKey === task.key;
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
                className={isOpen ? `${styles.actionBtn} ${styles.actionBtnOn}` : styles.actionBtn}
                disabled={!connected}
                onClick={() => setOpenLogKey(isOpen ? null : task.key)}
              >
                {isOpen ? "收起" : "日志"}
              </button>
            ) : null}
            {isRunning ? (
              <button
                type="button"
                className={armed ? `${styles.actionBtn} ${styles.actionDanger}` : styles.actionBtn}
                disabled={!connected || busyKeys.includes(stopKey)}
                onClick={() => triggerConfirm(stopKey, () => stopTask(task))}
              >
                {busyKeys.includes(stopKey) ? "处理中…" : armed ? `确认${stopLabel}` : stopLabel}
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
          <span className={status.err ? styles.statusErr : styles.statusText}>{status.label}</span>
          {task.exit_code !== null && task.exit_code !== 0 ? (
            <span className={styles.statusErr}>退出 {task.exit_code}</span>
          ) : null}
          <span className={styles.cmdSnippet} title={task.command}>
            {task.command}
          </span>
        </div>
        {isOpen ? <TaskLog task={task} active={active} /> : null}
      </div>
    );
  };

  return (
    <div className={`${chrome.root} ${styles.tasksRoot}`}>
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

      <div className={`${chrome.paneList} ${styles.list}`}>
        {runningTasks.length > 0 ? (
          <div className={styles.card}>
            <div className={styles.sectionHead}>
              <span>运行中任务</span>
              <span className={styles.sectionCount}>{runningTasks.length}</span>
            </div>
            <div className={styles.rows}>{runningTasks.map(renderTaskItem)}</div>
          </div>
        ) : null}

        <div className={styles.card}>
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
                          <span className={chrome.monoTrunc} title={p.command}>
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
                      {p.listening_ports && p.listening_ports.length > 0 ? (
                        <div className={styles.portRow}>
                          {p.listening_ports.map((port) => {
                            const url = `http://127.0.0.1:${port}`;
                            const opening = busyKeys.includes(`port:${port}`);
                            return (
                              <span key={port} className={styles.portChip}>
                                <button
                                  type="button"
                                  className={styles.portOpen}
                                  disabled={!connected || opening}
                                  title={`在工作区网页打开 ${url}`}
                                  onClick={() => openPort(port)}
                                >
                                  <Icon name="globe" size={11} />
                                  <span>{opening ? "打开中…" : `:${port}`}</span>
                                </button>
                                <button
                                  type="button"
                                  className={styles.portCopy}
                                  title={`复制 ${url}`}
                                  aria-label={`复制 ${url}`}
                                  onClick={() => void copyText(url, `已复制 ${url}`)}
                                >
                                  <Icon name="copy" size={10} />
                                </button>
                              </span>
                            );
                          })}
                        </div>
                      ) : null}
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

        {historyTasks.length > 0 ? (
          <div className={styles.card}>
            <button
              type="button"
              aria-expanded={showHistory}
              onClick={() => setShowHistory((v) => !v)}
              className={styles.treeToggle}
            >
              <Icon name={showHistory ? "chevD" : "chevR"} size={13} />
              <span>历史任务</span>
              <span className={styles.sectionCount}>{historyTasks.length}</span>
            </button>
            {showHistory ? (
              <div className={`${styles.rows} ${styles.historyRows}`}>
                {historyTasks.map(renderTaskItem)}
              </div>
            ) : null}
          </div>
        ) : runningTasks.length === 0 && !loading ? (
          <div className={styles.empty}>暂无后台任务</div>
        ) : null}
      </div>
    </div>
  );
}

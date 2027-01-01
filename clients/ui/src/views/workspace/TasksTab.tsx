// 工作区「任务」标签页：精简列表展示 Hub 托管后台任务/定时器与可折叠会话进程树，默认隐藏内置基础设施进程。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useShallow } from "zustand/react/shallow";
import { Icon } from "../../components/Icon";
import { useSlotGuard } from "../../components/asyncHooks";
import { IconButton } from "../../components/controls";
import { RPC_FANOUT_CONCURRENCY, runWithConcurrency } from "../../lib/utils";
import { capabilities } from "../../state/connection";
import { openDesktopBrowserUrl } from "../../state/desktopBrowser";
import { errorLine, fail, reportError, toError } from "../../state/errors";
import { titleOf } from "../../lib/format";
import { isOnThisMachine } from "../../state/localHub";
import { useTaskOwnerIds } from "../../state/selectors";
import { toast, useMesh } from "../../state/store";
import type { Session, SessionProcessEntry } from "../../state/types";
import { openWorkspaceTab } from "../../state/ui";
import {
  killSessionProcess,
  listBgTasks,
  listSessionProcessTree,
  stopBgTask,
} from "../../state/workspace";
import { onWorkspaceEvent } from "../../state/workspaceEvents";
import { useConfirmAction, useNow } from "../hooks";
import { ProcessTreeCard, procKeyOf } from "./ProcessTreeCard";
import {
  isInternalInfraProcess,
  processDepths,
  TaskItemRow,
  validListeningPorts,
  type OwnedBgTask,
} from "./TaskItemRow";
import styles from "./TasksTab.module.css";
import chrome from "./workspaceChrome.module.css";

const taskKey = (owner: string, id: string) => `${owner}\0${id}`;

const isActiveTask = (t: OwnedBgTask) => t.status === "running" || t.status === "pending";

function sortTasks(items: OwnedBgTask[]): OwnedBgTask[] {
  return items.sort(
    (a, b) => Number(isActiveTask(b)) - Number(isActiveTask(a)) || b.started_at - a.started_at,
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
  const archived = Boolean(session.archived);
  const canNativeBrowser = capabilities().canNativeBrowser;
  const isRemoteHub = useMesh((s) => {
    const hub = s.hubs.find((item) => item.hubId === s.hubId);
    return hub !== undefined && !isOnThisMachine(hub);
  });
  const owners = useTaskOwnerIds(session.id);
  const ownerTitles = useMesh(
    useShallow((s) => {
      const titles: Record<string, string> = {};
      if (owners.length <= 1) return titles;
      for (const owner of owners) {
        if (owner === session.id) continue;
        titles[owner] = titleOf(s.sessions.find((item) => item.id === owner));
      }
      return titles;
    }),
  );
  const [taskSnapshot, setTaskSnapshot] = useState<OwnedBgTask[]>([]);
  const [list, setList] = useState<SessionProcessEntry[]>([]);
  const [treeOpen, setTreeOpen] = useState(false);
  const [showHistory, setShowHistory] = useState(false);
  const [showInternal, setShowInternal] = useState(false);
  const [expandedPids, setExpandedPids] = useState<number[]>([]);
  const [loading, setLoading] = useState(false);
  const [treeLoading, setTreeLoading] = useState(false);
  const [busyKeys, setBusyKeys] = useState<string[]>([]);
  const [openLogKey, setOpenLogKey] = useState<string | null>(null);
  const [ownerLogRevs, setOwnerLogRevs] = useState<Record<string, number>>({});
  const [manualLogTick, setManualLogTick] = useState(0);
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

  const runningTasks = useMemo(() => bgTasks.filter(isActiveTask), [bgTasks]);
  const historyTasks = useMemo(() => bgTasks.filter((t) => !isActiveTask(t)), [bgTasks]);
  const runningBgCount = runningTasks.length;
  const now = useNow(active && runningBgCount > 0 ? 1000 : null);

  // 仅在正在查看的运行中任务结束归入历史时自动展开历史卡，不覆盖用户随后手动折叠的选择。
  const openLogInHistory = Boolean(openLogKey && historyTasks.some((t) => t.key === openLogKey));
  const prevOpenLogRef = useRef<{ key: string | null; inHistory: boolean }>({
    key: null,
    inHistory: false,
  });
  useEffect(() => {
    const prev = prevOpenLogRef.current;
    prevOpenLogRef.current = { key: openLogKey, inHistory: openLogInHistory };
    if (openLogKey && openLogInHistory && prev.key === openLogKey && !prev.inHistory) {
      setShowHistory(true);
    }
  }, [openLogKey, openLogInHistory]);

  const guard = useSlotGuard();
  const activeRef = useRef(active);
  activeRef.current = active;
  const busyKeysRef = useRef<Set<string>>(new Set());
  const openingPortsRef = useRef<Set<number>>(new Set());
  const ownersRef = useRef(owners);
  ownersRef.current = owners;
  const treeOpenRef = useRef(treeOpen);
  treeOpenRef.current = treeOpen;
  const snapshotRef = useRef<OwnedBgTask[]>([]);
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
    (items: OwnedBgTask[]) => {
      setOpenLogKey((key) => (key && items.some((item) => item.key === key) ? key : null));
      disarmMissing(
        "bg:",
        items.some((t) => isActiveTask(t) && `bg:${t.key}` === liveRef.current.confirmArmed),
      );
    },
    [disarmMissing],
  );

  const invalidateTaskSlots = useCallback(
    (targetOwners: readonly string[]) => {
      guard.invalidate("tasks");
      for (const owner of targetOwners) guard.invalidate(`owner:${owner}`);
    },
    [guard],
  );

  const refresh = useCallback(async () => {
    if (!connected) return;
    const alive = guard.begin("tasks");
    const targetOwners = [...owners];
    const ownerAlive = new Map(targetOwners.map((owner) => [owner, guard.begin(`owner:${owner}`)]));
    setLoading(true);
    try {
      const fetched = new Map<string, OwnedBgTask[]>();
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
      if (errors.length === 1) {
        reportError(errors[0]);
      } else if (errors.length > 1) {
        reportError(
          fail("unknown", `${errors.length} 个会话任务刷新失败：${errorLine(errors[0])}`),
        );
      }
      const prev = snapshotRef.current;
      const next: OwnedBgTask[] = [];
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
        setOwnerLogRevs((prev) => ({ ...prev, [owner]: (prev[owner] ?? 0) + 1 }));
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

  // 失活或重跑时同步作废进程树与各会话后台任务槽位，并复位加载态防刷新按钮永久卡死。
  useEffect(() => {
    if (!active) {
      guard.invalidate("tree");
      setTreeLoading(false);
      return;
    }
    void refreshTree();
    return () => {
      guard.invalidate("tree");
      setTreeLoading(false);
    };
  }, [active, refreshTree, guard]);

  useEffect(() => {
    if (!active) {
      invalidateTaskSlots(ownersRef.current);
      setLoading(false);
      return;
    }
    void refresh();
    if (!connected) {
      return () => {
        invalidateTaskSlots(owners);
        setLoading(false);
      };
    }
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
      invalidateTaskSlots(owners);
      setLoading(false);
    };
  }, [active, connected, owners, refresh, refreshOwner, invalidateTaskSlots]);

  const runAction = useCallback(
    async (key: string, action: () => Promise<void>, onDone: () => Promise<void>) => {
      if (!connected || busyKeysRef.current.has(key)) return;
      busyKeysRef.current.add(key);
      setBusyKeys((cur) => (cur.includes(key) ? cur : [...cur, key]));
      try {
        await action();
        // 停止/终止在途期间切离标签页后，不在隐藏态触发后续刷新 RPC。
        if (guard.isMounted() && activeRef.current) await onDone();
      } catch (err) {
        if (guard.isMounted()) reportError(err);
      } finally {
        busyKeysRef.current.delete(key);
        if (guard.isMounted()) setBusyKeys((cur) => cur.filter((k) => k !== key));
      }
    },
    [connected, guard],
  );

  const toggleTree = useCallback(() => {
    if (treeOpenRef.current) {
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
  }, [guard, disarmMissing]);

  const togglePid = useCallback((pid: number) => {
    setExpandedPids((cur) => (cur.includes(pid) ? cur.filter((id) => id !== pid) : [...cur, pid]));
  }, []);

  const toggleInternal = useCallback(() => {
    setShowInternal((v) => !v);
  }, []);

  const stopTask = useCallback(
    (task: OwnedBgTask) => {
      if (archived) return;
      void runAction(
        `bg:${task.key}`,
        () => stopBgTask(task.owner, task.id),
        () => liveRef.current.refreshOwner(task.owner),
      );
    },
    [archived, runAction],
  );

  const killProc = useCallback(
    (pid: number) => {
      if (archived) return;
      void runAction(
        procKeyOf(pid),
        () => killSessionProcess(session.id, pid),
        () => liveRef.current.refreshTree(),
      );
    },
    [archived, runAction, session.id],
  );

  const confirmKillProc = useCallback(
    (procKey: string, pid: number) => {
      if (archived) return;
      triggerConfirm(procKey, () => killProc(pid));
    },
    [archived, triggerConfirm, killProc],
  );

  const openPort = useCallback(
    (port: number) => {
      if (
        !canNativeBrowser ||
        !connected ||
        archived ||
        !Number.isInteger(port) ||
        port < 1 ||
        port > 65535
      )
        return;
      // 远端 Hub 的监听端口位于远端主机，严禁误开本机 127.0.0.1，直接切至远端网页视图。
      if (isRemoteHub) {
        openWorkspaceTab(session.id, "web");
        toast(`端口 :${port} 位于远端 Hub，已切换至远端网页视图`, "alert");
        return;
      }
      // 同步写锁防同帧连点重复打开多个网页标签。
      if (openingPortsRef.current.has(port)) return;
      openingPortsRef.current.add(port);
      const key = `port:${port}`;
      setBusyKeys((cur) => (cur.includes(key) ? cur : [...cur, key]));
      void openDesktopBrowserUrl(session.id, `http://127.0.0.1:${port}`).finally(() => {
        openingPortsRef.current.delete(port);
        if (guard.isMounted()) setBusyKeys((cur) => cur.filter((k) => k !== key));
      });
    },
    [canNativeBrowser, isRemoteHub, connected, archived, session.id, guard],
  );

  const toggleTaskLog = useCallback((key: string) => {
    setOpenLogKey((cur) => (cur === key ? null : key));
  }, []);

  const confirmStopTask = useCallback(
    (task: OwnedBgTask) => {
      if (archived) return;
      triggerConfirm(`bg:${task.key}`, () => stopTask(task));
    },
    [archived, triggerConfirm, stopTask],
  );

  const userProcs = useMemo(() => list.filter((p) => !isInternalInfraProcess(p.command)), [list]);
  const hiddenInternalCount = list.length - userProcs.length;
  const visibleProcs = showInternal ? list : userProcs;
  const listeningPortCount = useMemo(
    () => visibleProcs.reduce((sum, p) => sum + validListeningPorts(p.listening_ports).length, 0),
    [visibleProcs],
  );
  // 基于完整进程表计算层级，避免隐藏内置进程切断父链导致子进程塌陷到根级。
  const depths = useMemo(() => processDepths(list, visibleProcs), [list, visibleProcs]);

  const summaryParts: string[] = [];
  if (runningBgCount > 0) summaryParts.push(`${runningBgCount} 个进行中`);
  if (treeOpen && visibleProcs.length > 0) summaryParts.push(`${visibleProcs.length} 个进程`);
  if (treeOpen && listeningPortCount > 0) summaryParts.push(`${listeningPortCount} 个端口`);
  const summaryText = summaryParts.length > 0 ? summaryParts.join(" · ") : "后台任务";

  const renderTaskItem = (task: OwnedBgTask) => {
    const stopKey = `bg:${task.key}`;
    const isOpen = openLogKey === task.key;
    const ownerLabel =
      owners.length > 1
        ? task.owner === session.id
          ? "本会话"
          : (ownerTitles[task.owner] ?? "新会话")
        : null;
    const logSyncTick =
      task.status === "running" ? (ownerLogRevs[task.owner] ?? 0) + manualLogTick : manualLogTick;
    return (
      <TaskItemRow
        key={task.key}
        task={task}
        now={task.status === "running" || task.finished_at === null ? now : 0}
        active={active}
        connected={connected}
        readOnly={archived}
        ownerLabel={ownerLabel}
        logOpen={isOpen}
        logSyncTick={logSyncTick}
        confirmArmed={confirmArmed === stopKey}
        stopBusy={busyKeys.includes(stopKey)}
        onToggleLog={toggleTaskLog}
        onStopClick={confirmStopTask}
      />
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
            setManualLogTick((n) => n + 1);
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
              <span>进行中</span>
              <span className={styles.sectionCount}>{runningTasks.length}</span>
            </div>
            <div className={styles.rows}>{runningTasks.map(renderTaskItem)}</div>
          </div>
        ) : null}

        <ProcessTreeCard
          treeOpen={treeOpen}
          treeLoading={treeLoading}
          connected={connected}
          readOnly={archived}
          totalCount={list.length}
          visibleProcs={visibleProcs}
          hiddenInternalCount={hiddenInternalCount}
          showInternal={showInternal}
          expandedPids={expandedPids}
          depths={depths}
          confirmArmed={confirmArmed}
          busyKeys={busyKeys}
          onToggleTree={toggleTree}
          onTogglePid={togglePid}
          onToggleInternal={toggleInternal}
          onConfirmKill={confirmKillProc}
          onOpenPort={canNativeBrowser ? openPort : undefined}
          isRemoteHub={isRemoteHub}
        />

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

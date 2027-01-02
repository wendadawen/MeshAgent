// 工作区「任务」标签页：后台任务/定时器每个一行，已结束任务与会话进程折叠在下面，默认隐藏内置进程。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useShallow } from "zustand/react/shallow";
import { Icon } from "../../components/Icon";
import { useSlotGuard } from "../../components/asyncHooks";
import { RPC_FANOUT_CONCURRENCY, runWithConcurrency } from "../../lib/utils";
import { capabilities } from "../../state/connection";
import { openDesktopBrowserUrl } from "../../state/desktopBrowser";
import { reportError } from "../../state/errors";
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
  type OwnedBgTask,
} from "./TaskItemRow";
import { paneErrorText, PaneError } from "./fileReviewHelpers";
import styles from "./TasksTab.module.css";
import chrome from "./workspaceChrome.module.css";

const PROC_POLL_INTERVAL_MS = 5000;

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
      for (const owner of owners) {
        if (owner === session.id) continue;
        titles[owner] = titleOf(s.sessions.find((item) => item.id === owner));
      }
      return titles;
    }),
  );
  const [taskSnapshot, setTaskSnapshot] = useState<OwnedBgTask[]>([]);
  // null：进程列表尚未读到。
  const [procs, setProcs] = useState<SessionProcessEntry[] | null>(null);
  const [procError, setProcError] = useState<string | null>(null);
  const [treeOpen, setTreeOpen] = useState(false);
  const [showHistory, setShowHistory] = useState(false);
  const [showInternal, setShowInternal] = useState(false);
  const [expandedPids, setExpandedPids] = useState<number[]>([]);
  const [loading, setLoading] = useState(false);
  // 按会话记录任务列表读取失败原因。
  const [loadErrors, setLoadErrors] = useState<Record<string, string>>({});
  const [busyKeys, setBusyKeys] = useState<string[]>([]);
  const [openKey, setOpenKey] = useState<string | null>(null);
  const [ownerLogRevs, setOwnerLogRevs] = useState<Record<string, number>>({});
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
  const failedHistoryCount = useMemo(
    () => historyTasks.filter((t) => t.status === "failed").length,
    [historyTasks],
  );
  const runningBgCount = runningTasks.length;
  const nowInterval = !active
    ? null
    : runningBgCount > 0
      ? 1000
      : showHistory && historyTasks.length > 0
        ? 30_000
        : null;
  const now = useNow(nowInterval);

  // 仅在正在查看的运行中任务结束时自动展开「已结束」，不覆盖用户随后手动折叠的选择。
  const openInHistory = Boolean(openKey && historyTasks.some((t) => t.key === openKey));
  const prevOpenRef = useRef<{ key: string | null; inHistory: boolean }>({
    key: null,
    inHistory: false,
  });
  useEffect(() => {
    const prev = prevOpenRef.current;
    prevOpenRef.current = { key: openKey, inHistory: openInHistory };
    if (openKey && openInHistory && prev.key === openKey && !prev.inHistory) {
      setShowHistory(true);
    }
  }, [openKey, openInHistory]);

  const guard = useSlotGuard();
  const activeRef = useRef(active);
  activeRef.current = active;
  const busyKeysRef = useRef<Set<string>>(new Set());
  const openingPortsRef = useRef<Set<number>>(new Set());
  const ownersRef = useRef(owners);
  ownersRef.current = owners;
  const treeOpenRef = useRef(treeOpen);
  treeOpenRef.current = treeOpen;
  const hasFetchedProcsRef = useRef(false);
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
      setOpenKey((key) => (key && items.some((item) => item.key === key) ? key : null));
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
      const failed = new Map<string, string>();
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
            failed.set(owner, paneErrorText(err));
          }
        },
        alive,
      );
      if (!alive()) return;
      const settled = targetOwners.filter((owner) => ownerAlive.get(owner)?.());
      setLoadErrors((cur) => {
        const next = { ...cur };
        for (const owner of settled) {
          const reason = failed.get(owner);
          if (reason === undefined) delete next[owner];
          else next[owner] = reason;
        }
        return next;
      });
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
        setLoadErrors((cur) => {
          const next = { ...cur };
          delete next[owner];
          return next;
        });
      } catch (err) {
        if (alive()) setLoadErrors((cur) => ({ ...cur, [owner]: paneErrorText(err) }));
      }
    },
    [connected, syncTaskUi, guard],
  );

  const refreshTree = useCallback(async () => {
    if (!connected) return;
    const alive = guard.begin("tree");
    try {
      const processes = await listSessionProcessTree(session.id);
      if (!alive()) return;
      setProcs(processes);
      setProcError(null);
      disarmMissing(
        "proc:",
        processes.some((p) => procKeyOf(p.pid) === liveRef.current.confirmArmed),
      );
    } catch (err) {
      // 定时读取失败写在列表位置，避免每轮都弹提示。
      if (alive()) setProcError(paneErrorText(err));
    }
  }, [session.id, connected, disarmMissing, guard]);

  liveRef.current.refresh = refresh;
  liveRef.current.refreshOwner = refreshOwner;
  liveRef.current.refreshTree = refreshTree;

  // 进入任务页先读一次预显折叠摘要；展开后才持续按 5 秒轮询，收起或切离立即停止。
  useEffect(() => {
    if (!active || !connected) {
      hasFetchedProcsRef.current = false;
      guard.invalidate("tree");
      return;
    }
    if (!treeOpen) {
      if (!hasFetchedProcsRef.current) {
        hasFetchedProcsRef.current = true;
        void refreshTree();
      }
      return () => {
        guard.invalidate("tree");
      };
    }
    hasFetchedProcsRef.current = true;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const poll = async () => {
      if (!document.hidden) await refreshTree();
      if (!disposed) timer = setTimeout(() => void poll(), PROC_POLL_INTERVAL_MS);
    };
    void poll();
    return () => {
      disposed = true;
      clearTimeout(timer);
      guard.invalidate("tree");
    };
  }, [active, connected, treeOpen, refreshTree, guard]);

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
      setProcError(null);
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

  const toggleTask = useCallback((key: string) => {
    setOpenKey((cur) => (cur === key ? null : key));
  }, []);

  const confirmStopTask = useCallback(
    (task: OwnedBgTask) => {
      if (archived) return;
      triggerConfirm(`bg:${task.key}`, () => stopTask(task));
    },
    [archived, triggerConfirm, stopTask],
  );

  const list = useMemo(() => procs ?? [], [procs]);
  const userProcs = useMemo(() => list.filter((p) => !isInternalInfraProcess(p.command)), [list]);
  const hiddenInternalCount = list.length - userProcs.length;
  const visibleProcs = showInternal ? list : userProcs;
  // 基于完整进程表计算层级，避免隐藏内置进程切断父链导致子进程塌陷到根级。
  const depths = useMemo(() => processDepths(list, visibleProcs), [list, visibleProcs]);

  const failures = owners.flatMap((owner) => loadErrors[owner] ?? []);
  const loadError =
    failures.length === 0
      ? null
      : failures.length === 1
        ? `任务读取失败：${failures[0]}`
        : `${failures.length} 个会话任务读取失败：${failures[0]}`;

  const renderTaskItem = (task: OwnedBgTask) => {
    const stopKey = `bg:${task.key}`;
    const ownerLabel = task.owner === session.id ? null : (ownerTitles[task.owner] ?? "新会话");
    return (
      <TaskItemRow
        key={task.key}
        task={task}
        now={now}
        active={active}
        connected={connected}
        readOnly={archived}
        ownerLabel={ownerLabel}
        open={openKey === task.key}
        logSyncTick={task.status === "running" ? (ownerLogRevs[task.owner] ?? 0) : 0}
        confirmArmed={confirmArmed === stopKey}
        stopBusy={busyKeys.includes(stopKey)}
        onToggle={toggleTask}
        onStopClick={confirmStopTask}
      />
    );
  };

  return (
    <div className={`${chrome.root} ${styles.tasksRoot}`}>
      <div className={`${chrome.paneList} ${styles.list}`}>
        {loadError ? (
          <PaneError text={loadError} onRetry={loading ? undefined : () => void refresh()} />
        ) : null}

        {runningTasks.length > 0 ? (
          <div className={styles.rows}>{runningTasks.map(renderTaskItem)}</div>
        ) : null}

        {historyTasks.length > 0 ? (
          <div className={styles.card}>
            <button
              type="button"
              aria-expanded={showHistory}
              onClick={() => setShowHistory((v) => !v)}
              className={styles.treeToggle}
            >
              <Icon name={showHistory ? "chevD" : "chevR"} size={13} />
              <span className={styles.treeLabel}>已结束</span>
              <span className={styles.sectionCount}>{historyTasks.length}</span>
              {failedHistoryCount > 0 ? (
                <>
                  <span className={styles.sectionSep}>·</span>
                  <span className={styles.sectionErr}>{failedHistoryCount} 失败</span>
                </>
              ) : null}
            </button>
            {showHistory ? (
              <div className={styles.rows}>{historyTasks.map(renderTaskItem)}</div>
            ) : null}
          </div>
        ) : runningTasks.length === 0 && !loading && !loadError ? (
          <div className={styles.empty}>暂无后台任务</div>
        ) : null}

        <ProcessTreeCard
          treeOpen={treeOpen}
          loaded={procs !== null}
          error={procError}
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
      </div>
    </div>
  );
}

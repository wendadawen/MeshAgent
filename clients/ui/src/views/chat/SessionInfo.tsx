// 会话信息弹层：专注呈现当前会话的上下文、用量、进程、模型与目录信息，简洁克制。

import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { useShallow } from "zustand/react/shallow";
import { ContextChart } from "../../components/ContextChart";
import { Icon } from "../../components/Icon";
import { useMountedRef, useSubmitLock } from "../../components/asyncHooks";
import { Button, ProgressBar, StatusDot } from "../../components/controls";
import { compact, selectSession } from "../../state/actions";
import { subscribeHostResume } from "../../state/connection";
import { EMPTY_COLLAB, summarizeCollab } from "../../state/collabModel";
import {
  compactDuration,
  formatCacheSummary,
  fullTime,
  idleCountdownText,
  memorySize,
  modelLabel,
  modelParams,
  relAgo,
  tailPath,
  titleOf,
  tokens,
  VENDOR_NAME,
} from "../../lib/format";
import { refreshProcesses, sleepSession, wakeSession } from "../../state/hubActions";
import { isBusy, useModels, useSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { EMPTY_TIMELINE } from "../../state/timeline";
import type { Session } from "../../state/types";
import { copyText, openWorkspaceTab } from "../../state/ui";
import { useNow } from "../hooks";
import { contextPercent, contextText } from "./TopBar";
import styles from "./ChatView.module.css";

function CreatedAgo({ ts }: { ts: number }) {
  const now = useNow(20_000);
  return <>{relAgo(ts, now)}</>;
}

function IdleCountdown(props: {
  busy: boolean;
  status: Session["status"];
  lastActiveAt: number;
  idleMinutes: number | null;
}) {
  const now = useNow(props.busy ? null : 1000);
  return (
    <>
      {props.busy
        ? "运行中"
        : idleCountdownText(props.status, props.lastActiveAt, now, props.idleMinutes, "compact")}
    </>
  );
}

const PROMPT_CACHE_5M_MS = 5 * 60_000;
const PROMPT_CACHE_1H_MS = 60 * 60_000;

function PromptCacheRow(props: { finishedAt: number | null; windowMs: number }) {
  const { finishedAt, windowMs } = props;
  const [now, setNow] = useState(() => Date.now());
  const valid = finishedAt !== null && Number.isFinite(finishedAt);

  useEffect(() => {
    if (!valid || finishedAt === null) return;
    const sync = () => Date.now();
    const initialNow = sync();
    setNow(initialNow);
    const initialAge = initialNow - finishedAt;
    if (initialAge < 0 || initialAge >= windowMs) return;
    const timer = window.setInterval(() => {
      const nextNow = sync();
      setNow(nextNow);
      const age = nextNow - finishedAt;
      if (age < 0 || age >= windowMs) {
        window.clearInterval(timer);
      }
    }, 1000);
    return () => window.clearInterval(timer);
  }, [valid, finishedAt, windowMs]);

  if (!valid || finishedAt === null) return null;
  const age = now - finishedAt;
  // 拒绝未来时间戳（时钟偏差）与已过期记录，避免虚报满额或卡死在 1s。
  if (age < 0 || age >= windowMs) return null;
  const leftMs = windowMs - age;
  const secs = Math.ceil(leftMs / 1000);
  return (
    <Row label="缓存保鲜">
      <span className={styles.mono}>剩余 {compactDuration(secs * 1000)}</span>
    </Row>
  );
}

function Row(props: { label: string; children: ReactNode; title?: string }) {
  return (
    <div className={styles.ur}>
      <span>{props.label}</span>
      <b title={props.title}>{props.children}</b>
    </div>
  );
}

export function SessionInfo(props: { session: Session; onClose?: () => void }) {
  // 按 session.id 隔离内部状态与提交锁，确保不卸载切换会话时零串态。
  return <SessionInfoBody key={props.session.id} {...props} />;
}

function SessionInfoBody(props: { session: Session; onClose?: () => void }) {
  // 直读 store 最新会话态，避免被上游 TopBar memo 冻结运行态、进程态或模型参数。
  const liveSession = useSession(props.session.id);
  const session = liveSession ?? props.session;
  const models = useModels(session.provider);
  const canCompact = useMesh(
    (s) => s.providers.find((p) => p.kind === session.provider)?.native_compact,
  );
  // 仅订阅统计与上下文采样字段，避免流式文本每 16ms 刷新导致整个弹层与 ContextChart 无效重渲。
  const timelineStats = useMesh(
    useShallow((s) => {
      const t = s.timelines[session.id] ?? EMPTY_TIMELINE;
      return {
        hasUsage: t.hasUsage,
        totalUsage: t.totalUsage,
        turnCount: t.turnCount,
        contextHistory: t.contextHistory,
        contextPeak: t.contextPeak,
        contextCompactions: t.contextCompactions,
      };
    }),
  );
  // 提取 Claude 最近一次带 Prompt Cache 回合的完成时间（纯原始值，避免破坏 selector 稳定引用）。
  const lastCacheFinishedAt = useMesh((s) => {
    if (session.provider !== "claude") return null;
    const entries = s.timelines[session.id]?.entries;
    if (!entries) return null;
    for (let i = entries.length - 1; i >= 0; i -= 1) {
      const e = entries[i];
      if (e?.kind !== "turn" || e.finishedAt === null) continue;
      if ((e.usage?.cache_read_tokens ?? 0) > 0 || (e.usage?.cache_creation_tokens ?? 0) > 0) {
        return e.finishedAt;
      }
      break;
    }
    return null;
  });
  const claudeCacheTtl = useMesh((s) => s.claudeCacheTtl);
  const effectiveCacheWindowMs =
    (session.parent_id ? claudeCacheTtl.subagent : claudeCacheTtl.main) === "1h"
      ? PROMPT_CACHE_1H_MS
      : PROMPT_CACHE_5M_MS;
  const parent = useSession(session.parent_id);
  const collabChildren = useMesh((s) =>
    !session.parent_id ? (s.collabs[session.id] ?? EMPTY_COLLAB) : EMPTY_COLLAB,
  );
  const sessionChildCount = useMesh((s) =>
    !session.parent_id
      ? s.sessions.reduce((n, x) => n + (x.parent_id === session.id ? 1 : 0), 0)
      : 0,
  );
  const childCount = Math.max(collabChildren.length, sessionChildCount);
  const collabStats = useMemo(() => summarizeCollab(collabChildren), [collabChildren]);
  const proc = useMesh((s) => s.processes.find((p) => p.session_id === session.id) ?? null);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const online = useMesh((s) => s.connection.state === "connected");
  const [procAction, setProcAction] = useState<"waking" | "sleeping" | null>(null);
  const procBusyRef = useRef(false);
  const mountedRef = useMountedRef();
  const compactLock = useSubmitLock();
  const alive = session.process_alive || proc !== null;
  const busy = isBusy(session);

  useEffect(() => {
    if (!online) return;
    const isHidden = () => typeof document !== "undefined" && document.hidden;
    const poll = () => {
      if (!isHidden()) void refreshProcesses();
    };
    poll();
    const timer = window.setInterval(poll, 5000);
    const onVis = () => {
      if (!isHidden()) void refreshProcesses();
    };
    document.addEventListener("visibilitychange", onVis);
    const offResume = subscribeHostResume(onVis);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVis);
      offResume();
    };
  }, [online, session.id]);

  const toggleProcess = async () => {
    if (procBusyRef.current) return;
    procBusyRef.current = true;
    const action = alive ? "sleeping" : "waking";
    setProcAction(action);
    try {
      if (action === "sleeping") await sleepSession(session.id);
      else await wakeSession(session.id);
    } finally {
      procBusyRef.current = false;
      if (mountedRef.current) setProcAction(null);
    }
  };

  const hasUsage = timelineStats.hasUsage;
  const totalIn = timelineStats.totalUsage.input_tokens;
  const totalOut = timelineStats.totalUsage.output_tokens;
  const cacheSummary = formatCacheSummary(
    timelineStats.totalUsage.cache_read_tokens,
    timelineStats.totalUsage.cache_creation_tokens,
    "long",
  );
  const pct = contextPercent(session);

  return (
    <>
      <section aria-label="上下文与会话">
        <div className={styles.ur}>
          <span>上下文</span>
          <span className={styles.procAct}>
            <b>{contextText(session)}</b>
            {canCompact ? (
              <Button
                size="xs"
                disabled={!online || session.archived || busy || compactLock.busy}
                onClick={() => compactLock.run(() => compact(session.id))}
              >
                压缩上下文
              </Button>
            ) : null}
          </span>
        </div>
        {pct === null ? null : (
          <div className={styles.meter}>
            <ProgressBar percent={pct} variant="meter" warnAt={75} />
          </div>
        )}
        {timelineStats.contextHistory.length > 0 ? (
          <ContextChart
            points={timelineStats.contextHistory}
            peak={timelineStats.contextPeak}
            compactions={timelineStats.contextCompactions}
            limit={session.context_limit}
            autoCompactThreshold={session.auto_compact_threshold ?? null}
          />
        ) : null}
        {hasUsage ? (
          <Row label="用量">
            <span className={styles.mono}>
              {tokens(totalIn)} 输入 · {tokens(totalOut)} 输出
            </span>
          </Row>
        ) : null}
        {hasUsage && cacheSummary ? (
          <Row label="缓存">
            <span className={styles.mono}>{cacheSummary}</span>
          </Row>
        ) : null}
        {session.provider === "claude" ? (
          <PromptCacheRow finishedAt={lastCacheFinishedAt} windowMs={effectiveCacheWindowMs} />
        ) : null}
        <Row label="回合" title={fullTime(session.created_at)}>
          {timelineStats.turnCount} 轮 · <CreatedAgo ts={session.created_at} />
        </Row>
        <div className={styles.ur}>
          <span>进程</span>
          <span className={styles.procAct}>
            <StatusDot tone={alive ? (busy ? "running" : "online") : "offline"} />
            <span>{alive ? (busy ? "运行中" : "常驻") : "已休眠"}</span>
            <Button
              size="xs"
              disabled={
                !online || procAction !== null || (alive && busy) || (!alive && session.archived)
              }
              title={
                alive && busy
                  ? "运行中无法休眠"
                  : !alive && session.archived
                    ? "已归档会话无法启动"
                    : undefined
              }
              onClick={() => void toggleProcess()}
            >
              {procAction === "sleeping"
                ? "休眠中…"
                : procAction === "waking"
                  ? "启动中…"
                  : alive
                    ? "休眠"
                    : "启动"}
            </Button>
          </span>
        </div>
        {alive && proc ? (
          <>
            <Row label="资源">
              <span className={styles.mono}>
                {proc.pid !== null ? `PID ${proc.pid}` : "—"} · {memorySize(proc.memory_bytes)}
              </span>
            </Row>
            <Row label="闲置">
              <span className={styles.mono}>
                <IdleCountdown
                  busy={busy}
                  status={session.status}
                  lastActiveAt={proc.last_active_at}
                  idleMinutes={idleMinutes}
                />
              </span>
            </Row>
          </>
        ) : null}
        <Row
          label="模型"
          title={modelParams(
            session.model,
            session.effort,
            session.fast,
            session.thinking,
            session.context_tier,
          )}
        >
          {VENDOR_NAME[session.provider]} ·{" "}
          {modelLabel(
            models,
            session.model,
            session.effort,
            session.fast,
            session.thinking,
            session.context_tier,
          )}
        </Row>
        <div className={styles.ur}>
          <span>目录</span>
          {session.cwd ? (
            <button
              type="button"
              className={styles.upath}
              title={session.cwd}
              onClick={() => copyText(session.cwd!, "已复制路径")}
            >
              <span>{tailPath(session.cwd)}</span>
              <Icon name="copy" size={12} />
            </button>
          ) : (
            <b>无项目</b>
          )}
        </div>
        {!session.parent_id && childCount > 0 ? (
          <div className={styles.ur}>
            <span>协作</span>
            <button
              type="button"
              className={styles.upath}
              onClick={() => {
                props.onClose?.();
                openWorkspaceTab(session.id, "collab");
              }}
            >
              <span>
                {collabStats.waiting > 0
                  ? `待处理 ${collabStats.waiting} · 共 ${childCount} 项`
                  : collabStats.running + collabStats.preparing > 0
                    ? `进行中 ${collabStats.running + collabStats.preparing} · 共 ${childCount} 项`
                    : `${childCount} 项`}
              </span>
              <Icon name="chevR" size={12} />
            </button>
          </div>
        ) : null}
        {session.parent_id ? (
          <div className={styles.ur}>
            <span>来源</span>
            {parent ? (
              <button
                type="button"
                className={styles.upath}
                onClick={() => {
                  props.onClose?.();
                  selectSession(parent.id);
                }}
              >
                <span>{titleOf(parent)}</span>
                <Icon name="chevR" size={12} />
              </button>
            ) : (
              <span className={styles.mono}>{session.parent_id.slice(0, 8)}</span>
            )}
          </div>
        ) : null}
      </section>
    </>
  );
}

// 会话信息弹层：分为「上下文与会话」与「官方额度」两大区块，信息紧凑克制。

import { useEffect, useState, type ReactNode } from "react";
import { ContextChart } from "../../components/ContextChart";
import { Icon } from "../../components/Icon";
import { Button, ProgressBar, StatusDot } from "../../components/controls";
import { MenuSep } from "../../components/overlays";
import { compact, selectSession } from "../../state/actions";
import {
  compactDuration,
  fullTime,
  memorySize,
  modelLabel,
  modelParams,
  relAgo,
  sessionDir,
  tailPath,
  titleOf,
  tokens,
  VENDOR_NAME,
} from "../../state/format";
import { refreshProcesses, sleepSession, wakeSession } from "../../state/hubActions";
import { isBusy, useModels, useSession, useTimeline } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { copyText } from "../../state/ui";
import { useNow } from "../hooks";
import { QuotaPopover } from "./QuotaPopover";
import { contextPercent, contextText } from "./TopBar";
import styles from "./TopBar.module.css";

function Row(props: { label: string; children: ReactNode; title?: string }) {
  return (
    <div className={styles.ur}>
      <span>{props.label}</span>
      <b title={props.title}>{props.children}</b>
    </div>
  );
}

export function SessionInfo(props: { session: Session; onClose?: () => void }) {
  const { session } = props;
  const models = useModels(session.provider);
  const canCompact = useMesh(
    (s) => s.providers.find((p) => p.kind === session.provider)?.native_compact,
  );
  const timeline = useTimeline(session.id);
  const parent = useSession(session.parent_id);
  const proc = useMesh((s) => s.processes.find((p) => p.session_id === session.id) ?? null);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const online = useMesh((s) => s.connection.state === "connected");
  const [procBusy, setProcBusy] = useState(false);
  const [compacting, setCompacting] = useState(false);
  const alive = session.process_alive || proc !== null;
  const busy = isBusy(session);
  const now = useNow(alive ? 1000 : 20_000);

  useEffect(() => {
    if (!online) return;
    void refreshProcesses();
    const timer = window.setInterval(() => void refreshProcesses(), 5000);
    return () => window.clearInterval(timer);
  }, [online, session.id]);

  const toggleProcess = async () => {
    setProcBusy(true);
    try {
      if (alive) await sleepSession(session.id);
      else await wakeSession(session.id);
    } finally {
      setProcBusy(false);
    }
  };

  const idleText = () => {
    if (busy) return "运行中";
    if (!proc) return "—";
    const idleMs = Math.max(0, now - proc.last_active_at);
    const elapsed = compactDuration(idleMs);
    if (!idleMinutes || idleMinutes <= 0) return elapsed;
    const remainMs = Math.max(0, idleMinutes * 60_000 - idleMs);
    return remainMs === 0
      ? `${elapsed} · 即将休眠`
      : `${elapsed} · ${compactDuration(remainMs)} 后休眠`;
  };

  const hasUsage = timeline.hasUsage;
  const totalIn = timeline.totalUsage.input_tokens;
  const totalOut = timeline.totalUsage.output_tokens;
  const totalCacheRead = timeline.totalUsage.cache_read_tokens;
  const totalCacheWrite = timeline.totalUsage.cache_creation_tokens;
  const cacheSummary = [
    totalCacheRead > 0 ? `命中 ${tokens(totalCacheRead)}` : null,
    totalCacheWrite > 0 ? `写入 ${tokens(totalCacheWrite)}` : null,
  ]
    .filter(Boolean)
    .join(" · ");

  const dataDir = useMesh((s) =>
    s.connection.state === "connected" ? s.connection.server.data_dir : null,
  );
  const dir = sessionDir(session, dataDir);
  const pct = contextPercent(session);

  return (
    <>
      <section aria-label="上下文与会话">
        <div className={styles.uh}>
          <span>上下文与会话</span>
          {canCompact ? (
            <Button
              size="xs"
              disabled={!online || session.archived || busy || compacting}
              onClick={async () => {
                setCompacting(true);
                try {
                  await compact(session.id);
                } finally {
                  setCompacting(false);
                }
              }}
            >
              压缩上下文
            </Button>
          ) : null}
        </div>
        <Row label="上下文">{contextText(session)}</Row>
        {pct === null ? null : (
          <div className={styles.meter}>
            <ProgressBar percent={pct} variant="meter" warnAt={75} />
          </div>
        )}
        {timeline.contextHistory.length > 0 ? (
          <ContextChart
            points={timeline.contextHistory}
            peak={timeline.contextPeak}
            compactions={timeline.contextCompactions}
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
        <Row label="回合" title={fullTime(session.created_at)}>
          {timeline.turnCount} 轮 · {relAgo(session.created_at, now)}
        </Row>
        <div className={styles.ur}>
          <span>进程</span>
          <span className={styles.procAct}>
            <StatusDot tone={alive ? (busy ? "running" : "online") : "offline"} />
            <span>{alive ? (busy ? "运行中" : "常驻") : "已休眠"}</span>
            <Button
              size="xs"
              disabled={!online || procBusy || (alive && busy)}
              title={alive && busy ? "运行中无法休眠" : undefined}
              onClick={() => void toggleProcess()}
            >
              {procBusy ? (alive ? "休眠中…" : "启动中…") : alive ? "休眠" : "启动"}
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
              <span className={styles.mono}>{idleText()}</span>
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
          {modelLabel(models, session.model, session.effort, session.fast, session.thinking)}
        </Row>
        <div className={styles.ur}>
          <span>目录</span>
          <button
            type="button"
            className={styles.upath}
            title={dir}
            onClick={() => copyText(dir, "已复制路径")}
          >
            <span>{tailPath(dir)}</span>
            <Icon name="copy" size={12} />
          </button>
        </div>
        {session.parent_id ? (
          <div className={styles.ur}>
            <span>来源</span>
            {parent ? (
              <button
                type="button"
                className={styles.upath}
                onClick={() => selectSession(parent.id)}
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
      <MenuSep />
      <QuotaPopover
        currentProvider={session.provider}
        currentModel={session.model}
        onClose={props.onClose}
      />
    </>
  );
}

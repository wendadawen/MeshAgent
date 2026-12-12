// 会话信息弹层：用量、运行参数、子会话编组（或子会话的来源）。

import { useEffect, useState, type ReactNode } from "react";
import { ContextChart } from "../../components/ContextChart";
import { Icon } from "../../components/Icon";
import { Button, ProgressBar, StatusDot } from "../../components/controls";
import { MenuSep } from "../../components/overlays";
import { compact, selectSession } from "../../state/actions";
import {
  formatUsd,
  fullTime,
  idleCountdownText,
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
import { copyText, openDialog } from "../../state/ui";
import { useNow } from "../hooks";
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

export function SessionInfo(props: { session: Session }) {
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
    return idleCountdownText(session.status, proc.last_active_at, now, idleMinutes, "paren");
  };
  const hasUsage = timeline.hasUsage;
  const totalIn = timeline.totalUsage.input_tokens;
  const totalOut = timeline.totalUsage.output_tokens;
  const totalCacheRead = timeline.totalUsage.cache_read_tokens;
  const totalCacheWrite = timeline.totalUsage.cache_creation_tokens;
  const dataDir = useMesh((s) =>
    s.connection.state === "connected" ? s.connection.server.data_dir : null,
  );
  const dir = sessionDir(session, dataDir);
  const pct = contextPercent(session);

  return (
    <>
      <div className={styles.uh}>
        用量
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
      <Row label="tokens">
        {hasUsage
          ? totalCacheRead > 0
            ? `${tokens(totalIn)} 输入（含 ${tokens(totalCacheRead)} 缓存）· ${tokens(totalOut)} 输出`
            : `${tokens(totalIn)} 输入 · ${tokens(totalOut)} 输出`
          : "—"}
      </Row>
      {hasUsage && totalCacheWrite > 0 ? (
        <Row label="缓存写入">{tokens(totalCacheWrite)}</Row>
      ) : null}
      <Row label="费用">{formatUsd(timeline.totalUsage.cost_usd_micros)}</Row>
      <Row label="回合" title={fullTime(session.created_at)}>
        {timeline.turnCount} 轮 · 创建于 {relAgo(session.created_at, now)}
      </Row>
      <MenuSep />
      <div className={styles.uh}>运行</div>
      <div className={styles.ur}>
        <span>后台进程</span>
        <span className={styles.procAct}>
          <StatusDot tone={alive ? (busy ? "running" : "online") : "offline"} />
          <span>{alive ? (busy ? "运行中" : "常驻中") : "已休眠"}</span>
          <Button
            size="xs"
            disabled={!online || procBusy || (alive && busy)}
            title={alive && busy ? "会话运行中，请先打断后再休眠" : undefined}
            onClick={() => void toggleProcess()}
          >
            {procBusy ? (alive ? "休眠中…" : "启动中…") : alive ? "休眠" : "启动"}
          </Button>
        </span>
      </div>
      {alive && proc ? (
        <>
          <Row label="PID / 内存">
            <span className={styles.mono}>
              {proc.pid !== null ? `PID ${proc.pid}` : "—"} · {memorySize(proc.memory_bytes)}
            </span>
          </Row>
          <Row label="闲置">{idleText()}</Row>
        </>
      ) : null}
      <Row label="Agent">{VENDOR_NAME[session.provider]}</Row>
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
      <MenuSep />
      {session.parent_id ? (
        <>
          <div className={styles.uh}>来源</div>
          <div className={styles.ur}>
            <span>父会话</span>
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
              <span>{session.parent_id.slice(0, 8)}</span>
            )}
          </div>
          {session.worktree_branch ? <Row label="隔离分支">{session.worktree_branch}</Row> : null}
        </>
      ) : (
        <>
          <div className={styles.uh}>
            子会话编组
            <Button size="xs" onClick={() => openDialog({ kind: "roster", sessionId: session.id })}>
              {session.roster.rows.length > 0 ? "编辑" : "配置"}
            </Button>
          </div>
          {session.roster.rows.length === 0 ? (
            <div className={styles.unote}>未配置，不会拉起子会话</div>
          ) : (
            <>
              <Row label="模板 / 并发">
                {session.roster.rows.length} 行 · 上限{" "}
                {session.roster.rows.reduce((sum, r) => sum + r.count, 0)}
              </Row>
              <Row label="无输出唤醒">
                {session.roster.silent_wake_minutes > 0
                  ? `${session.roster.silent_wake_minutes} 分钟`
                  : "已关闭"}
              </Row>
              {session.roster.rows.map((row) => (
                <Row key={row.id} label={VENDOR_NAME[row.provider]}>
                  {row.model} ×{row.count}
                </Row>
              ))}
            </>
          )}
        </>
      )}
    </>
  );
}

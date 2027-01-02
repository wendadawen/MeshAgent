// Hub 服务页的「后台进程」卡片：实时列出存活的 CLI 子进程（PID、内存、闲置时长），支持逐条休眠与手动启动。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { VendorMark } from "../../components/Icon";
import { useKeyedLock } from "../../components/asyncHooks";
import { Button, StatusDot } from "../../components/controls";
import { selectSession } from "../../state/actions";
import { idleCountdownText, formatBytes, modelLabel, titleOf, VENDOR_NAME } from "../../lib/format";
import { refreshProcesses, sleepSession, wakeSession } from "../../state/hubActions";
import { isStatusBusy, type SessionProcessInfo } from "../../state/types";
import { useMesh } from "../../state/store";
import { useNow } from "../hooks";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import procStyles from "./SettingsPages.module.css";
import styles from "./Settings.module.css";

function ProcMeta(props: { proc: SessionProcessInfo; idleMinutes: number | null }) {
  const { proc } = props;
  const now = useNow(isStatusBusy(proc.status) ? null : 1000);
  const meta = [
    proc.pid !== null ? `PID ${proc.pid}` : null,
    formatBytes(proc.memory_bytes),
    idleCountdownText(proc.status, proc.last_active_at, now, props.idleMinutes, "dot"),
  ];
  return <small>{meta.filter(Boolean).join(" · ")}</small>;
}

export function ProcessCard(props: { online: boolean }) {
  const hubId = useMesh((s) => s.hubId);
  const processes = useMesh((s) => s.processes);
  const sessions = useMesh((s) => s.sessions);
  const providers = useMesh((s) => s.providers);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const { busyKeys, run: runProc, reset: resetProc } = useKeyedLock();
  const [showSleeping, setShowSleeping] = useState(false);
  const pollInFlightRef = useRef<{ hubId: string | null; active: boolean }>({
    hubId: null,
    active: false,
  });

  // 仅在切换 Hub 时重置动作锁，避免 online 抖动提前释放仍在途的休眠/唤醒锁。
  useEffect(() => {
    resetProc();
    pollInFlightRef.current = { hubId, active: false };
  }, [hubId, resetProc]);

  const pollOnce = useCallback(() => {
    if (document.hidden) return;
    if (pollInFlightRef.current.active && pollInFlightRef.current.hubId === hubId) return;
    const token = { hubId, active: true };
    pollInFlightRef.current = token;
    void refreshProcesses().finally(() => {
      if (pollInFlightRef.current === token) token.active = false;
    });
  }, [hubId]);

  useEffect(() => {
    if (!props.online) return;
    pollOnce();
    const timer = window.setInterval(pollOnce, 5000);
    const onVisibility = () => {
      pollOnce();
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [props.online, pollOnce]);

  const sleepingSessions = useMemo(
    () => sessions.filter((s) => !s.archived && !s.process_alive),
    [sessions],
  );

  const toggling = (sessionId: string) =>
    busyKeys.has(`sleep:${sessionId}`) || busyKeys.has(`wake:${sessionId}`);

  const runOne = (
    sessionId: string,
    kind: "sleep" | "wake",
    action: (id: string) => Promise<void>,
  ) => {
    if (!props.online || toggling(sessionId)) return;
    runProc(`${kind}:${sessionId}`, () => action(sessionId));
  };

  const action = (
    sessionId: string,
    kind: "sleep" | "wake",
    label: string,
    run: (id: string) => Promise<void>,
  ) => (
    <Button
      size="xs"
      variant="link"
      disabled={!props.online || toggling(sessionId)}
      onClick={() => runOne(sessionId, kind, run)}
    >
      {busyKeys.has(`${kind}:${sessionId}`) ? `${label}中…` : label}
    </Button>
  );
  const titleLink = (sessionId: string, title: string) => (
    <b>
      <button
        type="button"
        className={procStyles.procLink}
        onClick={() => selectSession(sessionId)}
      >
        {title}
      </button>
    </b>
  );

  const totalMemoryBytes = processes.reduce(
    (sum, p) =>
      sum +
      (p.memory_bytes !== null && Number.isFinite(p.memory_bytes) && p.memory_bytes > 0
        ? p.memory_bytes
        : 0),
    0,
  );
  const groupTitle =
    processes.length > 0
      ? totalMemoryBytes > 0
        ? `后台进程 · ${processes.length} · ${formatBytes(totalMemoryBytes)}`
        : `后台进程 · ${processes.length}`
      : "后台进程";

  return (
    <>
      <Group title={groupTitle} />
      <Card>
        {processes.length === 0 && sleepingSessions.length === 0 ? <EmptyRow>无</EmptyRow> : null}
        {processes.map((proc) => {
          const busy = isStatusBusy(proc.status);
          return (
            <div key={proc.session_id} className={styles.row}>
              <StatusDot tone={busy ? "running" : "online"} />
              <VendorMark kind={proc.provider} title={VENDOR_NAME[proc.provider]} />
              <div className={styles.rowText}>
                {titleLink(proc.session_id, proc.session_title || "新会话")}
                <ProcMeta proc={proc} idleMinutes={idleMinutes} />
              </div>
              {busy ? null : action(proc.session_id, "sleep", "休眠", sleepSession)}
            </div>
          );
        })}
        {sleepingSessions.length > 0 ? (
          <Row
            label="已休眠会话"
            expanded={showSleeping}
            onClick={() => setShowSleeping((v) => !v)}
          >
            <Value>{sleepingSessions.length}</Value>
          </Row>
        ) : null}
        {showSleeping
          ? sleepingSessions.map((s) => (
              <div key={s.id} className={styles.row}>
                <VendorMark kind={s.provider} title={VENDOR_NAME[s.provider]} />
                <div className={styles.rowText}>
                  {titleLink(s.id, titleOf(s))}
                  <small>
                    {modelLabel(
                      providers.find((p) => p.kind === s.provider)?.models ?? [],
                      s.model,
                      s.effort,
                      s.fast,
                      s.thinking,
                      s.context_tier,
                    )}
                  </small>
                </div>
                {action(s.id, "wake", "启动", wakeSession)}
              </div>
            ))
          : null}
      </Card>
    </>
  );
}

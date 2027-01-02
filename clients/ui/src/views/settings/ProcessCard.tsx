// Hub 服务页的「后台进程」卡片：实时列出存活的 CLI 子进程（PID、内存、闲置时长），支持逐条休眠与手动启动。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { useKeyedLock } from "../../components/asyncHooks";
import { Button, StatusDot } from "../../components/controls";
import { selectSession } from "../../state/actions";
import { idleCountdownText, formatBytes, modelLabel, titleOf, VENDOR_NAME } from "../../lib/format";
import { refreshProcesses, sleepSession, wakeSession } from "../../state/hubActions";
import { isStatusBusy } from "../../state/types";
import { useMesh } from "../../state/store";
import { useHubActionLock, useNow } from "../hooks";
import { Card, EmptyRow, Group } from "./parts";
import procStyles from "./SettingsPages.module.css";
import styles from "./Settings.module.css";

function ProcIdleMeta(props: {
  busy: boolean;
  providerLabel: string;
  pid: number | null;
  memoryBytes: number | null;
  status: Parameters<typeof idleCountdownText>[0];
  lastActiveAt: number;
  idleMinutes: number | null;
}) {
  const now = useNow(props.busy ? null : 1000);
  const meta = [
    props.providerLabel,
    props.pid !== null ? `PID ${props.pid}` : null,
    `内存 ${formatBytes(props.memoryBytes)}`,
    idleCountdownText(props.status, props.lastActiveAt, now, props.idleMinutes, "dot"),
  ]
    .filter(Boolean)
    .join(" · ");
  return <small className={styles.mono}>{meta}</small>;
}

export function ProcessCard(props: { online: boolean }) {
  const hubId = useMesh((s) => s.hubId);
  const processes = useMesh((s) => s.processes);
  const sessions = useMesh((s) => s.sessions);
  const providers = useMesh((s) => s.providers);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const { busyKeys, run: runProc, reset: resetProc } = useKeyedLock();
  const refreshLock = useHubActionLock<"refresh">();
  const [showSleeping, setShowSleeping] = useState(false);
  const pollInFlightRef = useRef<{ hubId: string | null; active: boolean }>({
    hubId: null,
    active: false,
  });

  // 仅在切换 Hub 时重置动作锁，避免 online 抖动提前释放仍在途的休眠/唤醒/刷新锁。
  useEffect(() => {
    resetProc();
    refreshLock.reset();
    pollInFlightRef.current = { hubId, active: false };
  }, [hubId, resetProc, refreshLock.reset]);

  const pollOnce = useCallback(() => {
    if (document.hidden) return;
    if (pollInFlightRef.current.active && pollInFlightRef.current.hubId === hubId) return;
    if (refreshLock.busyKeyRef.current !== null) return;
    const token = { hubId, active: true };
    pollInFlightRef.current = token;
    void refreshProcesses().finally(() => {
      if (pollInFlightRef.current === token) token.active = false;
    });
  }, [hubId, refreshLock.busyKeyRef]);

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

  const handleRefresh = async () => {
    if (!props.online) return;
    await refreshLock.run("refresh", refreshProcesses);
  };

  const runOne = (
    sessionId: string,
    kind: "sleep" | "wake",
    action: (id: string) => Promise<void>,
  ) => {
    if (!props.online || busyKeys.has(`sleep:${sessionId}`) || busyKeys.has(`wake:${sessionId}`)) {
      return;
    }
    runProc(`${kind}:${sessionId}`, () => action(sessionId));
  };

  const refreshing = refreshLock.busy;

  return (
    <>
      <Group
        title={`后台进程（${processes.length}）`}
        extra={
          <Button
            size="xs"
            disabled={!props.online || refreshing}
            onClick={() => void handleRefresh()}
          >
            <Icon name="refresh" size={12} spin={refreshing} />
            {refreshing ? "刷新中…" : "刷新"}
          </Button>
        }
      />
      <Card>
        {processes.length === 0 ? (
          <EmptyRow>暂无运行中进程</EmptyRow>
        ) : (
          processes.map((proc) => {
            const busy = isStatusBusy(proc.status);
            const title = proc.session_title || "新会话";
            const sleeping = busyKeys.has(`sleep:${proc.session_id}`);
            const rowBusy = sleeping || busyKeys.has(`wake:${proc.session_id}`);
            return (
              <div key={proc.session_id} className={styles.row}>
                <StatusDot tone={busy ? "running" : "online"} />
                <VendorMark kind={proc.provider} title={VENDOR_NAME[proc.provider]} />
                <div className={styles.rowText}>
                  <b>
                    <button
                      type="button"
                      className={procStyles.procLink}
                      onClick={() => selectSession(proc.session_id)}
                    >
                      {title}
                    </button>
                  </b>
                  <ProcIdleMeta
                    busy={busy}
                    providerLabel={VENDOR_NAME[proc.provider]}
                    pid={proc.pid}
                    memoryBytes={proc.memory_bytes}
                    status={proc.status}
                    lastActiveAt={proc.last_active_at}
                    idleMinutes={idleMinutes}
                  />
                </div>
                <Button
                  size="xs"
                  disabled={!props.online || busy || rowBusy}
                  title={busy ? "运行中无法休眠" : "休眠进程"}
                  onClick={() => runOne(proc.session_id, "sleep", sleepSession)}
                >
                  {sleeping ? "休眠中…" : "休眠"}
                </Button>
              </div>
            );
          })
        )}
      </Card>

      {sleepingSessions.length > 0 ? (
        <>
          <Group
            title={`已休眠会话（${sleepingSessions.length}）`}
            extra={
              <Button size="xs" onClick={() => setShowSleeping((v) => !v)}>
                {showSleeping ? "收起" : "展开"}
              </Button>
            }
          />
          {showSleeping ? (
            <Card>
              {sleepingSessions.map((s) => {
                const waking = busyKeys.has(`wake:${s.id}`);
                const rowBusy = waking || busyKeys.has(`sleep:${s.id}`);
                return (
                  <div key={s.id} className={styles.row}>
                    <VendorMark kind={s.provider} title={VENDOR_NAME[s.provider]} />
                    <div className={styles.rowText}>
                      <b>
                        <button
                          type="button"
                          className={procStyles.procLink}
                          onClick={() => selectSession(s.id)}
                        >
                          {titleOf(s)}
                        </button>
                      </b>
                      <small>
                        {VENDOR_NAME[s.provider]} ·{" "}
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
                    <Button
                      size="xs"
                      disabled={!props.online || rowBusy}
                      onClick={() => runOne(s.id, "wake", wakeSession)}
                    >
                      {waking ? "启动中…" : "启动"}
                    </Button>
                  </div>
                );
              })}
            </Card>
          ) : null}
        </>
      ) : null}
    </>
  );
}

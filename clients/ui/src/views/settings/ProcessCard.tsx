// Hub 服务页的「后台进程」卡片：实时列出存活的 CLI 子进程（PID、内存、闲置时长），支持单条休眠、一键休眠与手动启动。

import { useEffect, useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, StatusDot } from "../../components/controls";
import { selectSession } from "../../state/actions";
import {
  idleCountdownText,
  memorySize,
  modelLabel,
  titleOf,
  VENDOR_NAME,
} from "../../state/format";
import {
  refreshProcesses,
  sleepIdleSessions,
  sleepSession,
  wakeSession,
} from "../../state/hubActions";
import { isStatusBusy } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { useNow } from "../hooks";
import { Card, EmptyRow, Group } from "./parts";
import styles from "./Settings.module.css";

export function ProcessCard(props: { online: boolean; canSleepAll: boolean }) {
  const processes = useMesh((s) => s.processes);
  const sessions = useMesh((s) => s.sessions);
  const providers = useMesh((s) => s.providers);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [sleepingAll, setSleepingAll] = useState(false);
  const [showSleeping, setShowSleeping] = useState(false);
  const now = useNow(processes.length > 0 ? 1000 : null);

  useEffect(() => {
    if (!props.online) return;
    void refreshProcesses();
    const timer = window.setInterval(() => void refreshProcesses(), 5000);
    return () => window.clearInterval(timer);
  }, [props.online]);

  const idleCount = useMemo(
    () => processes.filter((p) => !isStatusBusy(p.status)).length,
    [processes],
  );
  const sleepingSessions = useMemo(
    () => sessions.filter((s) => !s.archived && !s.process_alive),
    [sessions],
  );

  const runOne = async (sessionId: string, action: (id: string) => Promise<void>) => {
    setBusyId(sessionId);
    try {
      await action(sessionId);
    } finally {
      setBusyId(null);
    }
  };

  const runSleepAll = async () => {
    setSleepingAll(true);
    try {
      await sleepIdleSessions();
    } finally {
      setSleepingAll(false);
    }
  };

  return (
    <>
      <Group
        title={`后台进程（${processes.length}）`}
        extra={
          <div className={styles.inline}>
            <Button size="xs" disabled={!props.online} onClick={() => void refreshProcesses()}>
              <Icon name="refresh" size={12} />
              刷新
            </Button>
            {props.canSleepAll ? (
              <Button
                size="xs"
                disabled={!props.online || idleCount === 0 || sleepingAll}
                onClick={() => void runSleepAll()}
              >
                全部休眠空闲
              </Button>
            ) : null}
          </div>
        }
      />
      <Card>
        {processes.length === 0 ? (
          <EmptyRow>当前没有常驻后台进程（全部已休眠）</EmptyRow>
        ) : (
          processes.map((proc) => {
            const busy = isStatusBusy(proc.status);
            const title = proc.session_title || "新会话";
            const meta = [
              VENDOR_NAME[proc.provider],
              proc.pid !== null ? `PID ${proc.pid}` : null,
              `内存 ${memorySize(proc.memory_bytes)}`,
              idleCountdownText(proc.status, proc.last_active_at, now, idleMinutes, "dot"),
            ]
              .filter(Boolean)
              .join(" · ");
            return (
              <div key={proc.session_id} className={styles.row}>
                <StatusDot tone={busy ? "running" : "online"} />
                <VendorMark kind={proc.provider} title={VENDOR_NAME[proc.provider]} />
                <div className={styles.rowText}>
                  <b>
                    <button
                      type="button"
                      className={styles.procLink}
                      onClick={() => selectSession(proc.session_id)}
                    >
                      {title}
                    </button>
                  </b>
                  <small className={styles.mono}>{meta}</small>
                </div>
                <Button
                  size="xs"
                  disabled={!props.online || busy || busyId === proc.session_id}
                  title={busy ? "会话正在运行，请先打断后再休眠" : "关闭常驻子进程并保留对话"}
                  onClick={() => void runOne(proc.session_id, sleepSession)}
                >
                  休眠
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
              {sleepingSessions.map((s) => (
                <div key={s.id} className={styles.row}>
                  <StatusDot tone="offline" />
                  <VendorMark kind={s.provider} title={VENDOR_NAME[s.provider]} />
                  <div className={styles.rowText}>
                    <b>
                      <button
                        type="button"
                        className={styles.procLink}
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
                      )}
                    </small>
                  </div>
                  <Button
                    size="xs"
                    disabled={!props.online || busyId === s.id}
                    onClick={() => void runOne(s.id, wakeSession)}
                  >
                    {busyId === s.id ? "启动中…" : "启动"}
                  </Button>
                </div>
              ))}
            </Card>
          ) : null}
        </>
      ) : null}
    </>
  );
}

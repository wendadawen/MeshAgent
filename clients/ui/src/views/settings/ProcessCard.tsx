// Hub 服务页的「后台进程」卡片：实时列出存活的 CLI 子进程（PID、内存、闲置时长），支持逐条休眠与手动启动。

import { useEffect, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { useMountedRef } from "../../components/asyncHooks";
import { Button, StatusDot } from "../../components/controls";
import { selectSession } from "../../state/actions";
import * as conn from "../../state/connection";
import {
  idleCountdownText,
  memorySize,
  modelLabel,
  titleOf,
  VENDOR_NAME,
} from "../../state/format";
import { refreshProcesses, sleepSession, wakeSession } from "../../state/hubActions";
import { isStatusBusy } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { useNow } from "../hooks";
import { Card, EmptyRow, Group } from "./parts";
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
    `内存 ${memorySize(props.memoryBytes)}`,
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
  const [busyActions, setBusyActions] = useState<ReadonlyMap<string, "sleep" | "wake">>(
    () => new Map(),
  );
  const busyRef = useRef<Map<string, "sleep" | "wake">>(new Map());
  const [refreshing, setRefreshing] = useState(false);
  const refreshingRef = useRef(false);
  const mountedRef = useMountedRef();
  const [showSleeping, setShowSleeping] = useState(false);

  useEffect(() => {
    busyRef.current.clear();
    refreshingRef.current = false;
    setBusyActions(new Map());
    setRefreshing(false);
  }, [hubId, props.online]);

  useEffect(() => {
    if (!props.online) return;
    void refreshProcesses();
    const timer = window.setInterval(() => void refreshProcesses(), 5000);
    return () => window.clearInterval(timer);
  }, [props.online]);

  const sleepingSessions = useMemo(
    () => sessions.filter((s) => !s.archived && !s.process_alive),
    [sessions],
  );

  const handleRefresh = async () => {
    if (!props.online || refreshingRef.current) return;
    const epoch = conn.currentHubEpoch();
    refreshingRef.current = true;
    setRefreshing(true);
    try {
      await refreshProcesses();
    } finally {
      if (conn.isHubEpoch(epoch)) {
        refreshingRef.current = false;
        if (mountedRef.current) setRefreshing(false);
      }
    }
  };

  const runOne = async (
    sessionId: string,
    kind: "sleep" | "wake",
    action: (id: string) => Promise<void>,
  ) => {
    if (busyRef.current.has(sessionId)) return;
    const epoch = conn.currentHubEpoch();
    busyRef.current.set(sessionId, kind);
    setBusyActions(new Map(busyRef.current));
    try {
      await action(sessionId);
    } finally {
      if (conn.isHubEpoch(epoch)) {
        busyRef.current.delete(sessionId);
        if (mountedRef.current) setBusyActions(new Map(busyRef.current));
      }
    }
  };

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
            const actionKind = busyActions.get(proc.session_id);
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
                  disabled={!props.online || busy || actionKind !== undefined}
                  title={busy ? "运行中无法休眠" : "休眠进程"}
                  onClick={() => void runOne(proc.session_id, "sleep", sleepSession)}
                >
                  {actionKind === "sleep" ? "休眠中…" : "休眠"}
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
                        s.context_tier,
                      )}
                    </small>
                  </div>
                  <Button
                    size="xs"
                    disabled={!props.online || busyActions.has(s.id)}
                    onClick={() => void runOne(s.id, "wake", wakeSession)}
                  >
                    {busyActions.get(s.id) === "wake" ? "启动中…" : "启动"}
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

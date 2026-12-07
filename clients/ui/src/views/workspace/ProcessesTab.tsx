// 工作区「进程」标签页：实时观测当前会话 Agent CLI 及终端派生的真实 OS 子进程树，管理员可安全终止非根子进程。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import { reportError } from "../../state/errors";
import { memorySize } from "../../state/format";
import { useMesh } from "../../state/store";
import type { Session, SessionProcessEntry } from "../../state/types";
import { killSessionProcess, listSessionProcessTree } from "../../state/workspace";
import { useConfirmAction } from "../hooks";
import styles from "./ProcessesTab.module.css";

function cpuText(tenths: number): string {
  return `${(tenths / 10).toFixed(1)}%`;
}

export function ProcessesTab(props: { session: Session }) {
  const { session } = props;
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const connected = useMesh((s) => s.connection.state === "connected");
  const [list, setList] = useState<SessionProcessEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const [killingPid, setKillingPid] = useState<number | null>(null);
  const killConfirm = useConfirmAction();
  const mountedRef = useRef(true);
  const reqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const refresh = useCallback(async () => {
    if (!connected) return;
    const seq = (reqRef.current += 1);
    setLoading(true);
    try {
      const items = await listSessionProcessTree(session.id);
      if (mountedRef.current && reqRef.current === seq) setList(items);
    } catch (err) {
      if (mountedRef.current && reqRef.current === seq) reportError(err);
    } finally {
      if (mountedRef.current && reqRef.current === seq) setLoading(false);
    }
  }, [session.id, connected]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const handleKill = async (pid: number) => {
    setKillingPid(pid);
    try {
      await killSessionProcess(session.id, pid);
      await refresh();
    } catch (err) {
      reportError(err);
    } finally {
      if (mountedRef.current) setKillingPid(null);
    }
  };

  return (
    <div className={styles.root}>
      <div className={styles.header}>
        <span className={styles.summary}>
          {list.length > 0 ? `${list.length} 个运行中进程` : "会话进程树"}
        </span>
        <IconButton title="刷新" disabled={loading || !connected} onClick={() => void refresh()}>
          <Icon name="refresh" size={14} />
        </IconButton>
      </div>

      <div className={styles.list}>
        {loading && list.length === 0 ? (
          <div className={styles.empty}>正在扫描…</div>
        ) : list.length === 0 ? (
          <div className={styles.empty}>暂无活跃进程</div>
        ) : (
          list.map((p) => {
            const key = String(p.pid);
            const armed = killConfirm.armed === key;
            return (
              <div
                key={p.pid}
                className={p.is_root ? styles.row : `${styles.row} ${styles.childRow}`}
              >
                <div className={styles.rowTop}>
                  <Tag accent={p.source === "agent"}>{p.source === "agent" ? "Agent" : "终端"}</Tag>
                  <span className={styles.pid}>PID {p.pid}</span>
                  <span className={styles.stat}>CPU {cpuText(p.cpu_percent_tenths)}</span>
                  <span className={styles.stat}>{memorySize(p.memory_bytes)}</span>
                  <span className={styles.stat}>{p.elapsed}</span>
                  {!p.is_root && isAdmin ? (
                    <Button
                      size="xs"
                      variant={armed ? "danger" : undefined}
                      disabled={killingPid === p.pid}
                      onClick={() => killConfirm.trigger(key, () => void handleKill(p.pid))}
                    >
                      {killingPid === p.pid ? "终止中…" : armed ? "确认终止" : "终止"}
                    </Button>
                  ) : null}
                </div>
                <div className={styles.cmd} title={p.command}>
                  {p.command}
                </div>
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}

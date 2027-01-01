// 「Hub 服务」设置子页：启停、重启换新（忙碌二次确认）、运行信息、进程与存储卡片。

import { useCallback, useEffect, useRef, useState } from "react";
import { useMountedRef } from "../../components/asyncHooks";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { Button, Select, StatusDot } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import { formatBytes } from "../../lib/format";
import type { HubStorageStats } from "../../protocol";
import * as conn from "../../state/connection";
import { reportError } from "../../state/errors";
import * as hubActions from "../../state/hubActions";
import { isOnThisMachine } from "../../state/localHub";
import { currentHubEpoch, isHubEpoch } from "../../state/rpc";
import { useHubStatus } from "../../state/selectors";
import { toast, useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import { countActiveSessions } from "../../state/updater";
import { cleanupHubStorage, loadHubStorage } from "../../state/workspace";
import { useConfirmAction, useHubActionLock, useModalBack } from "../hooks";
import { formatActiveWorkNote, resolveLocalActiveWork } from "../useUpdateAction";
import { Card, Group, Row, Value } from "./parts";
import { ProcessCard } from "./ProcessCard";
import { ServerLogModal } from "./ServerLogModal";
import hubStyles from "./HubPages.module.css";
import styles from "./Settings.module.css";

const CLEANUP_HINT = "保留对话与登录态";

function formatStorageBreakdown(stats: HubStorageStats): string {
  return [
    `数据库 ${formatBytes(stats.db_bytes)}`,
    `浏览器缓存 ${formatBytes(stats.browser_cache_bytes)}`,
    `网页快照 ${formatBytes(stats.browser_output_bytes)}`,
    `日志 ${formatBytes(stats.logs_bytes)}`,
    `附件及其他 ${formatBytes(stats.other_bytes)}`,
  ].join(" · ");
}

function cleanupToastText(reclaimedBytes: number, purgedZombieSessions: number): string {
  const base = reclaimedBytes > 0 ? `已释放 ${formatBytes(reclaimedBytes)}` : "无可释放缓存";
  return purgedZombieSessions > 0 ? `${base} · 清理 ${purgedZombieSessions} 条无效会话` : base;
}

/** Hub 服务页的「存储空间」卡片：展示数据目录分项占用并提供安全的一键瘦身操作。 */
export function StorageCard(props: { online: boolean }) {
  const { online } = props;
  const hubId = useMesh((s) => s.hubId);
  const [stats, setStats] = useState<HubStorageStats | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const reqSeqRef = useRef(0);
  const mountedRef = useMountedRef();
  const cleanupLock = useHubActionLock<"cleanup">();

  const fetchStats = useCallback(() => {
    if (!online) return;
    const seq = (reqSeqRef.current += 1);
    const epoch = currentHubEpoch();
    setLoading(true);
    setLoadFailed(false);
    void loadHubStorage()
      .then((next) => {
        if (!mountedRef.current || reqSeqRef.current !== seq || !isHubEpoch(epoch)) return;
        setStats(next);
        setLoadFailed(false);
      })
      .catch((err) => {
        if (!mountedRef.current || reqSeqRef.current !== seq || !isHubEpoch(epoch)) return;
        setLoadFailed(true);
        reportError(err);
      })
      .finally(() => {
        if (mountedRef.current && reqSeqRef.current === seq) {
          setLoading(false);
        }
      });
  }, [online, mountedRef]);

  useEffect(() => {
    cleanupLock.reset();
  }, [hubId, cleanupLock.reset]);

  useEffect(() => {
    reqSeqRef.current += 1;
    setStats(null);
    setLoadFailed(false);
    setLoading(false);
    if (online) fetchStats();
  }, [hubId, online, fetchStats]);

  const handleCleanup = () => {
    if (!online || loading) return;
    void cleanupLock.run("cleanup", cleanupHubStorage, (res) => {
      reqSeqRef.current += 1;
      setLoading(false);
      setLoadFailed(false);
      setStats(res.storage);
      toast(cleanupToastText(res.reclaimed_bytes, res.purged_zombie_sessions));
    });
  };

  const cleaning = cleanupLock.busy;
  const subText = !online
    ? "未连接 Hub"
    : loadFailed && !stats
      ? "读取存储占用失败"
      : stats
        ? formatStorageBreakdown(stats)
        : loading
          ? "计算中…"
          : "—";

  return (
    <>
      <Group title="存储空间" />
      <Card>
        <Row label="总占用" sub={subText}>
          {loadFailed && !stats ? (
            <Button size="xs" disabled={!online || loading || cleaning} onClick={fetchStats}>
              重试
            </Button>
          ) : (
            <Value>{stats ? formatBytes(stats.total_bytes) : "—"}</Value>
          )}
        </Row>
        <Row label="缓存清理" sub={CLEANUP_HINT}>
          <Button size="xs" disabled={!online || loading || cleaning} onClick={handleCleanup}>
            {cleaning ? "清理中…" : "清理"}
          </Button>
        </Row>
      </Card>
    </>
  );
}

/** 空闲休眠可选档位；当前值不在档位里时也一并列出。 */
function idleOptions(current: number | null) {
  const minutes = [...new Set([5, 15, 30, 60, ...(current ? [current] : [])])].sort(
    (a, b) => a - b,
  );
  return [...minutes, 0].map((m) => ({
    value: String(m),
    label: m === 0 ? "不休眠" : `${m} 分钟`,
  }));
}

export function HubServicePage() {
  const hubId = useMesh((s) => s.hubId);
  const connection = useMesh((s) => s.connection);
  const busy = useMesh((s) => s.localHubBusy);
  const localHub = useMesh((s) => s.localHub);
  const hasLoadedSessions = useMesh((s) => s.sessions.length > 0);
  const activeSessionCount = useMesh((s) => countActiveSessions(s.sessions));
  const hubName = useMesh((s) => s.hubName);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const { current, online, localStopped, localOutdated, meta, tone: dotTone } = useHubStatus();
  const { armed: stopArmed, trigger: triggerStop, disarm: disarmStop } = useConfirmAction();
  const server = connection.state === "connected" ? connection.server : null;
  const isLocal = isOnThisMachine(current);
  const canLocalStart = conn.capabilities().canStartLocalHub;
  const canOpenLocal = Boolean(server && isLocal && conn.canOpenLocalPath());
  const canRestartLocal = isLocal && canLocalStart;
  const canStartHere = localStopped && canLocalStart;
  const { sessionWork, bgTasks, activeWork } = resolveLocalActiveWork({
    online,
    isLocalHubActive: isLocal,
    hasLoadedSessions,
    liveActiveSessions: activeSessionCount,
    localHub,
  });
  const [editingName, setEditingName] = useState(false);
  const [logOpen, setLogOpen] = useState(false);
  const [restartConfirmOpen, setRestartConfirmOpen] = useState(false);
  const [stopping, setStopping] = useState(false);
  const stoppingRef = useRef(false);
  const mountedRef = useMountedRef();
  const actionBusy = busy || stopping;
  const closeLog = useCallback(() => setLogOpen(false), []);
  const closeRestartConfirm = useCallback(() => setRestartConfirmOpen(false), []);

  useModalBack(closeRestartConfirm, restartConfirmOpen);

  useEffect(() => {
    disarmStop();
    setLogOpen(false);
    stoppingRef.current = false;
    setStopping(false);
  }, [hubId, online, disarmStop]);

  useEffect(() => {
    if (!localOutdated) setRestartConfirmOpen(false);
  }, [hubId, localOutdated]);

  useEffect(() => {
    if (!canRestartLocal) return;
    void conn.refreshLocalHub().catch(() => undefined);
    const id = window.setInterval(() => {
      if (!document.hidden) void conn.refreshLocalHub().catch(() => undefined);
    }, 5_000);
    return () => window.clearInterval(id);
  }, [canRestartLocal, hubId]);

  const copyPath = (p: string | undefined, notice: string) => (
    <Button size="xs" disabled={!p} onClick={() => p && copyText(p, notice)}>
      复制路径
    </Button>
  );

  const handleRestartClick = () => {
    if (stoppingRef.current || actionBusy) return;
    if (activeWork > 0) {
      setRestartConfirmOpen(true);
      return;
    }
    void hubActions.upgradeLocalHub();
  };

  return (
    <>
      <Card>
        <div className={hubStyles.hstat}>
          <StatusDot tone={dotTone} large />
          <div className={styles.rowText}>
            <b className={hubStyles.hubNameRow}>
              <EditableText
                key={hubId ?? "none"}
                value={hubName}
                onCommit={(name) => {
                  if (useMesh.getState().hubId !== hubId) return;
                  void hubActions.updateHubSettings({ name });
                }}
                disabled={!online}
                onEditingChange={setEditingName}
                title={online ? "重命名" : undefined}
                className={online ? `${hubStyles.hubName} ${styles.editable}` : hubStyles.hubName}
                inputClassName={hubStyles.hubNameInput}
              />
              {online && !editingName ? (
                <button
                  type="button"
                  className={styles.editCue}
                  aria-label="修改名称"
                  onClick={(e) => {
                    const target = e.currentTarget.previousElementSibling;
                    if (target instanceof HTMLElement) target.click();
                  }}
                >
                  <Icon name="compose" size={13} />
                </button>
              ) : null}
            </b>
            <small>
              {connection.state === "connected"
                ? `${meta} · ${connection.server.platform} · v${connection.server.version}`
                : meta}
            </small>
            {stopArmed === "stop_hub" ? (
              <small role="alert" className={canRestartLocal ? undefined : hubStyles.warnText}>
                {canRestartLocal
                  ? "将断开所有 Link，可在本机重启。"
                  : "将断开所有 Link，需在宿主机重启。"}
              </small>
            ) : null}
          </div>
          {localOutdated || online || canStartHere ? (
            <div className={hubStyles.linkActs}>
              {localOutdated ? (
                <Button
                  variant="primary"
                  size="sm"
                  disabled={actionBusy}
                  onClick={handleRestartClick}
                >
                  <Icon name="restore" size={14} />
                  {busy ? "重启中…" : "重启换新"}
                </Button>
              ) : null}
              {online ? (
                <Button
                  variant="danger"
                  size="sm"
                  disabled={actionBusy}
                  onClick={() =>
                    triggerStop("stop_hub", async () => {
                      if (stoppingRef.current) return;
                      stoppingRef.current = true;
                      setStopping(true);
                      try {
                        await hubActions.stopHub();
                      } finally {
                        stoppingRef.current = false;
                        if (mountedRef.current) setStopping(false);
                      }
                    })
                  }
                >
                  <Icon name="power" size={14} />
                  {stopping ? "停止中…" : stopArmed === "stop_hub" ? "确认停止" : "停止"}
                </Button>
              ) : null}
              {canStartHere ? (
                <Button
                  variant="primary"
                  size="sm"
                  disabled={actionBusy}
                  onClick={() => {
                    if (stoppingRef.current) return;
                    void hubActions.startHub();
                  }}
                >
                  <Icon name="power" size={14} />
                  启动
                </Button>
              ) : null}
            </div>
          ) : null}
        </div>
      </Card>
      <Group title="运行" />
      <Card>
        <Row label="地址">
          <Value>{current?.lanUrls[0]?.replace(/^wss?:\/\/|\/ws$/g, "") ?? "—"}</Value>
        </Row>
        <Row label="空闲休眠" hint="超时休眠，发消息时恢复">
          <Select
            title="空闲休眠"
            value={String(idleMinutes ?? "")}
            disabled={!online || idleMinutes === null}
            groups={[{ options: idleOptions(idleMinutes) }]}
            onChange={(v) => void hubActions.updateHubSettings({ idleMinutes: Number(v) })}
          />
        </Row>
        <Row label="数据目录">
          {canOpenLocal && server?.data_dir ? (
            <Button size="xs" onClick={() => conn.openLocalPath(server.data_dir)}>
              打开
            </Button>
          ) : (
            copyPath(server?.data_dir, "已复制数据目录路径")
          )}
        </Row>
        <Row label="日志">
          <Button size="xs" disabled={!online} onClick={() => setLogOpen(true)}>
            查看
          </Button>
        </Row>
      </Card>
      <ProcessCard online={online} />
      <StorageCard online={online} />
      {logOpen ? (
        <ServerLogModal
          logPath={server?.log_path ?? null}
          canOpenLocal={canOpenLocal}
          onClose={closeLog}
        />
      ) : null}
      {restartConfirmOpen ? (
        <Dialog
          title="确认重启本机 Hub？"
          narrow
          onClose={closeRestartConfirm}
          footer={
            <>
              <Button onClick={closeRestartConfirm}>取消</Button>
              <Button
                variant="danger"
                disabled={actionBusy}
                onClick={() => {
                  closeRestartConfirm();
                  if (stoppingRef.current || busy) return;
                  void hubActions.upgradeLocalHub();
                }}
              >
                确认重启
              </Button>
            </>
          }
        >
          {formatActiveWorkNote(sessionWork, bgTasks, "重启换新")}
        </Dialog>
      ) : null}
    </>
  );
}

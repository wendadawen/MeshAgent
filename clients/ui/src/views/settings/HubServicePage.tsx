// 「Hub 服务」设置子页：启停、重启换新（忙碌二次确认）、运行信息、进程与存储卡片。

import { useCallback, useEffect, useRef, useState } from "react";
import { useMountedRef, useSubmitLock } from "../../components/asyncHooks";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { Button, Select, StatusDot } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import { formatBytes, homePath } from "../../lib/format";
import type { HubStorageStats } from "../../protocol";
import * as conn from "../../state/connection";
import { reportError } from "../../state/errors";
import * as hubActions from "../../state/hubActions";
import { isOnThisMachine } from "../../state/localHub";
import { currentHubEpoch, isHubEpoch } from "../../state/rpc";
import { useHubStatus } from "../../state/selectors";
import { toast, useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import { cleanupHubStorage, loadHubStorage } from "../../state/workspace";
import { useHubActionLock, useModalBack } from "../hooks";
import { InterruptDialog } from "../InterruptDialog";
import { useLocalWork } from "../useUpdateAction";
import { Card, Group, Row, Value } from "./parts";
import { ProcessCard } from "./ProcessCard";
import { ServerLogModal } from "./ServerLogModal";
import hubStyles from "./HubPages.module.css";
import styles from "./Settings.module.css";

const STORAGE_PARTS = [
  ["数据库", "db_bytes"],
  ["浏览器缓存", "browser_cache_bytes"],
  ["网页快照", "browser_output_bytes"],
  ["日志", "logs_bytes"],
  ["附件及其他", "other_bytes"],
] as const satisfies readonly (readonly [string, keyof HubStorageStats])[];

/** Hub 服务页的「存储空间」卡片：展示数据目录分项占用并提供安全的一键瘦身操作。 */
export function StorageCard(props: { online: boolean }) {
  const { online } = props;
  const hubId = useMesh((s) => s.hubId);
  const [stats, setStats] = useState<HubStorageStats | null>(null);
  const [expanded, setExpanded] = useState(false);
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
      toast(
        res.reclaimed_bytes > 0 ? `已释放 ${formatBytes(res.reclaimed_bytes)}` : "无可释放缓存",
      );
    });
  };

  const cleaning = cleanupLock.busy;
  const cleanableBytes = stats ? stats.browser_cache_bytes + stats.browser_output_bytes : null;
  return (
    <>
      <Group title="存储" />
      <Card>
        {loadFailed && !stats ? (
          <Row label="读取失败">
            <Button size="xs" variant="link" disabled={!online || loading} onClick={fetchStats}>
              重试
            </Button>
          </Row>
        ) : (
          <Row
            label="总占用"
            expanded={expanded}
            disabled={!stats}
            onClick={() => setExpanded((v) => !v)}
          >
            <Value>{formatBytes(stats?.total_bytes ?? null)}</Value>
          </Row>
        )}
        {expanded && stats ? (
          <div className={styles.detail}>
            {STORAGE_PARTS.map(([label, key]) => (
              <div key={key}>
                <span>{label}</span>
                <span>{formatBytes(stats[key])}</span>
              </div>
            ))}
          </div>
        ) : null}
        <Row label="缓存">
          {cleanableBytes !== null && cleanableBytes > 0 ? (
            <Value>{formatBytes(cleanableBytes)}</Value>
          ) : null}
          <Button
            size="xs"
            variant="link"
            disabled={!online || loading || cleaning}
            onClick={handleCleanup}
          >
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
  const hubName = useMesh((s) => s.hubName);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const { current, online, localStopped, localOutdated, meta, tone: dotTone } = useHubStatus();
  const server = connection.state === "connected" ? connection.server : null;
  const isLocal = isOnThisMachine(current);
  const canLocalStart = conn.capabilities().canStartLocalHub;
  const canOpenLocal = Boolean(server && isLocal && conn.canOpenLocalPath());
  const canRestartLocal = isLocal && canLocalStart;
  const canStartHere = localStopped && canLocalStart;
  const { work } = useLocalWork();
  const [editingName, setEditingName] = useState(false);
  const [logOpen, setLogOpen] = useState(false);
  const [restartConfirmOpen, setRestartConfirmOpen] = useState(false);
  const [stopConfirmOpen, setStopConfirmOpen] = useState(false);
  const stopLock = useSubmitLock(reportError);
  const actionBusy = busy || stopLock.busy;
  const closeLog = useCallback(() => setLogOpen(false), []);
  const closeRestartConfirm = useCallback(() => setRestartConfirmOpen(false), []);

  useEffect(() => {
    setStopConfirmOpen(false);
    setLogOpen(false);
  }, [hubId, online]);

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

  const handleRestartClick = () => {
    if (actionBusy) return;
    if (work.total !== 0) {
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
                  if (useMesh.getState().hubId !== hubId) return true;
                  if (!hubActions.requireConnection()) return false;
                  void hubActions.updateHubSettings({ name });
                  return true;
                }}
                // 改到一半断线时保留输入框和内容。
                disabled={!online && !editingName}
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
          </div>
          {localOutdated ? (
            <Button size="xs" variant="link" disabled={actionBusy} onClick={handleRestartClick}>
              {busy ? "更新中…" : "更新"}
            </Button>
          ) : canStartHere ? (
            <Button
              size="xs"
              variant="link"
              disabled={actionBusy}
              onClick={() => void hubActions.startHub()}
            >
              {busy ? "启动中…" : "启动"}
            </Button>
          ) : null}
        </div>
      </Card>
      <Card>
        <Row label="地址">
          <Value>{current?.lanUrls[0]?.replace(/^wss?:\/\/|\/ws$/g, "") ?? "—"}</Value>
        </Row>
        <Row label="空闲多久后休眠">
          <Select
            title="空闲多久后休眠"
            value={String(idleMinutes ?? "")}
            disabled={!online || idleMinutes === null}
            groups={[{ options: idleOptions(idleMinutes) }]}
            onChange={(v) => void hubActions.updateHubSettings({ idleMinutes: Number(v) })}
          />
        </Row>
        <Row
          label="数据目录"
          disabled={!server?.data_dir}
          trail={canOpenLocal ? "chevR" : "copy"}
          onClick={() => {
            if (!server) return;
            if (canOpenLocal) conn.openLocalPath(server.data_dir);
            else void copyText(server.data_dir, "已复制路径");
          }}
        >
          {server?.data_dir ? (
            <Value title={server.data_dir}>{homePath(server.data_dir)}</Value>
          ) : null}
        </Row>
        <Row label="日志" disabled={!online} onClick={() => setLogOpen(true)} />
      </Card>
      <ProcessCard online={online} />
      <StorageCard online={online} />
      {online ? (
        <Card>
          <div className={styles.row}>
            <Button
              size="xs"
              variant="dangerLink"
              disabled={actionBusy}
              onClick={() => setStopConfirmOpen(true)}
            >
              {stopLock.busy ? "停止中…" : "停止 Hub"}
            </Button>
          </div>
        </Card>
      ) : null}
      {logOpen ? (
        <ServerLogModal
          logPath={server?.log_path ?? null}
          canOpenLocal={canOpenLocal}
          onClose={closeLog}
        />
      ) : null}
      {stopConfirmOpen ? (
        <StopDialog
          canRestartHere={canRestartLocal}
          onClose={() => setStopConfirmOpen(false)}
          onStop={() => stopLock.run(hubActions.stopHub)}
        />
      ) : null}
      {restartConfirmOpen && work.total !== 0 ? (
        <InterruptDialog
          work={work}
          disabled={actionBusy}
          onClose={closeRestartConfirm}
          onNow={() => void hubActions.upgradeLocalHub()}
        />
      ) : null}
    </>
  );
}

function StopDialog(props: { canRestartHere: boolean; onClose: () => void; onStop: () => void }) {
  useModalBack(props.onClose);
  return (
    <Dialog
      title="停止 Hub？"
      narrow
      onClose={props.onClose}
      footer={
        <>
          <Button onClick={props.onClose}>取消</Button>
          <Button
            variant="danger"
            onClick={() => {
              props.onClose();
              props.onStop();
            }}
          >
            停止
          </Button>
        </>
      }
    >
      {props.canRestartHere
        ? "所有 Link 都会断开。"
        : "所有 Link 都会断开，只能在 Hub 所在的电脑上重新启动。"}
    </Dialog>
  );
}

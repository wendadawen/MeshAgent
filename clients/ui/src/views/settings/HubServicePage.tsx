// 「Hub 服务」设置子页：启停、重启换新（忙碌二次确认）、运行信息、进程与存储卡片。

import { useCallback, useEffect, useRef, useState } from "react";
import { useMountedRef } from "../../components/asyncHooks";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { Button, Select, StatusDot } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import * as conn from "../../state/connection";
import * as hubActions from "../../state/hubActions";
import { isOnThisMachine } from "../../state/localHub";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import { countActiveSessions } from "../../state/updater";
import { useConfirmAction, useModalBack } from "../hooks";
import { formatActiveWorkNote } from "../useUpdateAction";
import { Card, Group, Row, Value } from "./parts";
import { ProcessCard } from "./ProcessCard";
import { ServerLogModal } from "./ServerLogModal";
import { StorageCard } from "./StorageCard";
import hubStyles from "./HubPages.module.css";
import styles from "./Settings.module.css";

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
  const bgTasks = localHub.running ? (localHub.activeBgTasks ?? 0) : 0;
  const sessionWork = Math.max(
    isLocal ? activeSessionCount : 0,
    localHub.running ? (localHub.activeSessions ?? 0) : 0,
  );
  const activeWork = Math.max(
    isLocal ? activeSessionCount : 0,
    (localHub.running ? (localHub.activeSessions ?? 0) : 0) + bgTasks,
  );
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
                title={online ? "点击改名" : undefined}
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
                  ? "停止后将断开所有已连接 Link，可在当前机器重新启动。"
                  : "停止后将断开所有 Link，无法远程重新启动，只能在 Hub 所在机器重新启动。"}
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
        <Row label="空闲休眠" hint="超时自动休眠后台进程，下次发消息时恢复。">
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

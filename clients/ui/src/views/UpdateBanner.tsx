// 顶部状态与更新横幅：连接状态条（ConnBanner）与更新提示条（UpdateBanner）同源内聚。

import { useEffect, useState } from "react";
import { Icon } from "../components/Icon";
import { useSubmitLock } from "../components/asyncHooks";
import { Button } from "../components/controls";
import { refreshLocalHub } from "../state/connection";
import { errorText, reportError } from "../state/errors";
import { setHubNetwork, startHub, switchHub, upgradeLocalHub } from "../state/hubActions";
import { useHubStatus } from "../state/selectors";
import { useMesh } from "../state/store";
import { dismissUpdateBanner, useUpdater } from "../state/updater";
import { triggerCheckForUpdates, useUpdateAction } from "./useUpdateAction";
import styles from "./Banner.module.css";

/** 连接横幅：同机 Hub 停止时提供启动入口，断线时展示原因或重连进度。 */
export function ConnBanner() {
  const hubId = useMesh((s) => s.hubId);
  return <ConnBannerBody key={hubId} />;
}

function ConnBannerBody() {
  const connection = useMesh((s) => s.connection);
  const reconnectGrace = useMesh((s) => s.reconnectGrace);
  const hubName = useMesh((s) => s.hubName);
  const busy = useMesh((s) => s.localHubBusy);
  const { localStopped, current } = useHubStatus();
  const switchLock = useSubmitLock(reportError);
  const startLock = useSubmitLock(reportError);
  const retryLock = useSubmitLock(reportError);

  if (busy || connection.state === "connected" || connection.state === "connecting") return null;
  if (localStopped) {
    return (
      <div className={`${styles.banner} ${styles.warn}`}>
        <Icon name="power" size={13} />
        Hub 服务已停止
        <Button
          size="xs"
          variant="primary"
          disabled={startLock.busy}
          onClick={() => startLock.run(startHub)}
        >
          {startLock.busy ? "启动中…" : "启动"}
        </Button>
      </div>
    );
  }
  const reset =
    current && current.networkMode !== "auto" ? (
      <Button
        size="xs"
        disabled={switchLock.busy}
        onClick={() => switchLock.run(() => setHubNetwork({ networkMode: "auto" }))}
      >
        {switchLock.busy ? "切换中…" : "切回自动"}
      </Button>
    ) : null;
  const retry =
    current && current.networkMode === "auto" ? (
      <Button
        size="xs"
        disabled={retryLock.busy}
        onClick={() => retryLock.run(() => switchHub(current.hubId))}
      >
        {retryLock.busy ? "重连中…" : "重新连接"}
      </Button>
    ) : null;
  if (connection.state === "disconnected" && connection.reason) {
    return (
      <div className={`${styles.banner} ${styles.warn}`}>
        <Icon name="alert" size={13} />
        无法连接 {hubName}：{errorText(connection.reason)}
        {reset ?? retry}
      </div>
    );
  }
  if (connection.state !== "reconnecting" || reconnectGrace !== null) return null;
  return (
    <div className={`${styles.banner} ${styles.warn}`}>
      <Icon name="spin" size={13} spin />
      {hubName} 已断开，重连中（{connection.attempt}）{reset}
    </div>
  );
}

export function UpdateBanner() {
  const dismissed = useUpdater((s) => s.dismissedVersion);
  const { localOutdated } = useHubStatus();
  const busy = useMesh((s) => s.localHubBusy);
  const localHub = useMesh((s) => s.localHub);
  const [confirmOutdatedRestart, setConfirmOutdatedRestart] = useState(false);
  const {
    update,
    isUiHotUpdate,
    checking,
    installing,
    activeWork,
    canPreserveLocalHub,
    canDeferUntilIdle,
    notes,
    isLongNotes,
    notesExpanded,
    toggleNotes,
    confirming,
    confirmNote,
    primaryLabel,
    errorPhase,
    errorMessage,
    canRetryInstall,
    requestInstall,
    confirmInstall,
    deferInstall,
    forceInstallNow,
    cancelDeferred,
    cancelConfirm,
  } = useUpdateAction();

  // 更新提示或旧版内嵌 Hub 提示可见期间定时同步本机 Hub 真实活跃计数，避免使用过时快照误报忙碌任务。
  const outdatedKey = localOutdated
    ? `${localOutdated.serverVersion}->${localOutdated.appVersion}`
    : null;
  const pollLocalHub = Boolean(
    outdatedKey ||
    (localHub.supported &&
      (update.status === "ready" ||
        update.status === "available" ||
        update.status === "waiting_idle")),
  );
  useEffect(() => {
    if (!outdatedKey) setConfirmOutdatedRestart(false);
  }, [outdatedKey]);

  useEffect(() => {
    if (!pollLocalHub) return;
    void refreshLocalHub().catch(() => undefined);
    const id = window.setInterval(() => {
      void refreshLocalHub().catch(() => undefined);
    }, 5_000);
    return () => window.clearInterval(id);
  }, [pollLocalHub]);

  useEffect(() => {
    if (activeWork === 0 && confirmOutdatedRestart) setConfirmOutdatedRestart(false);
  }, [activeWork, confirmOutdatedRestart]);

  if (
    (update.status === "ready" || update.status === "available") &&
    dismissed !== update.version
  ) {
    const isReady = update.status === "ready";
    const hotSwapSuffix =
      !isUiHotUpdate && canPreserveLocalHub && activeWork > 0 ? "（不断后台）" : "";
    return (
      <div className={`${styles.banner} ${styles.accent} ${styles.stack}`}>
        <div className={styles.row}>
          <span className={styles.msg}>
            <Icon name="download" size={13} />
            <span>
              {isReady
                ? `v${update.version} 已就绪${hotSwapSuffix}`
                : `发现新版本 v${update.version}${hotSwapSuffix}`}
            </span>
          </span>
          <span className={styles.acts}>
            {isLongNotes ? (
              <Button size="xs" onClick={toggleNotes}>
                {notesExpanded ? "收起说明" : "更新说明"}
              </Button>
            ) : null}
            {confirming ? (
              <>
                <span className={styles.confirmNote}>{confirmNote}</span>
                {canDeferUntilIdle ? (
                  <>
                    <Button
                      size="xs"
                      variant="primary"
                      disabled={installing}
                      onClick={deferInstall}
                    >
                      {installing ? "准备中…" : "空闲后自动更新"}
                    </Button>
                    <Button size="xs" disabled={installing} onClick={confirmInstall}>
                      强制重启
                    </Button>
                  </>
                ) : (
                  <Button
                    size="xs"
                    variant="primary"
                    disabled={installing}
                    onClick={confirmInstall}
                  >
                    {installing ? "准备中…" : "确认重启更新"}
                  </Button>
                )}
                <Button size="xs" disabled={installing} onClick={cancelConfirm}>
                  取消
                </Button>
              </>
            ) : (
              <>
                <Button size="xs" variant="primary" disabled={installing} onClick={requestInstall}>
                  {installing ? "准备中…" : primaryLabel}
                </Button>
                <Button
                  size="xs"
                  disabled={installing}
                  onClick={() => dismissUpdateBanner(update.version)}
                >
                  稍后
                </Button>
              </>
            )}
          </span>
        </div>
        {notesExpanded && notes ? (
          <div className={styles.notesWrap}>
            <div className={styles.notes}>{notes}</div>
          </div>
        ) : null}
      </div>
    );
  }

  if (update.status === "waiting_idle") {
    return (
      <div className={`${styles.banner} ${styles.accent}`}>
        <span className={styles.msg}>
          <Icon name="spin" size={13} spin />
          <span>
            已预约自动更新至 v{update.version}（等待当前 {update.activeWork} 个任务空闲）
          </span>
        </span>
        <span className={styles.acts}>
          <Button size="xs" disabled={installing} onClick={cancelDeferred}>
            取消预约
          </Button>
          <Button size="xs" variant="primary" disabled={installing} onClick={forceInstallNow}>
            强制重启
          </Button>
        </span>
      </div>
    );
  }

  if (update.status === "downloading") {
    return (
      <div className={`${styles.banner} ${styles.accent}`}>
        <span className={styles.msg}>
          <Icon name="spin" size={13} spin />
          <span>
            正在下载 v{update.version}
            {update.percent > 0 ? `（${update.percent}%）` : "…"}
          </span>
        </span>
      </div>
    );
  }

  if (update.status === "installing") {
    return (
      <div className={`${styles.banner} ${styles.accent}`}>
        <span className={styles.msg}>
          <Icon name="spin" size={13} spin />
          <span>
            {isUiHotUpdate
              ? `正在应用界面更新 v${update.version}…`
              : `正在准备安装 v${update.version}…`}
          </span>
        </span>
      </div>
    );
  }

  if (update.status === "error" && errorMessage && dismissed !== update.message) {
    return (
      <div className={`${styles.banner} ${styles.warn}`}>
        <span className={styles.msg}>
          <Icon name="alert" size={13} />
          <span>{errorMessage}</span>
        </span>
        <span className={styles.acts}>
          {confirming ? (
            <>
              <span className={styles.confirmNote}>{confirmNote}</span>
              {canDeferUntilIdle ? (
                <>
                  <Button
                    size="xs"
                    variant="primary"
                    disabled={installing || checking}
                    onClick={deferInstall}
                  >
                    {installing ? "准备中…" : "空闲后自动更新"}
                  </Button>
                  <Button size="xs" disabled={installing || checking} onClick={confirmInstall}>
                    强制重启
                  </Button>
                </>
              ) : (
                <Button
                  size="xs"
                  variant="primary"
                  disabled={installing || checking}
                  onClick={confirmInstall}
                >
                  {installing ? "准备中…" : "确认重启更新"}
                </Button>
              )}
              <Button size="xs" disabled={installing || checking} onClick={cancelConfirm}>
                取消
              </Button>
            </>
          ) : (
            <>
              {canRetryInstall ? (
                <Button
                  size="xs"
                  variant="primary"
                  disabled={installing || checking}
                  onClick={requestInstall}
                >
                  {installing ? "准备中…" : "重试更新"}
                </Button>
              ) : (
                <Button
                  size="xs"
                  disabled={installing || checking}
                  onClick={() => void triggerCheckForUpdates()}
                >
                  {checking ? "检查中…" : errorPhase === "not_applied" ? "重新检查" : "重试"}
                </Button>
              )}
              <Button
                size="xs"
                disabled={installing || checking}
                onClick={() => dismissUpdateBanner(update.message)}
              >
                稍后
              </Button>
            </>
          )}
        </span>
      </div>
    );
  }

  if (localOutdated) {
    const outdatedBusy = activeWork > 0;
    const autoManaged = Boolean(localHub.embedded);
    const msg = autoManaged
      ? outdatedBusy
        ? `Hub 旧版 v${localOutdated.serverVersion}（${activeWork} 任务中，空闲切新）`
        : `Hub 旧版 v${localOutdated.serverVersion}（空闲切至 v${localOutdated.appVersion}）`
      : `Hub 旧版 v${localOutdated.serverVersion}（应用 v${localOutdated.appVersion}）`;
    return (
      <div className={`${styles.banner} ${styles.accent}`}>
        <span className={styles.msg}>
          <Icon name="restore" size={13} />
          <span>{msg}</span>
        </span>
        <span className={styles.acts}>
          {confirmOutdatedRestart && outdatedBusy ? (
            <>
              <span className={styles.confirmNote}>立即重启将中断运行中任务</span>
              <Button
                size="xs"
                variant="primary"
                disabled={busy}
                onClick={() => {
                  setConfirmOutdatedRestart(false);
                  void upgradeLocalHub();
                }}
              >
                {busy ? "重启中…" : "确认重启"}
              </Button>
              <Button size="xs" disabled={busy} onClick={() => setConfirmOutdatedRestart(false)}>
                取消
              </Button>
            </>
          ) : (
            <Button
              size="xs"
              variant={autoManaged && outdatedBusy ? undefined : "primary"}
              disabled={busy}
              onClick={() => {
                if (outdatedBusy) {
                  setConfirmOutdatedRestart(true);
                  return;
                }
                void upgradeLocalHub();
              }}
            >
              {busy ? "重启中…" : autoManaged && outdatedBusy ? "立即重启" : "重启换新"}
            </Button>
          )}
        </span>
      </div>
    );
  }

  return null;
}

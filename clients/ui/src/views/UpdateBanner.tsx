// 顶部更新提示条：发现新版本、预下载就绪、更新异常重试或本机 Hub 落后时提供轻量操作与更新日志。

import { Icon } from "../components/Icon";
import { Button } from "../components/controls";
import { upgradeLocalHub } from "../state/hubActions";
import { useHubStatus } from "../state/selectors";
import { useMesh } from "../state/store";
import { dismissUpdateBanner, useUpdater } from "../state/updater";
import { triggerCheckForUpdates, useUpdateAction } from "./useUpdateAction";
import styles from "./Banner.module.css";

export function UpdateBanner() {
  const dismissed = useUpdater((s) => s.dismissedVersion);
  const { localOutdated } = useHubStatus();
  const busy = useMesh((s) => s.localHubBusy);
  const {
    update,
    checking,
    installing,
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
    cancelConfirm,
  } = useUpdateAction();

  if (
    (update.status === "ready" || update.status === "available") &&
    dismissed !== update.version
  ) {
    const isReady = update.status === "ready";
    return (
      <div className={`${styles.banner} ${styles.accent} ${styles.stack}`}>
        <div className={styles.row}>
          <span className={styles.msg}>
            <Icon name="download" size={13} />
            <span>
              {isReady
                ? `v${update.version} 已就绪，重启即可生效`
                : `发现新版本 v${update.version}`}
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
                <Button size="xs" variant="primary" disabled={installing} onClick={confirmInstall}>
                  {installing ? "准备中…" : "确认重启更新"}
                </Button>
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

  if (update.status === "downloading") {
    return (
      <div className={`${styles.banner} ${styles.accent}`}>
        <span className={styles.msg}>
          <Icon name="spin" size={13} spin />
          <span>
            正在下载 v{update.version}（{update.percent}%）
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
          <span>正在准备安装 v{update.version}…</span>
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
              <Button
                size="xs"
                variant="primary"
                disabled={installing || checking}
                onClick={confirmInstall}
              >
                {installing ? "准备中…" : "确认重启更新"}
              </Button>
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
    return (
      <div className={`${styles.banner} ${styles.accent}`}>
        <span className={styles.msg}>
          <Icon name="restore" size={13} />
          <span>
            本机 Hub 仍在运行旧版 v{localOutdated.serverVersion}（当前应用 v
            {localOutdated.appVersion}）
          </span>
        </span>
        <span className={styles.acts}>
          <Button
            size="xs"
            variant="primary"
            disabled={busy}
            onClick={() => void upgradeLocalHub()}
          >
            {busy ? "重启中…" : "重启换新"}
          </Button>
        </span>
      </div>
    );
  }

  return null;
}

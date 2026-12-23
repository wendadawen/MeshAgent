// 顶部更新提示条：发现新版本、预下载就绪、防循环提示或本机 Hub 落后时提供轻量操作与更新日志。

import { useEffect, useState } from "react";
import { Icon } from "../components/Icon";
import { Button } from "../components/controls";
import { upgradeLocalHub } from "../state/hubActions";
import { useHubStatus } from "../state/selectors";
import { useMesh } from "../state/store";
import {
  countActiveSessions,
  dismissUpdateBanner,
  installUpdate,
  isInstallNotAppliedError,
  useUpdater,
} from "../state/updater";
import styles from "./Banner.module.css";

function ReadyUpdateBanner(props: {
  status: "ready" | "available";
  version: string;
  notes?: string | null;
  installing: boolean;
}) {
  const { status, version, installing } = props;
  const activeCount = useMesh((s) => countActiveSessions(s.sessions));
  const [notesOpenFor, setNotesOpenFor] = useState<string | null>(null);
  const [confirmFor, setConfirmFor] = useState<string | null>(null);

  useEffect(() => {
    if (confirmFor && confirmFor !== version) setConfirmFor(null);
    if (notesOpenFor && notesOpenFor !== version) setNotesOpenFor(null);
  }, [version, confirmFor, notesOpenFor]);

  useEffect(() => {
    if (activeCount === 0 && confirmFor) setConfirmFor(null);
  }, [activeCount, confirmFor]);

  const requestInstall = () => {
    if (activeCount > 0) {
      setConfirmFor(version);
      return;
    }
    setConfirmFor(null);
    void installUpdate();
  };

  const isReady = status === "ready";
  const notes = props.notes?.trim() ? props.notes.trim() : null;
  const isLongNotes = notes !== null && (notes.length > 80 || notes.includes("\n"));
  const notesOpen = notes !== null && (!isLongNotes || notesOpenFor === version);
  const confirming = confirmFor === version && activeCount > 0;
  const primaryLabel = isReady ? "立即重启更新" : "立即更新";
  return (
    <div className={`${styles.banner} ${styles.accent} ${styles.stack}`}>
      <div className={styles.row}>
        <Icon name="download" size={13} />
        {isReady ? `v${version} 已就绪，重启即可生效` : `发现新版本 v${version}`}
        {isLongNotes ? (
          <Button
            size="xs"
            onClick={() => setNotesOpenFor(notesOpenFor === version ? null : version)}
          >
            {notesOpen ? "收起说明" : "更新说明"}
          </Button>
        ) : null}
        {confirming ? (
          <>
            <span className={styles.confirmNote}>
              当前有 {activeCount} 个会话正在运行，重启将中断当前轮次
            </span>
            <Button
              size="xs"
              variant="primary"
              disabled={installing}
              onClick={() => {
                setConfirmFor(null);
                void installUpdate();
              }}
            >
              {installing ? "准备中…" : "确认重启更新"}
            </Button>
            <Button size="xs" onClick={() => setConfirmFor(null)}>
              取消
            </Button>
          </>
        ) : (
          <>
            <Button size="xs" variant="primary" disabled={installing} onClick={requestInstall}>
              {installing ? "准备中…" : primaryLabel}
            </Button>
            <Button size="xs" onClick={() => dismissUpdateBanner(version)}>
              稍后
            </Button>
          </>
        )}
      </div>
      {notesOpen ? <div className={styles.notes}>{notes}</div> : null}
    </div>
  );
}

export function UpdateBanner() {
  const update = useUpdater((s) => s.state);
  const dismissed = useUpdater((s) => s.dismissedVersion);
  const installing = useUpdater((s) => s.installing);
  const { localOutdated } = useHubStatus();
  const busy = useMesh((s) => s.localHubBusy);

  if (
    (update.status === "ready" || update.status === "available") &&
    dismissed !== update.version
  ) {
    return (
      <ReadyUpdateBanner
        status={update.status}
        version={update.version}
        notes={update.notes}
        installing={installing}
      />
    );
  }

  if (update.status === "downloading") {
    return (
      <div className={`${styles.banner} ${styles.accent}`}>
        <Icon name="spin" size={13} spin />
        正在下载 v{update.version}（{update.percent}%）
      </div>
    );
  }

  if (update.status === "installing") {
    return (
      <div className={`${styles.banner} ${styles.accent}`}>
        <Icon name="spin" size={13} spin />
        正在准备安装 v{update.version}…
      </div>
    );
  }

  if (
    update.status === "error" &&
    isInstallNotAppliedError(update) &&
    dismissed !== update.message
  ) {
    return (
      <div className={`${styles.banner} ${styles.warn}`}>
        <Icon name="alert" size={13} />
        {update.message}
        <Button size="xs" onClick={() => dismissUpdateBanner(update.message)}>
          稍后
        </Button>
      </div>
    );
  }

  if (localOutdated) {
    return (
      <div className={`${styles.banner} ${styles.accent}`}>
        <Icon name="restore" size={13} />
        本机 Hub 仍在运行旧版 v{localOutdated.serverVersion}（当前应用 v{localOutdated.appVersion}）
        <Button size="xs" variant="primary" disabled={busy} onClick={() => void upgradeLocalHub()}>
          {busy ? "重启中…" : "重启换新"}
        </Button>
      </div>
    );
  }

  return null;
}

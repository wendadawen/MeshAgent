// 顶部更新提示条：发现应用新版本或本机 Hub 版本落后时提示用户确认更新或重启换新。

import { useEffect, useRef, useState } from "react";
import { Icon } from "../components/Icon";
import { Button } from "../components/controls";
import { upgradeLocalHub } from "../state/hubActions";
import { useHubStatus } from "../state/selectors";
import { useMesh } from "../state/store";
import { dismissUpdateBanner, installUpdate, useUpdater } from "../state/updater";
import styles from "./Banner.module.css";

export function UpdateBanner() {
  const update = useUpdater((s) => s.state);
  const dismissed = useUpdater((s) => s.dismissedVersion);
  const { localOutdated } = useHubStatus();
  const busy = useMesh((s) => s.localHubBusy);
  const [starting, setStarting] = useState(false);
  const startingRef = useRef(false);

  useEffect(() => {
    if (update.status !== "available") {
      startingRef.current = false;
      setStarting(false);
    }
  }, [update.status]);

  if (update.status === "available") {
    if (dismissed !== update.version) {
      return (
        <div className={`${styles.banner} ${styles.accent}`}>
          <Icon name="download" size={13} />
          发现新版本 v{update.version}
          <Button
            size="xs"
            variant="primary"
            disabled={starting}
            onClick={() => {
              if (startingRef.current) return;
              startingRef.current = true;
              setStarting(true);
              void installUpdate().finally(() => {
                startingRef.current = false;
                setStarting(false);
              });
            }}
          >
            {starting ? "准备中…" : "立即更新"}
          </Button>
          <Button size="xs" onClick={() => dismissUpdateBanner(update.version)}>
            稍后
          </Button>
        </div>
      );
    }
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

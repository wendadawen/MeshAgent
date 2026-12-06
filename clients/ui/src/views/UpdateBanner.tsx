// 顶部更新提示条：发现新版本时提示用户确认下载安装，不在后台静默打断当前对话。

import { Icon } from "../components/Icon";
import { Button } from "../components/controls";
import { dismissUpdateBanner, installUpdate, useUpdater } from "../state/updater";
import styles from "./UpdateBanner.module.css";

export function UpdateBanner() {
  const update = useUpdater((s) => s.state);
  const dismissed = useUpdater((s) => s.dismissedVersion);

  if (update.status === "available") {
    if (dismissed === update.version) return null;
    return (
      <div className={styles.banner}>
        <Icon name="download" size={13} />
        发现新版本 v{update.version}
        <Button size="xs" variant="primary" onClick={() => void installUpdate()}>
          更新并重启
        </Button>
        <Button size="xs" onClick={() => dismissUpdateBanner(update.version)}>
          稍后
        </Button>
      </div>
    );
  }

  if (update.status === "downloading") {
    return (
      <div className={styles.banner}>
        <Icon name="spin" size={13} spin />
        正在下载 v{update.version}（{update.percent}%）
      </div>
    );
  }

  if (update.status === "installing") {
    return (
      <div className={styles.banner}>
        <Icon name="spin" size={13} spin />
        正在安装 v{update.version} 并重启…
      </div>
    );
  }

  return null;
}

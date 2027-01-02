// 还没有任何 Hub 时的唯一入口：本机能启动就启动，否则添加（手机直接扫码）。

import { useSubmitLock } from "../components/asyncHooks";
import { Button } from "../components/controls";
import { Icon } from "../components/Icon";
import { capabilities } from "../state/connection";
import { reportError } from "../state/errors";
import { startHub } from "../state/hubActions";
import { useHubStatus } from "../state/selectors";
import { useMesh } from "../state/store";
import { openDialog } from "../state/ui";

export function NoHubPrompt() {
  // 保存的 Hub 读出来之前不显示，避免启动时闪一下。
  const ready = useMesh((s) => s.hubsLoaded && s.hubs.length === 0);
  const starting = useMesh((s) => s.localHubBusy);
  const { localStopped } = useHubStatus();
  const lock = useSubmitLock(reportError);
  if (!ready) return null;
  if (localStopped) {
    return (
      <Button variant="primary" disabled={starting || lock.busy} onClick={() => lock.run(startHub)}>
        <Icon name="power" size={14} />
        {starting || lock.busy ? "启动中…" : "启动 Hub"}
      </Button>
    );
  }
  return (
    <Button variant="primary" onClick={() => openDialog({ kind: "addHub", scan: true })}>
      <Icon name={capabilities().canScanQr ? "scan" : "plus"} size={14} />
      添加 Hub
    </Button>
  );
}

// 连接横幅：同机 Hub 停止时提供启动入口，断线时展示原因或重连进度。

import { Icon } from "../components/Icon";
import { useSubmitLock } from "../components/asyncHooks";
import { Button } from "../components/controls";
import { errorText, reportError } from "../state/errors";
import { setHubNetwork, startHub, switchHub } from "../state/hubActions";
import { useHubStatus } from "../state/selectors";
import { useMesh } from "../state/store";
import bannerStyles from "./Banner.module.css";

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
      <div className={`${bannerStyles.banner} ${bannerStyles.warn}`}>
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
      <div className={`${bannerStyles.banner} ${bannerStyles.warn}`}>
        <Icon name="alert" size={13} />
        无法连接 {hubName}：{errorText(connection.reason)}
        {reset ?? retry}
      </div>
    );
  }
  if (connection.state !== "reconnecting" || reconnectGrace !== null) return null;
  return (
    <div className={`${bannerStyles.banner} ${bannerStyles.warn}`}>
      <Icon name="spin" size={13} spin />与 {hubName} 的连接已断开，正在重连（第{" "}
      {connection.attempt} 次）
      {reset}
    </div>
  );
}

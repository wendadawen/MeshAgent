// 连接横幅：同机 Hub 停止时提供启动入口，Hub 拒绝连接时说明原因，断线时显示重连进度。

import { useRef, useState } from "react";
import { Icon } from "../components/Icon";
import { Button } from "../components/controls";
import { errorText } from "../state/errors";
import { startHub, setHubNetwork } from "../state/hubActions";
import { useHubStatus } from "../state/selectors";
import { useMesh } from "../state/store";
import styles from "./Banner.module.css";

export function ConnBanner() {
  const connection = useMesh((s) => s.connection);
  const reconnectGrace = useMesh((s) => s.reconnectGrace);
  const hubName = useMesh((s) => s.hubName);
  const busy = useMesh((s) => s.localHubBusy);
  const { localStopped, current } = useHubStatus();
  const [switching, setSwitching] = useState(false);
  const switchingRef = useRef(false);
  const [starting, setStarting] = useState(false);
  const startingRef = useRef(false);

  if (busy || connection.state === "connected" || connection.state === "connecting") return null;
  if (localStopped) {
    return (
      <div className={`${styles.banner} ${styles.warn}`}>
        <Icon name="power" size={13} />
        Hub 服务已停止
        <Button
          size="xs"
          variant="primary"
          disabled={starting}
          onClick={() => {
            if (startingRef.current) return;
            startingRef.current = true;
            setStarting(true);
            void startHub().finally(() => {
              startingRef.current = false;
              setStarting(false);
            });
          }}
        >
          {starting ? "启动中…" : "启动"}
        </Button>
      </div>
    );
  }
  const reset =
    current && current.networkMode !== "auto" ? (
      <Button
        size="xs"
        disabled={switching}
        onClick={() => {
          if (switchingRef.current) return;
          switchingRef.current = true;
          setSwitching(true);
          void setHubNetwork({ networkMode: "auto" }).finally(() => {
            switchingRef.current = false;
            setSwitching(false);
          });
        }}
      >
        {switching ? "切换中…" : "切回自动"}
      </Button>
    ) : null;
  if (connection.state === "disconnected" && connection.reason) {
    return (
      <div className={`${styles.banner} ${styles.warn}`}>
        <Icon name="alert" size={13} />
        无法连接 {hubName}：{errorText(connection.reason)}
        {reset}
      </div>
    );
  }
  if (connection.state !== "reconnecting" || reconnectGrace !== null) return null;
  return (
    <div className={`${styles.banner} ${styles.warn}`}>
      <Icon name="spin" size={13} spin />与 {hubName} 的连接已断开，正在重连（第{" "}
      {connection.attempt} 次）
      {reset}
    </div>
  );
}

// 断线横幅：与 Hub 断开后显示重连进度。

import { Icon } from "../components/Icon";
import { useMesh } from "../state/store";
import styles from "./ConnBanner.module.css";

export function ConnBanner() {
  const connection = useMesh((s) => s.connection);
  const hubName = useMesh((s) => s.hubName);
  if (connection.state !== "reconnecting") return null;
  return (
    <div className={styles.conn}>
      <Icon name="spin" size={13} spin />
      与 {hubName} 的连接已断开，正在重连（第 {connection.attempt} 次）
    </div>
  );
}

// 连接故障提示：给出明确重试入口，避免在空白页上无限等待。
import { Button } from "../../components/controls";
import styles from "./WebTab.module.css";

export function WebPreviewNotice(props: { error: string | null; onRetry: () => void }) {
  if (!props.error) return null;
  return (
    <div className={`${styles.errorWrap} ${styles.stageError}`} role="alert">
      <div className={styles.errorText}>{props.error}</div>
      <Button size="sm" variant="primary" onClick={props.onRetry}>
        重试连接
      </Button>
    </div>
  );
}

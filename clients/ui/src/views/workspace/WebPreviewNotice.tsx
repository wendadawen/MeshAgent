// 文件下载与连接故障均给出明确操作，避免在空白页上无限等待。
import { Button } from "../../components/controls";
import { canOpenDownloadOnClient } from "../../state/linkRouter";
import styles from "./WebTab.module.css";

export type WebDownloadNotice = { url: string; fileName: string };

export function WebPreviewNotice(props: {
  error: string | null;
  download: WebDownloadNotice | null;
  onRetry: () => void;
  onOpenDownload: (url: string) => void;
  onDismiss: () => void;
}) {
  if (props.download) {
    const { url, fileName } = props.download;
    const external = canOpenDownloadOnClient(url);
    return (
      <div className={`${styles.errorWrap} ${styles.stageError}`} role="status">
        <div className={styles.downloadTitle}>{fileName || "文件下载"}</div>
        <div className={styles.downloadHint}>
          {external
            ? "此链接返回下载文件，可在当前设备的系统浏览器中保存。"
            : "此页面的下载由宿主浏览器处理。"}
        </div>
        {external ? (
          <Button size="sm" variant="primary" onClick={() => props.onOpenDownload(url)}>
            在系统浏览器下载
          </Button>
        ) : null}
        <Button size="sm" onClick={props.onDismiss}>
          关闭提示
        </Button>
        {props.error ? (
          <Button size="sm" onClick={props.onRetry}>
            重试连接
          </Button>
        ) : null}
      </div>
    );
  }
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

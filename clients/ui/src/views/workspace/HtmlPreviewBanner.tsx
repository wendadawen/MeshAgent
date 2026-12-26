// HTML 双缓冲预览底部状态条：陈旧预览提示与外链/本地链接人工安全确认条。

import { Button } from "../../components/controls";
import layout from "../../components/layout.module.css";
import styles from "./HtmlDoubleBuffer.module.css";
import type { LinkPrompt } from "./htmlPreviewHelpers";

export function HtmlStaleBanner(props: {
  notice: string;
  onRetry: () => void;
  onDismiss: () => void;
}) {
  return (
    <div className={`${styles.banner} ${styles.bannerWarn}`} role="status">
      <span className={`${layout.truncateFlex} ${styles.bannerText}`}>{props.notice}</span>
      <div className={styles.bannerActions}>
        <Button size="xs" variant="primary" onClick={props.onRetry}>
          重试
        </Button>
        <Button size="xs" variant="ghost" onClick={props.onDismiss}>
          关闭
        </Button>
      </div>
    </div>
  );
}

export function HtmlLinkBanner(props: {
  prompt: LinkPrompt;
  onOpenLocal: (url: string) => void;
  onOpenExternal: (url: string) => void;
  onCopyLink: (url: string) => void;
  onDismiss: () => void;
}) {
  const { prompt } = props;
  return (
    <div
      className={
        prompt.kind === "blocked" ? `${styles.banner} ${styles.bannerWarn}` : styles.banner
      }
      role="status"
    >
      <span className={`${layout.truncateFlex} ${styles.bannerText}`} title={prompt.url}>
        {prompt.kind === "blocked"
          ? `已阻止不安全链接：${prompt.url}`
          : prompt.kind === "local"
            ? `本地链接：${prompt.url}`
            : `外部链接：${prompt.url}`}
      </span>
      <div className={styles.bannerActions}>
        {prompt.kind === "local" ? (
          <Button size="xs" variant="primary" onClick={() => props.onOpenLocal(prompt.url)}>
            打开
          </Button>
        ) : null}
        {prompt.kind === "external" ? (
          <>
            <Button size="xs" variant="primary" onClick={() => props.onOpenExternal(prompt.url)}>
              打开链接
            </Button>
            <Button size="xs" onClick={() => props.onCopyLink(prompt.url)}>
              复制
            </Button>
          </>
        ) : null}
        <Button size="xs" variant="ghost" onClick={props.onDismiss}>
          关闭
        </Button>
      </div>
    </div>
  );
}

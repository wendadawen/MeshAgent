// 本机同机真窗口模式卡片展示组件（纯展示，从 WebTab 拆出控制单文件体量）。

import { Icon } from "../../components/Icon";
import { Button } from "../../components/controls";
import { isBlankBrowserUrl } from "./webViewport";
import styles from "./WebTab.module.css";

interface WebNativeCardProps {
  title: string;
  url: string;
  onFocusWindow: () => void;
  onEmbedPreview: () => void;
  onCloseBrowser: () => void;
}

export function WebNativeCard(props: WebNativeCardProps) {
  const { title, url, onFocusWindow, onEmbedPreview, onCloseBrowser } = props;
  return (
    <div className={styles.nativeCard}>
      <div className={styles.nativeIcon}>
        <Icon name="globe" size={22} />
      </div>
      <div className={styles.nativeTitle}>{title}</div>
      <div className={styles.nativeUrl}>
        {isBlankBrowserUrl(url) ? "在上方地址栏输入网址，或直接切到 Chrome 窗口浏览" : url}
      </div>
      <div className={styles.nativeHint}>
        正在本机专属 Chrome 窗口中以原生画质运行，登录状态与 AI 实时共享。
      </div>
      <div className={styles.nativeActions}>
        <Button size="sm" variant="primary" onClick={onFocusWindow}>
          <Icon name="external" size={13} />
          切到 Chrome 窗口
        </Button>
        <Button size="sm" variant="ghost" onClick={onEmbedPreview}>
          <Icon name="eye" size={13} />
          在面板内预览
        </Button>
        <Button size="sm" variant="ghost" onClick={onCloseBrowser}>
          <Icon name="power" size={13} />
          退出浏览器
        </Button>
      </div>
    </div>
  );
}

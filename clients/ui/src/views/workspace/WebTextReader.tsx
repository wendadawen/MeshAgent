// 网页正文提取浮层：供移动端与桌面端一键自由划选、复制页面纯文本（报表数字、任务 ID、报错栈等）。

import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { copyText } from "../../state/ui";
import styles from "./WebTab.module.css";

interface WebTextReaderProps {
  text: string;
  loading: boolean;
  onRefresh: () => void;
  onClose: () => void;
}

export function WebTextReader(props: WebTextReaderProps) {
  const { text, loading, onRefresh, onClose } = props;
  return (
    <div className={styles.textReader} role="region" aria-label="页面正文提取">
      <div className={styles.textReaderBar}>
        <span className={styles.textReaderTitle}>页面正文（可自由划选复制）</span>
        <div className={styles.textReaderActions}>
          <IconButton title="重新提取" disabled={loading} onClick={onRefresh}>
            <Icon name="refresh" size={13} />
          </IconButton>
          <Button
            size="xs"
            variant="primary"
            disabled={loading || !text}
            onClick={() => copyText(text, "已复制页面正文")}
          >
            复制全文
          </Button>
          <IconButton title="关闭" onClick={onClose}>
            <Icon name="x" size={14} />
          </IconButton>
        </div>
      </div>
      <div className={styles.textReaderScroll}>
        {loading ? (
          <div className={styles.empty}>正在提取页面文字…</div>
        ) : text ? (
          <pre className={styles.textReaderBody}>{text}</pre>
        ) : (
          <div className={styles.empty}>当前页面无可提取正文</div>
        )}
      </div>
    </div>
  );
}

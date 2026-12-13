// 正式输入和轮内插话使用同一个消息气泡，保留原始图片和复制操作。
import { memo } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, ImageAttachments } from "../../components/controls";
import { clock, fullTime } from "../../state/format";
import type { Draft } from "../../state/types";
import { copyText, openLightbox } from "../../state/ui";
import styles from "./Flow.module.css";

export const UserMessage = memo(function UserMessage({
  entry,
  steer,
}: {
  entry: Draft & { ts: number };
  steer?: boolean;
}) {
  return (
    <div className={styles.user}>
      {steer ? <span className={styles.steer}>插话</span> : null}
      <ImageAttachments images={entry.images} onOpen={openLightbox} />
      {entry.text ? <div className={styles.bubble}>{entry.text}</div> : null}
      <div className={styles.umeta}>
        <span title={fullTime(entry.ts)}>{clock(entry.ts)}</span>
        {entry.text ? (
          <IconButton size="sm" title="复制" onClick={() => copyText(entry.text)}>
            <Icon name="copy" size={12} />
          </IconButton>
        ) : null}
      </div>
    </div>
  );
});

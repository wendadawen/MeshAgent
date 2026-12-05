// 输入舱辅助展示片段：排队条、斜杠命令浮层与待发图片预览。

import { Icon } from "../components/Icon";
import type { ImageAttachment, QueuedMessage, SlashCommand } from "../state/types";
import styles from "./ComposerBar.module.css";

export function QueueBar(props: {
  queue: QueuedMessage[];
  onSteer: (item: QueuedMessage) => void;
  onCancel: (queueId: string) => void;
}) {
  if (props.queue.length === 0) return null;
  return (
    <div className={styles.queue}>
      {props.queue.map((item) => (
        <div key={item.id} className={styles.qChip}>
          <Icon name="queue" size={14} className={styles.mutedIco} />
          <span className={styles.qText} title={item.text}>
            {item.text}
          </span>
          <button type="button" className={styles.qAct} title="立即发送（插话）" onClick={() => props.onSteer(item)}>
            <Icon name="steer" size={14} />
          </button>
          <button type="button" className={styles.qAct} title="移除" onClick={() => props.onCancel(item.id)}>
            <Icon name="x" size={13} />
          </button>
        </div>
      ))}
    </div>
  );
}

export function SlashMenu(props: {
  hints: SlashCommand[];
  activeIndex: number;
  onHover: (idx: number) => void;
  onPick: (name: string) => void;
}) {
  if (props.hints.length === 0) return null;
  return (
    <div className={styles.slash}>
      {props.hints.map((item, idx) => {
        const label = item.name.startsWith("/") ? item.name : `/${item.name}`;
        return (
          <button
            key={item.name}
            type="button"
            className={idx === props.activeIndex ? `${styles.sl} ${styles.slOn}` : styles.sl}
            onMouseEnter={() => props.onHover(idx)}
            onMouseDown={(e) => {
              e.preventDefault();
              props.onPick(item.name);
            }}
          >
            <span className={styles.mono}>{label}</span>
            <span className={styles.slDesc}>{item.description}</span>
          </button>
        );
      })}
    </div>
  );
}

export function AttachmentStrip(props: {
  images: ImageAttachment[];
  onRemove: (index: number) => void;
}) {
  if (props.images.length === 0) return null;
  return (
    <div className={styles.atts}>
      {props.images.map((img, i) => (
        <div key={`${img.name}-${i}`} className={styles.att}>
          <img className={styles.attImg} src={`data:${img.mime_type};base64,${img.data_base64}`} alt={img.name} />
          <span className={styles.attName}>{img.name}</span>
          <button type="button" className={styles.attDel} aria-label="移除" onClick={() => props.onRemove(i)}>
            <Icon name="x" size={10} />
          </button>
        </div>
      ))}
    </div>
  );
}

// 输入舱的附属部分：排队胶囊、斜杠命令浮层、待发图片。

import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import type { ImageAttachment, QueuedMessage, SlashCommand } from "../../state/types";
import styles from "./Composer.module.css";

export function QueueBar(props: {
  queue: QueuedMessage[];
  onSendNow: (item: QueuedMessage) => void;
  onRemove: (id: string) => void;
}) {
  if (props.queue.length === 0) return null;
  return (
    <div className={styles.queue}>
      {props.queue.map((item) => (
        <div key={item.id} className={styles.qchip}>
          <Icon name="queue" size={14} className={styles.qIco} />
          <span className={styles.qText} title={item.text}>
            {item.text || item.images[0]?.name}
          </span>
          <IconButton size="row" title="立即发送" onClick={() => props.onSendNow(item)}>
            <Icon name="inter" size={14} />
          </IconButton>
          <IconButton size="row" title="移除" onClick={() => props.onRemove(item.id)}>
            <Icon name="x" size={13} />
          </IconButton>
        </div>
      ))}
    </div>
  );
}

export function SlashMenu(props: {
  items: SlashCommand[];
  active: number;
  onHover: (i: number) => void;
  onPick: (name: string) => void;
}) {
  if (props.items.length === 0) return null;
  return (
    <div className={styles.slash}>
      {props.items.map((item, i) => (
        <button
          key={item.name}
          type="button"
          className={i === props.active ? `${styles.sl} ${styles.slOn}` : styles.sl}
          onMouseEnter={() => props.onHover(i)}
          onMouseDown={(e) => {
            e.preventDefault();
            props.onPick(item.name);
          }}
        >
          <span className={styles.slName}>{item.name}</span>
          <span className={styles.slDesc}>{item.description}</span>
        </button>
      ))}
    </div>
  );
}

export function Attachments(props: {
  images: ImageAttachment[];
  onRemove: (index: number) => void;
}) {
  if (props.images.length === 0) return null;
  return (
    <div className={styles.atts}>
      {props.images.map((img, i) => (
        <div key={`${img.name}${i}`} className={styles.att}>
          <img
            className={styles.attThumb}
            src={`data:${img.mime_type};base64,${img.data_base64}`}
            alt=""
          />
          <span className={styles.attName}>{img.name}</span>
          <button
            type="button"
            className={styles.attRemove}
            aria-label="移除"
            onClick={() => props.onRemove(i)}
          >
            <Icon name="x" size={10} />
          </button>
        </div>
      ))}
    </div>
  );
}

/** 读取图片文件为 base64（不含 data: 前缀）。 */
export function readImage(file: File): Promise<ImageAttachment | null> {
  return new Promise((resolve) => {
    const reader = new FileReader();
    reader.onload = () => {
      const url = typeof reader.result === "string" ? reader.result : "";
      const comma = url.indexOf(",");
      resolve(
        comma < 0
          ? null
          : {
              name: file.name || "粘贴的图片.png",
              mime_type: file.type,
              data_base64: url.slice(comma + 1),
            },
      );
    };
    reader.onerror = () => resolve(null);
    reader.readAsDataURL(file);
  });
}

// 图片附件缩略条（消息气泡内展示小卡，输入舱待发区为清爽方形缩略图，避免手机端展示无意义相册文件名）。

import { memo } from "react";
import type { ImageAttachment } from "../protocol";
import { Icon } from "./Icon";
import styles from "./ImageAttachments.module.css";

export const ImageAttachments = memo(function ImageAttachments(props: {
  images: ImageAttachment[];
  align?: "end" | "composer";
  onOpen?: (src: string) => void;
  onRemove?: (index: number) => void;
}) {
  if (props.images.length === 0) return null;
  const cls = props.align === "composer" ? `${styles.atts} ${styles.attsComposer}` : styles.atts;
  return (
    <div className={cls}>
      {props.images.map((img, i) => {
        const hasData = img.data_base64.trim().length > 0;
        const src = hasData ? `data:${img.mime_type};base64,${img.data_base64}` : "";
        if (props.onOpen && hasData) {
          return (
            <button
              key={`${img.name}${i}`}
              type="button"
              className={`${styles.att} ${styles.attZoom}`}
              title={img.name}
              onClick={() => props.onOpen?.(src)}
            >
              <img className={styles.attThumb} src={src} loading="lazy" decoding="async" alt="" />
              <span className={styles.attName}>{img.name}</span>
            </button>
          );
        }
        return (
          <div key={`${img.name}${i}`} className={styles.att} title={img.name}>
            {hasData ? (
              <img className={styles.attThumb} src={src} loading="lazy" decoding="async" alt="" />
            ) : (
              <span className={styles.attPlaceholder} aria-hidden="true">
                <Icon name="image" size={14} />
              </span>
            )}
            <span className={styles.attName}>{img.name}</span>
            {props.onRemove ? (
              <button
                type="button"
                className={styles.attRemove}
                aria-label="移除"
                onClick={() => props.onRemove?.(i)}
              >
                <Icon name="x" size={10} />
              </button>
            ) : null}
          </div>
        );
      })}
    </div>
  );
});

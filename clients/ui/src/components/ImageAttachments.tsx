// 图片附件缩略条（消息气泡内展示小卡，输入舱待发区为清爽方形缩略图，避免手机端展示无意义相册文件名）。

import { memo, useCallback, useState } from "react";
import type { ImageAttachment } from "../protocol";
import { Icon } from "./Icon";
import styles from "./ImageAttachments.module.css";

export const ImageAttachments = memo(function ImageAttachments(props: {
  images: ImageAttachment[];
  align?: "end" | "composer";
  onOpen?: (src: string) => void;
  onRemove?: (index: number) => void;
}) {
  const [failedSrcs, setFailedSrcs] = useState<Set<string>>(() => new Set());
  const markFailed = useCallback((src: string) => {
    setFailedSrcs((prev) => {
      if (prev.has(src)) return prev;
      const next = new Set(prev);
      next.add(src);
      return next;
    });
  }, []);

  if (props.images.length === 0) return null;
  const cls = props.align === "composer" ? `${styles.atts} ${styles.attsComposer}` : styles.atts;
  return (
    <div className={cls}>
      {props.images.map((img, i) => {
        const data = img.data_base64.trim();
        const hasData = data.length > 0;
        const src = hasData ? `data:${img.mime_type};base64,${data}` : "";
        const canShow = hasData && !failedSrcs.has(src);
        const canOpen = Boolean(props.onOpen && canShow);
        const itemKey = `${i}:${img.name}`;
        const thumb = canShow ? (
          <img
            className={styles.attThumb}
            src={src}
            loading="lazy"
            decoding="async"
            alt=""
            onError={() => markFailed(src)}
          />
        ) : (
          <span className={styles.attPlaceholder} aria-hidden="true">
            <Icon name="image" size={14} />
          </span>
        );

        if (canOpen && !props.onRemove) {
          return (
            <button
              key={itemKey}
              type="button"
              className={`${styles.att} ${styles.attZoom}`}
              title={img.name}
              onClick={() => props.onOpen?.(src)}
            >
              {thumb}
              <span className={styles.attName}>{img.name}</span>
            </button>
          );
        }

        return (
          <div
            key={itemKey}
            className={canOpen ? `${styles.att} ${styles.attZoom}` : styles.att}
            title={img.name}
            role={canOpen ? "button" : undefined}
            tabIndex={canOpen ? 0 : undefined}
            onClick={canOpen ? () => props.onOpen?.(src) : undefined}
            onKeyDown={
              canOpen
                ? (e) => {
                    if (e.key === "Enter" || e.key === " ") {
                      e.preventDefault();
                      props.onOpen?.(src);
                    }
                  }
                : undefined
            }
          >
            {thumb}
            <span className={styles.attName}>{img.name}</span>
            {props.onRemove ? (
              <button
                type="button"
                className={styles.attRemove}
                aria-label="移除"
                onClick={(e) => {
                  e.stopPropagation();
                  props.onRemove?.(i);
                }}
                onKeyDown={(e) => e.stopPropagation()}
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

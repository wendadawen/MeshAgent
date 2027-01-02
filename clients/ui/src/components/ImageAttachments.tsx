// 图片附件缩略条（消息气泡内展示小卡，输入舱待发区为清爽方形缩略图，避免手机端展示无意义相册文件名）。

import { memo, useCallback, useRef, useState } from "react";
import type { ImageAttachment } from "../protocol";
import { Icon } from "./Icon";
import styles from "./ImageAttachments.module.css";

const SAFE_RASTER_MIME_RE = /^image\/(?:png|jpe?g|gif|webp|avif|bmp)$/i;
const VALID_BASE64_RE = /^[A-Za-z0-9+/]+=*$/;
const BIDI_AND_CONTROL_RE =
  /[\u0000-\u001f\u007f-\u009f\u061c\u200b-\u200f\u202a-\u202e\u2066-\u2069\ufeff]/g;

function sanitizeDisplayName(raw: string): string {
  return raw.replace(BIDI_AND_CONTROL_RE, "");
}

function isSafeBase64Image(mime: string, rawBase64: string): string | null {
  const cleanMime = mime.trim().toLowerCase();
  if (!SAFE_RASTER_MIME_RE.test(cleanMime)) return null;
  const compact = rawBase64.replace(/\s+/g, "");
  if (!compact || !VALID_BASE64_RE.test(compact)) return null;
  return `data:${cleanMime};base64,${compact}`;
}

export const ImageAttachments = memo(function ImageAttachments(props: {
  images: ImageAttachment[];
  /** 还在处理的张数，排在末尾占位。 */
  processing?: number;
  align?: "end" | "composer";
  onOpen?: (src: string) => void;
  onRemove?: (index: number) => void;
}) {
  const failedRef = useRef<WeakSet<ImageAttachment>>(new WeakSet());
  const [, setFailedTick] = useState(0);
  const markFailed = useCallback((img: ImageAttachment) => {
    if (failedRef.current.has(img)) return;
    failedRef.current.add(img);
    setFailedTick((t) => t + 1);
  }, []);

  const processing = props.processing ?? 0;
  if (props.images.length === 0 && processing === 0) return null;
  const cls = props.align === "composer" ? `${styles.atts} ${styles.attsComposer}` : styles.atts;
  return (
    <div className={cls}>
      {props.images.map((img, i) => {
        const src = isSafeBase64Image(img.mime_type, img.data_base64) ?? "";
        const safeName = sanitizeDisplayName(img.name);
        const canShow = src.length > 0 && !failedRef.current.has(img);
        const canOpen = Boolean(props.onOpen && canShow);
        const itemKey = `${i}:${img.name}`;
        const thumb = canShow ? (
          <img
            className={styles.attThumb}
            src={src}
            loading="lazy"
            decoding="async"
            alt=""
            onError={() => markFailed(img)}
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
              title={safeName}
              onClick={() => props.onOpen?.(src)}
            >
              {thumb}
              <span className={styles.attName}>
                <bdi>{safeName}</bdi>
              </span>
            </button>
          );
        }

        return (
          <div
            key={itemKey}
            className={canOpen ? `${styles.att} ${styles.attZoom}` : styles.att}
            title={safeName}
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
            <span className={styles.attName}>
              <bdi>{safeName}</bdi>
            </span>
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
      {Array.from({ length: processing }, (_, i) => (
        <div key={`processing:${i}`} className={styles.att} role="status" aria-label="正在处理图片">
          <span className={styles.attPlaceholder}>
            <Icon name="spin" size={14} spin />
          </span>
        </div>
      ))}
    </div>
  );
});

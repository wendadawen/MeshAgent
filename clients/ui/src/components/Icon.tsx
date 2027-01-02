// 线性图标与厂商标识：小标（16px 无底色）、图块（34px）与空态大图块（52px）。

import type { ProviderKind } from "../protocol";
import { ICONS, VENDOR_GLYPHS, type IconName } from "./iconPaths";
import styles from "./Icon.module.css";

export type { IconName };

export function Icon(props: { name: IconName; size?: number; spin?: boolean; className?: string }) {
  const size = props.size ?? 16;
  const cls = [styles.ico, props.spin ? styles.spin : "", props.className ?? ""]
    .filter(Boolean)
    .join(" ");
  return (
    <svg className={cls} viewBox="0 0 24 24" width={size} height={size} aria-hidden="true">
      {ICONS[props.name]}
    </svg>
  );
}

/** 不带底色的厂商图形，由各品牌路径独立控制填充与描边以保证各尺寸饱满清晰。 */
function VendorGlyph(props: { kind: ProviderKind; size?: number }) {
  const size = props.size ?? 15;
  return (
    <svg
      className={styles.vendorGlyph}
      viewBox="0 0 24 24"
      width={size}
      height={size}
      aria-hidden="true"
    >
      {VENDOR_GLYPHS[props.kind]}
    </svg>
  );
}

const MARK_GLYPH = { mark: 16, tile: 25, hero: 38 } as const;

/** 厂商色标识：mark 16px 无底色小标、tile 34px 图块、hero 52px 空态图块。 */
export function VendorMark(props: {
  kind: ProviderKind;
  size?: keyof typeof MARK_GLYPH;
  title?: string;
}) {
  const size = props.size ?? "mark";
  return (
    <span
      className={`${styles.vendor} ${styles[size]}`}
      data-vendor={props.kind}
      title={props.title}
    >
      <VendorGlyph kind={props.kind} size={MARK_GLYPH[size]} />
    </span>
  );
}

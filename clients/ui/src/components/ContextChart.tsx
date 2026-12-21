// 会话上下文曲线，只读取 Hub 采样与统计。

import { memo, useId, useState } from "react";
import type { ContextResetKind, ContextSample } from "../protocol";
import styles from "./ContextChart.module.css";

interface ContextChartProps {
  points: readonly ContextSample[];
  peak: number;
  compactions: number;
  /** 模型上下文上限（与 autoCompactThreshold 配合决定是否叠加压缩红线）。 */
  limit?: number;
  /** 已知且小于 limit 的自动压缩触发水位 token 数。 */
  autoCompactThreshold?: number | null;
}

const VIEW_W = 280;
const VIEW_H = 84;
const PAD_L = 4;
const PAD_R = 4;
const PAD_T = 8;
const PAD_B = 8;
const PLOT_W = VIEW_W - PAD_L - PAD_R;
const BASELINE_Y = VIEW_H - PAD_B;

const RESET_LABEL: Record<ContextResetKind, string> = {
  compact: "压缩完成",
  switch: "线程切换",
};

function formatCompactTokens(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n >= 10_000_000 ? 0 : 1)}M`;
  if (n >= 1000) return `${(n / 1000).toFixed(n >= 100_000 ? 0 : 1)}k`;
  return String(Math.round(n));
}

function isMeasured(point: ContextSample): boolean {
  return point.measured ?? point.reset !== "switch";
}

type Point = { x: number; y: number; pt: ContextSample; measured: boolean };

function pathsFor(coords: Point[]): Point[][] {
  const paths: Point[][] = [];
  let segment: Point[] = [];
  for (const point of coords) {
    if (point.pt.reset === "switch") {
      if (segment.length > 0) paths.push(segment);
      segment = [];
    }
    if (point.measured) segment.push(point);
  }
  if (segment.length > 0) paths.push(segment);
  return paths;
}

export const ContextChart = memo(function ContextChart({
  points,
  peak,
  compactions,
  limit = 0,
  autoCompactThreshold = null,
}: ContextChartProps) {
  const gradId = useId();
  const [selectedSeq, setSelectedSeq] = useState<number | null>(null);
  if (points.length === 0) return null;

  const effectiveLimit = limit > 0 ? limit : (points[points.length - 1]?.limit ?? 0);
  const validThreshold =
    autoCompactThreshold != null &&
    autoCompactThreshold > 0 &&
    effectiveLimit > 0 &&
    autoCompactThreshold < effectiveLimit
      ? autoCompactThreshold
      : null;
  // 仅在曲线已逼近红线（≥ 55%）时抬高纵轴囊括红线，防止小会话曲线被压成贴底直线。
  const rawScale =
    validThreshold !== null && peak >= validThreshold * 0.55
      ? Math.max(peak, validThreshold * 1.05, 1000)
      : Math.max(peak, 1000);
  const step = 10 ** (Math.floor(Math.log10(rawScale)) - 1);
  const yMax = Math.ceil(rawScale / step) * step;
  const thresholdY =
    validThreshold !== null && validThreshold <= yMax
      ? PAD_T + (1 - Math.min(1, validThreshold / yMax)) * (BASELINE_Y - PAD_T)
      : null;
  const start = points[0]!.ts;
  const end = points[points.length - 1]!.ts;
  const span = Math.max(1, points.length - 1);
  // 按采样顺序均匀展开横轴，避免跨天休眠空窗挤扁近期活跃波动；悬停仍显示真实时间。
  const coords = points.map((pt, idx): Point => ({
    x: PAD_L + (points.length === 1 ? 0.5 : idx / span) * PLOT_W,
    y: PAD_T + (1 - Math.min(1, pt.used / yMax)) * (BASELINE_Y - PAD_T),
    pt,
    measured: isMeasured(pt),
  }));
  const found = coords.findIndex((point) => point.pt.seq === selectedSeq);
  const activeIdx = found >= 0 ? found : coords.length - 1;
  const active = coords[activeIdx]!;
  const activePt = active.pt;
  const activePct =
    active.measured && activePt.limit > 0
      ? Math.round((activePt.used / activePt.limit) * 100)
      : null;
  const date = new Date(activePt.ts);
  const time = date.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" });
  const multiDay = new Date(start).toDateString() !== new Date(end).toDateString();
  const shownTime = multiDay ? `${date.getMonth() + 1}/${date.getDate()} ${time}` : time;

  return (
    <div className={styles.wrap} onMouseLeave={() => setSelectedSeq(null)}>
      <div className={styles.head}>
        <span className={styles.title}>上下文变化</span>
        <span className={styles.stats}>
          {peak > 0 ? <span>峰值 {formatCompactTokens(peak)}</span> : null}
          {compactions > 0 ? (
            <span className={styles.compactBadge}>压缩 {compactions} 次</span>
          ) : null}
        </span>
      </div>

      {validThreshold !== null || peak > 0 ? (
        <div className={styles.meta}>
          {validThreshold !== null ? (
            <span className={thresholdY !== null ? styles.thresholdLegend : styles.thresholdHint}>
              {thresholdY !== null ? (
                <span className={styles.thresholdSwatch} aria-hidden="true" />
              ) : null}
              压缩 {formatCompactTokens(validThreshold)}
            </span>
          ) : null}
          {peak > 0 ? (
            <span
              className={styles.yMaxLabel}
              title={`纵轴刻度上限 ${formatCompactTokens(yMax)} tokens`}
            >
              {formatCompactTokens(yMax)}
            </span>
          ) : null}
        </div>
      ) : null}

      <div className={styles.canvas}>
        <svg
          className={styles.svg}
          viewBox={`0 0 ${VIEW_W} ${VIEW_H}`}
          role="img"
          aria-label="会话上下文长度变化曲线"
          tabIndex={0}
          onKeyDown={(event) => {
            if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
            event.preventDefault();
            const offset = event.key === "ArrowLeft" ? -1 : 1;
            const index = Math.max(0, Math.min(coords.length - 1, activeIdx + offset));
            setSelectedSeq(coords[index]!.pt.seq);
          }}
        >
          <defs>
            <linearGradient id={gradId} x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" className={styles.gradTop} />
              <stop offset="100%" className={styles.gradBottom} />
            </linearGradient>
          </defs>
          {[PAD_T, (PAD_T + BASELINE_Y) / 2, BASELINE_Y].map((y) => (
            <line key={y} x1={PAD_L} y1={y} x2={VIEW_W - PAD_R} y2={y} className={styles.grid} />
          ))}
          {thresholdY !== null && validThreshold !== null ? (
            <line
              x1={PAD_L}
              y1={thresholdY}
              x2={VIEW_W - PAD_R}
              y2={thresholdY}
              className={styles.thresholdLine}
            />
          ) : null}

          {pathsFor(coords).map((segment) => {
            const first = segment[0]!;
            const last = segment[segment.length - 1]!;
            if (segment.length === 1) {
              return (
                <circle key={first.pt.seq} cx={first.x} cy={first.y} r={2} className={styles.dot} />
              );
            }
            const line = segment
              .map((p, i) => `${i === 0 ? "M" : "L"}${p.x.toFixed(2)},${p.y.toFixed(2)}`)
              .join(" ");
            const area = `${line} L${last.x.toFixed(2)},${BASELINE_Y} L${first.x.toFixed(2)},${BASELINE_Y} Z`;
            return (
              <g key={first.pt.seq}>
                <path d={area} fill={`url(#${gradId})`} />
                <path d={line} className={styles.line} />
              </g>
            );
          })}

          {coords
            .filter((p) => p.pt.reset)
            .map((p) => (
              <line
                key={p.pt.seq}
                x1={p.x}
                x2={p.x}
                y1={PAD_T}
                y2={BASELINE_Y}
                className={styles.boundary}
              />
            ))}
          <line x1={active.x} x2={active.x} y1={PAD_T} y2={BASELINE_Y} className={styles.cursor} />
          {active.measured ? (
            <circle cx={active.x} cy={active.y} r={3.5} className={styles.dotActive} />
          ) : null}

          {coords.map((c, idx) => {
            const left = idx === 0 ? PAD_L : (coords[idx - 1]!.x + c.x) / 2;
            const right =
              idx === coords.length - 1 ? VIEW_W - PAD_R : (c.x + coords[idx + 1]!.x) / 2;
            return (
              <rect
                key={c.pt.seq}
                x={left}
                y={0}
                width={Math.max(0, right - left)}
                height={VIEW_H}
                className={styles.hit}
                onMouseEnter={() => setSelectedSeq(c.pt.seq)}
                onClick={() => setSelectedSeq(c.pt.seq)}
              />
            );
          })}
        </svg>
      </div>

      <div className={styles.foot}>
        <span className={styles.footTime}>{shownTime}</span>
        <span className={styles.footVal}>
          {active.measured ? formatCompactTokens(activePt.used) : "—"}
          {activePct !== null ? ` · ${activePct}%` : null}
        </span>
        {activePt.reset ? (
          <span className={styles.footTag}>{RESET_LABEL[activePt.reset]}</span>
        ) : null}
      </div>
    </div>
  );
});

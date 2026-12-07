// 会话上下文长度变化曲线（纯展示组件，不依赖 state/ 或 bridge/）。

import { useId, useState } from "react";
import styles from "./ContextChart.module.css";

export interface ContextChartPoint {
  seq: number;
  ts: number;
  used: number;
  limit: number;
  reset?: "compact" | "clear" | "switch";
}

interface ContextChartProps {
  points: readonly ContextChartPoint[];
  limit: number;
}

const VIEW_W = 280;
const VIEW_H = 88;
const PAD_L = 6;
const PAD_R = 6;
const PAD_T = 10;
const PAD_B = 10;
const PLOT_W = VIEW_W - PAD_L - PAD_R;
const PLOT_H = VIEW_H - PAD_T - PAD_B;

const RESET_LABEL: Record<NonNullable<ContextChartPoint["reset"]>, string> = {
  compact: "压缩回落",
  clear: "已清空",
  switch: "切换 Agent",
};

function formatCompactTokens(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n >= 10_000_000 ? 0 : 1)}M`;
  if (n >= 1000) return `${(n / 1000).toFixed(n >= 100_000 ? 0 : 1)}k`;
  return String(Math.round(n));
}

function formatClock(ts: number): string {
  const d = new Date(ts);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

export function ContextChart(props: ContextChartProps) {
  const { points, limit } = props;
  const gradId = useId();
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);

  if (points.length === 0) return null;

  const peak = points.reduce((max, p) => (p.used > max ? p.used : max), 0);
  const compactCount = points.filter((p) => p.reset === "compact").length;
  const effectiveLimit = limit > 0 ? limit : (points[points.length - 1]?.limit ?? 0);
  // 当峰值接近上限（≥65%）时把上限纳入纵轴，否则按峰值放大 1.15 倍，避免 1M 窗口下曲线贴底难辨。
  const showLimitLine = effectiveLimit > 0 && peak >= effectiveLimit * 0.65;
  const yMax = Math.max(showLimitLine ? effectiveLimit : peak * 1.15, 1000);

  const coords = points.map((pt, idx) => {
    const x =
      points.length === 1 ? PAD_L + PLOT_W / 2 : PAD_L + (idx / (points.length - 1)) * PLOT_W;
    const ratio = Math.min(1, Math.max(0, pt.used / yMax));
    const y = PAD_T + (1 - ratio) * PLOT_H;
    return { x, y, pt };
  });

  const linePath = coords
    .map((c, idx) => `${idx === 0 ? "M" : "L"}${c.x.toFixed(1)},${c.y.toFixed(1)}`)
    .join(" ");
  const baselineY = PAD_T + PLOT_H;
  const areaPath =
    coords.length >= 2
      ? `${linePath} L${coords[coords.length - 1]!.x.toFixed(1)},${baselineY.toFixed(1)} L${coords[0]!.x.toFixed(1)},${baselineY.toFixed(1)} Z`
      : "";

  const activeIdx =
    hoverIdx !== null && hoverIdx >= 0 && hoverIdx < points.length ? hoverIdx : points.length - 1;
  const active = coords[activeIdx];
  const activePt = active?.pt;
  const activeLimit = activePt && activePt.limit > 0 ? activePt.limit : effectiveLimit;
  const activePct =
    activePt && activeLimit > 0
      ? Math.min(100, Math.round((activePt.used / activeLimit) * 100))
      : null;

  const limitY = showLimitLine ? PAD_T + (1 - effectiveLimit / yMax) * PLOT_H : null;

  return (
    <div className={styles.wrap} onMouseLeave={() => setHoverIdx(null)}>
      <div className={styles.head}>
        <span className={styles.title}>上下文变化</span>
        <span className={styles.stats}>
          <span>峰值 {formatCompactTokens(peak)}</span>
          {compactCount > 0 ? (
            <span className={styles.compactBadge}>压缩 {compactCount} 次</span>
          ) : null}
        </span>
      </div>

      <div className={styles.canvas}>
        <svg
          className={styles.svg}
          viewBox={`0 0 ${VIEW_W} ${VIEW_H}`}
          role="img"
          aria-label="会话上下文长度变化曲线"
        >
          <defs>
            <linearGradient id={gradId} x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" className={styles.gradTop} />
              <stop offset="100%" className={styles.gradBottom} />
            </linearGradient>
          </defs>

          <line x1={PAD_L} y1={PAD_T} x2={VIEW_W - PAD_R} y2={PAD_T} className={styles.grid} />
          <line
            x1={PAD_L}
            y1={PAD_T + PLOT_H / 2}
            x2={VIEW_W - PAD_R}
            y2={PAD_T + PLOT_H / 2}
            className={styles.grid}
          />
          <line
            x1={PAD_L}
            y1={baselineY}
            x2={VIEW_W - PAD_R}
            y2={baselineY}
            className={styles.grid}
          />

          {limitY !== null ? (
            <line
              x1={PAD_L}
              y1={limitY}
              x2={VIEW_W - PAD_R}
              y2={limitY}
              className={styles.limitLine}
            />
          ) : null}

          {areaPath ? <path d={areaPath} fill={`url(#${gradId})`} /> : null}
          {coords.length >= 2 ? <path d={linePath} className={styles.line} /> : null}

          {active ? (
            <line x1={active.x} y1={PAD_T} x2={active.x} y2={baselineY} className={styles.cursor} />
          ) : null}

          {coords.map((c, idx) => {
            const isSelected = idx === activeIdx;
            const isReset = Boolean(c.pt.reset);
            if (!isSelected && !isReset && points.length > 12) return null;
            return (
              <circle
                key={c.pt.seq}
                cx={c.x}
                cy={c.y}
                r={isSelected ? 3.5 : isReset ? 3 : 2}
                className={
                  isReset
                    ? isSelected
                      ? styles.dotWarnActive
                      : styles.dotWarn
                    : isSelected
                      ? styles.dotActive
                      : styles.dot
                }
              />
            );
          })}

          {coords.map((c, idx) => {
            const prevX = idx === 0 ? PAD_L : (coords[idx - 1]!.x + c.x) / 2;
            const nextX =
              idx === coords.length - 1 ? VIEW_W - PAD_R : (c.x + coords[idx + 1]!.x) / 2;
            return (
              <rect
                key={`hit-${c.pt.seq}`}
                x={prevX}
                y={0}
                width={Math.max(4, nextX - prevX)}
                height={VIEW_H}
                className={styles.hit}
                onMouseEnter={() => setHoverIdx(idx)}
                onClick={() => setHoverIdx(idx)}
              />
            );
          })}
        </svg>
        <span className={styles.yMaxLabel}>{formatCompactTokens(yMax)}</span>
      </div>

      {activePt ? (
        <div className={styles.foot}>
          <span className={styles.footTime}>
            {points.length === 1 ? "当前样本" : formatClock(activePt.ts)}
          </span>
          <span className={styles.footVal}>
            {formatCompactTokens(activePt.used)}
            {activePct !== null ? ` (${activePct}%)` : ""}
          </span>
          {activePt.reset ? (
            <span className={styles.footTag}>{RESET_LABEL[activePt.reset]}</span>
          ) : points.length === 1 ? (
            <span className={styles.footHint}>继续对话后生成趋势</span>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

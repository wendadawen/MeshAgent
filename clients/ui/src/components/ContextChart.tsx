// 会话上下文曲线，只读取 Hub 采样与统计。

import { useId, useState } from "react";
import type { ContextResetKind, ContextSample } from "../protocol";
import styles from "./ContextChart.module.css";

interface ContextChartProps {
  points: readonly ContextSample[];
  peak: number;
  compactions: number;
}

const VIEW_W = 280;
const VIEW_H = 88;
const PAD_L = 6;
const PAD_R = 6;
const PAD_T = 10;
const PAD_B = 10;
const PLOT_W = VIEW_W - PAD_L - PAD_R;
const BASELINE_Y = VIEW_H - PAD_B;

const RESET_LABEL: Record<ContextResetKind, string> = {
  compact: "压缩完成",
  clear: "已清空",
  switch: "线程切换",
};

function formatCompactTokens(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n >= 10_000_000 ? 0 : 1)}M`;
  if (n >= 1000) return `${(n / 1000).toFixed(n >= 100_000 ? 0 : 1)}k`;
  return String(Math.round(n));
}

function isMeasured(point: ContextSample): boolean {
  return point.measured ?? (point.reset !== "clear" && point.reset !== "switch");
}

type Point = { x: number; y: number; pt: ContextSample; measured: boolean };

function pathsFor(coords: Point[]): Point[][] {
  const paths: Point[][] = [];
  let segment: Point[] = [];
  for (const point of coords) {
    if (point.pt.reset === "switch" || point.pt.reset === "clear") {
      if (segment.length > 0) paths.push(segment);
      segment = [];
    }
    if (point.measured) segment.push(point);
  }
  if (segment.length > 0) paths.push(segment);
  return paths;
}

export function ContextChart({ points, peak, compactions }: ContextChartProps) {
  const gradId = useId();
  const [selectedSeq, setSelectedSeq] = useState<number | null>(null);
  if (points.length === 0) return null;

  const scale = Math.max(peak, 1000);
  const step = 10 ** (Math.floor(Math.log10(scale)) - 1);
  const yMax = Math.ceil(scale / step) * step;
  // Hub 的序号决定先后，系统时钟回拨时把时间夹到上一采样点。
  let previousTs = points[0]!.ts;
  const times = points.map((point) => (previousTs = Math.max(previousTs, point.ts)));
  const start = times[0]!;
  const end = times[times.length - 1]!;
  const coords = points.map((pt, idx): Point => ({
    x: PAD_L + (end === start ? 0.5 : (times[idx]! - start) / (end - start)) * PLOT_W,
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
        {peak > 0 ? (
          <span className={styles.yMaxLabel}>{formatCompactTokens(yMax)} tokens</span>
        ) : null}
      </div>

      <div className={styles.foot}>
        <span className={styles.footTime}>{shownTime}</span>
        <span className={styles.footVal}>
          {active.measured ? formatCompactTokens(activePt.used) : "—"}
          {activePct !== null ? ` (${activePct}%)` : null}
        </span>
        {activePt.reset ? (
          <span className={styles.footTag}>{RESET_LABEL[activePt.reset]}</span>
        ) : null}
      </div>
    </div>
  );
}

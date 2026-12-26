// 声明式画布图表：仅使用已校验的有限数值和 SVG 图形，不执行画布提供的代码。

import { useEffect, useMemo, useState } from "react";
import { observeElementResize } from "../../../components/asyncHooks";
import { sliceUtf16Safe } from "../../../lib/format";
import { array, recordOf, text } from "./types";
import styles from "./CanvasPreview.module.css";

const COLORS = [
  "var(--color-accent)",
  "var(--color-ok)",
  "var(--canvas-series-3)",
  "var(--color-warn)",
  "var(--color-err)",
  "var(--canvas-series-6)",
];
const finite = (value: unknown, fallback = 0) =>
  typeof value === "number" && Number.isFinite(value) ? value : fallback;

function svgLen(value: number, min: number, max: number): number {
  if (!Number.isFinite(value)) return min;
  return Math.min(max, Math.max(min, value));
}

function chartReadingKey(
  type: string,
  categories: unknown,
  series: unknown,
  data: unknown,
  referenceLines: unknown,
): string {
  const brief = (value: unknown, limit: number) => {
    try {
      return JSON.stringify(value)?.slice(0, limit) ?? "";
    } catch {
      return "";
    }
  };
  return [
    type,
    brief(categories, 240),
    brief(series, 480),
    brief(data, 240),
    brief(referenceLines, 120),
  ].join("\u0001");
}

export function chartColor(index: number, tone?: unknown): string {
  switch (tone) {
    case "success":
      return "var(--color-ok)";
    case "danger":
      return "var(--color-err)";
    case "warning":
      return "var(--color-warn)";
    case "info":
      return "var(--color-accent)";
    case "neutral":
      return "var(--color-text-3)";
    default:
      return COLORS[index % COLORS.length] ?? COLORS[0]!;
  }
}

function Legend({ entries }: { entries: { name: string; color: string }[] }) {
  return (
    <div className={styles.legend}>
      {entries.map((entry, index) => (
        <span key={index}>
          <svg width="10" height="10" aria-hidden="true">
            <rect width="10" height="10" rx="2" fill={entry.color} />
          </svg>
          {entry.name}
        </span>
      ))}
    </div>
  );
}

export function CanvasChart({
  type,
  props,
}: {
  type: "BarChart" | "LineChart" | "PieChart";
  props: Record<string, unknown>;
}) {
  const [containerEl, setContainerEl] = useState<HTMLDivElement | null>(null);
  const [measuredWidth, setMeasuredWidth] = useState(480);
  const [reading, setReading] = useState("");
  useEffect(() => {
    if (!containerEl) return;
    const measure = () => setMeasuredWidth(Math.max(360, Math.floor(containerEl.clientWidth)));
    measure();
    return observeElementResize(containerEl, measure);
  }, [containerEl]);
  const readingKey = useMemo(
    () => chartReadingKey(type, props.categories, props.series, props.data, props.referenceLines),
    [type, props.categories, props.series, props.data, props.referenceLines],
  );
  useEffect(() => {
    setReading("");
  }, [readingKey]);

  if (type === "PieChart") {
    const items = array(props.data)
      .slice(0, 100)
      .map(recordOf)
      .map((item, index) => ({
        name: text(item.label),
        value: Math.max(0, finite(item.value)),
        color: chartColor(index, item.tone),
      }));
    const total = items.reduce((sum, item) => sum + item.value, 0);
    if (total <= 0) return null;
    if (!Number.isFinite(total)) return <div className={styles.unsupported}>图表数值超出范围</div>;
    let offset = 0;
    return (
      <div ref={setContainerEl} className={styles.chart}>
        <svg viewBox="0 0 200 200" className={styles.pie} role="img" aria-label="构成图">
          {items.map((item, index) => {
            const part = (item.value / total) * 100;
            const start = offset;
            offset += part;
            return (
              <circle
                key={index}
                cx="100"
                cy="100"
                r={props.donut ? 75 : 50}
                fill="none"
                stroke={item.color}
                strokeWidth={props.donut ? 30 : 100}
                pathLength="100"
                strokeDasharray={`${part} ${100 - part}`}
                strokeDashoffset={-start}
                transform="rotate(-90 100 100)"
              >
                <title>
                  {item.name}: {item.value}
                </title>
              </circle>
            );
          })}
          {props.donut ? (
            <text x="100" y="105" textAnchor="middle" className={styles.chartLabel}>
              {total.toLocaleString()}
            </text>
          ) : null}
        </svg>
        <Legend
          entries={items.map((item) => ({ ...item, name: `${item.name} (${item.value})` }))}
        />
      </div>
    );
  }

  const categories = array(props.categories).slice(0, 120).map(text);
  const series = array(props.series)
    .slice(0, 16)
    .map(recordOf)
    .map((item, index) => ({
      name: text(item.name),
      values: array(item.data)
        .slice(0, categories.length)
        .map((value) => (typeof value === "number" && Number.isFinite(value) ? value : null)),
      color: chartColor(index, item.tone),
      tone: item.tone,
    }));
  if (!categories.length || !series.length) return null;
  const stacked = type === "BarChart" && Boolean(props.stacked || props.normalized);
  const horizontal = type === "BarChart" && Boolean(props.horizontal);
  const normalized = stacked && Boolean(props.normalized);
  const values = series.map((item) => categories.map((_, i) => item.values[i] ?? null));
  if (normalized) {
    let overflowed = false;
    categories.forEach((_, index) => {
      const total = values.reduce((sum, row) => sum + Math.max(0, row[index] ?? 0), 0);
      if (!Number.isFinite(total)) {
        overflowed = true;
        return;
      }
      for (const row of values)
        if (row[index] !== null)
          row[index] = total ? (Math.max(0, row[index] ?? 0) / total) * 100 : 0;
    });
    if (overflowed) return <div className={styles.unsupported}>图表数值超出范围</div>;
  }
  const referenceLines = array(props.referenceLines)
    .slice(0, 8)
    .map(recordOf)
    .filter((line) => typeof line.value === "number" && Number.isFinite(line.value));
  const hasValidValue = values.some((row) => row.some((v) => v !== null));
  if (!hasValidValue) return <div className={styles.unsupported}>图表缺少有效数据</div>;
  const totals = stacked
    ? categories.flatMap((_, index) => [
        values.reduce((sum, row) => sum + Math.max(0, row[index] ?? 0), 0),
        values.reduce((sum, row) => sum + Math.min(0, row[index] ?? 0), 0),
      ])
    : values.flat().filter((v): v is number => v !== null);
  if (!totals.length) return <div className={styles.unsupported}>图表缺少有效数据</div>;
  const domain = [...totals, ...referenceLines.map((line) => line.value as number)];
  if (props.beginAtZero !== false || stacked) domain.push(0);
  const low = normalized ? 0 : finite(props.yMin, Math.min(...domain));
  const high = normalized ? 100 : finite(props.yMax, Math.max(...domain));
  const min = Math.min(low, high);
  const range = Math.max(low, high) - min;
  if (!Number.isFinite(min) || !Number.isFinite(range)) {
    return <div className={styles.unsupported}>图表数值超出范围</div>;
  }
  const span = range > 0 ? range : Math.max(1, Math.abs(min) * 0.1);
  const max = min + span;
  if (!Number.isFinite(span) || !Number.isFinite(max)) {
    return <div className={styles.unsupported}>图表数值超出范围</div>;
  }
  const width = svgLen(Math.min(1400, measuredWidth), 1, 1400);
  const height = svgLen(
    Math.min(
      1800,
      Math.max(180, finite(props.height, 260), horizontal ? categories.length * 24 + 56 : 0),
    ),
    180,
    1800,
  );
  const left = horizontal ? 135 : 76,
    right = 18,
    top = 12,
    bottom = 44;
  const plotW = width - left - right,
    plotH = height - top - bottom;
  const project = (value: number) => Math.max(0, Math.min(1, (value - min) / span));
  const x = (value: number) => svgLen(left + project(value) * plotW, 0, width);
  const y = (value: number) => svgLen(top + (1 - project(value)) * plotH, 0, height);
  const categorySize = (horizontal ? plotH : plotW) / categories.length;
  const format = (value: number) => {
    const formatted = Number.isFinite(value) ? Number(value.toPrecision(4)).toLocaleString() : "";
    return `${normalized ? "" : text(props.valuePrefix)}${formatted}${normalized ? "%" : text(props.valueSuffix)}`;
  };
  // 先除后乘避免大区间 `span * i` 溢出为 Infinity。
  const tickStep = span / 4;
  const ticks = Array.from({ length: 5 }, (_, i) => {
    if (i === 0) return min;
    if (i === 4) return max;
    const v = min + tickStep * i;
    return Number.isFinite(v) ? v : i < 2 ? min : max;
  });

  return (
    <div ref={setContainerEl} className={styles.chart}>
      {series.length > 1 ? <Legend entries={series} /> : null}
      <svg
        viewBox={`0 0 ${width} ${height}`}
        width={width}
        height={height}
        role="img"
        aria-label={series.map((item) => item.name).join("、")}
        className={styles.plot}
      >
        {ticks.map((tick, index) =>
          horizontal ? (
            <g key={index}>
              <line
                x1={x(tick)}
                y1={top}
                x2={x(tick)}
                y2={top + plotH}
                className={styles.chartGrid}
              />
              <text x={x(tick)} y={height - 20} textAnchor="middle" className={styles.chartLabel}>
                {format(tick)}
              </text>
            </g>
          ) : (
            <g key={index}>
              <line
                x1={left}
                y1={y(tick)}
                x2={width - right}
                y2={y(tick)}
                className={styles.chartGrid}
              />
              <text x={left - 8} y={y(tick) + 4} textAnchor="end" className={styles.chartLabel}>
                {format(tick)}
              </text>
            </g>
          ),
        )}
        {categories.map((category, index) => {
          if (
            !horizontal &&
            categories.length * 34 > plotW &&
            index % Math.ceil((categories.length * 34) / plotW) !== 0
          )
            return null;
          const middle = (index + 0.5) * categorySize;
          return horizontal ? (
            <text
              key={index}
              x={left - 8}
              y={top + middle + 4}
              textAnchor="end"
              className={styles.chartLabel}
            >
              {sliceUtf16Safe(category, 18)}
              <title>{category}</title>
            </text>
          ) : (
            <text
              key={index}
              x={left + middle}
              y={height - 24}
              textAnchor="middle"
              className={styles.chartLabel}
            >
              {sliceUtf16Safe(category, 16)}
              <title>{category}</title>
            </text>
          );
        })}
        {type === "LineChart"
          ? series.map((item, si) => {
              const points = categories.map((_, index) => {
                const value = values[si]?.[index] ?? null;
                return value === null
                  ? null
                  : { index, value, x: left + (index + 0.5) * categorySize, y: y(value) };
              });
              const segments: { x: number; y: number }[][] = [];
              let current: { x: number; y: number }[] = [];
              for (const point of points) {
                if (point) current.push(point);
                else if (current.length) {
                  segments.push(current);
                  current = [];
                }
              }
              if (current.length) segments.push(current);
              return (
                <g key={si}>
                  {segments.map((segment, index) => {
                    const linePoints = segment.map((point) => `${point.x},${point.y}`).join(" ");
                    return (
                      <g key={index}>
                        {props.fill ? (
                          <polygon
                            points={`${segment[0]?.x},${y(min)} ${linePoints} ${segment.at(-1)?.x},${y(min)}`}
                            fill={item.color}
                            fillOpacity="0.12"
                          />
                        ) : null}
                        <polyline
                          points={linePoints}
                          fill="none"
                          stroke={item.color}
                          strokeWidth="2"
                        />
                      </g>
                    );
                  })}
                  {points.map((point, index) => {
                    if (!point) return null;
                    const label = `${item.name} · ${categories[point.index]}: ${format(point.value)}`;
                    return (
                      <g key={index}>
                        <circle
                          cx={point.x}
                          cy={point.y}
                          r="4"
                          fill={item.color}
                          onClick={() => setReading(label)}
                        >
                          <title>{label}</title>
                        </circle>
                        {props.showValues && categories.length <= 20 ? (
                          <text
                            x={point.x}
                            y={point.y - 8}
                            textAnchor="middle"
                            className={styles.chartLabel}
                          >
                            {format(point.value)}
                          </text>
                        ) : null}
                      </g>
                    );
                  })}
                </g>
              );
            })
          : categories.map((category, ci) => {
              let positive = 0,
                negative = 0;
              return (
                <g key={ci}>
                  {series.map((item, si) => {
                    const value = values[si]?.[ci] ?? null;
                    if (value === null) return null;
                    const start = stacked ? (value >= 0 ? positive : negative) : 0;
                    if (stacked) {
                      if (value >= 0) positive += value;
                      else negative += value;
                    }
                    const lane = (categorySize * 0.76) / (stacked ? 1 : series.length);
                    const shift =
                      ci * categorySize + categorySize * 0.12 + (stacked ? 0 : si * lane);
                    const end = start + value;
                    const rect = horizontal
                      ? {
                          x: Math.min(x(start), x(end)),
                          y: top + shift,
                          width: Math.abs(x(end) - x(start)),
                          height: lane,
                        }
                      : {
                          x: left + shift,
                          y: Math.min(y(start), y(end)),
                          width: lane,
                          height: Math.abs(y(end) - y(start)),
                        };
                    const color =
                      series.length === 1 && !stacked && !item.tone ? chartColor(ci) : item.color;
                    const label = `${item.name} · ${category}: ${format(value)}`;
                    return (
                      <g key={si}>
                        <rect {...rect} fill={color} rx="2" onClick={() => setReading(label)}>
                          <title>{label}</title>
                        </rect>
                        {!stacked &&
                        (props.showValues === true ||
                          (props.showValues !== false &&
                            series.length === 1 &&
                            categories.length <= 8)) ? (
                          <text
                            x={horizontal ? x(end) + 4 : rect.x + rect.width / 2}
                            y={horizontal ? rect.y + rect.height / 2 + 4 : y(end) - 5}
                            textAnchor={horizontal ? "start" : "middle"}
                            className={styles.chartLabel}
                          >
                            {format(value)}
                          </text>
                        ) : null}
                      </g>
                    );
                  })}
                </g>
              );
            })}
        {referenceLines.map((line, index) => {
          const value = finite(line.value);
          if (value < min || value > max) return null;
          const color = chartColor(0, line.tone ?? "neutral");
          const px = horizontal ? x(value) : left;
          const py = horizontal ? top : y(value);
          return (
            <g key={index}>
              <line
                x1={px}
                y1={py}
                x2={horizontal ? px : left + plotW}
                y2={horizontal ? top + plotH : py}
                stroke={color}
                strokeDasharray="5 4"
              />
              <text
                x={horizontal ? px : left + 5}
                y={horizontal ? top + 12 : py - 5}
                textAnchor={horizontal ? "middle" : undefined}
                className={styles.chartLabel}
              >
                {text(line.label)}
              </text>
            </g>
          );
        })}
      </svg>
      {reading ? (
        <div className={styles.chartReading} role="status">
          {reading}
        </div>
      ) : null}
    </div>
  );
}

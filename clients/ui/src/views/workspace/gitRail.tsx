// Git 提交图单行轨道：扁平单层 SVG（移除嵌套 svg 与 non-scaling-stroke，降低 WKWebView/Android 光栅开销）。

import { memo } from "react";
import type { GraphRow } from "./gitGraph";
import styles from "./GitTab.module.css";

const LANE_W = 12;
const ROW_VIEW_H = 24;
const laneX = (lane: number) => 6 + lane * LANE_W;

export const CommitRail = memo(function CommitRail({ row }: { row: GraphRow }) {
  const width = row.columns * LANE_W;
  const x = laneX(row.lane);
  const merge = row.commit.parents.length > 1;
  return (
    <svg
      className={styles.graphSvg}
      width={width}
      height={ROW_VIEW_H}
      viewBox={`0 0 ${width} ${ROW_VIEW_H}`}
      aria-hidden="true"
    >
      {row.edges.map(({ from, to, color, part }, i) => {
        const a = laneX(from);
        const b = laneX(to);
        const start = part === "out" ? 12 : 0;
        const end = part === "in" ? 12 : ROW_VIEW_H;
        const d =
          a === b
            ? `M${a} ${start}V${end}`
            : part === "in"
              ? `M${a} 0 Q${a} 12 ${b} 12`
              : `M${a} 12 Q${b} 12 ${b} ${ROW_VIEW_H}`;
        return <path key={i} d={d} data-track={color} />;
      })}
      <g data-track={row.color}>
        <circle cx={x} cy={12} r={merge ? 4.5 : 4} className={merge ? styles.merge : styles.node} />
        {merge ? <circle cx={x} cy={12} r={1.9} fill="currentColor" /> : null}
      </g>
    </svg>
  );
});

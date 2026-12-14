// Git 提交图单行轨道：连线用行高归一化坐标，节点用外层画布的实际半径。

import { memo } from "react";
import type { GraphRow } from "./gitGraph";
import styles from "./GitTab.module.css";

const laneX = (lane: number) => 6 + lane * 12;

export const CommitRail = memo(function CommitRail({ row }: { row: GraphRow }) {
  const width = row.columns * 12;
  const x = laneX(row.lane);
  const merge = row.commit.parents.length > 1;
  return (
    <svg className={styles.graphSvg} width={width} height="100%" aria-hidden="true">
      <svg viewBox={`0 0 ${width} 24`} preserveAspectRatio="none">
        {row.edges.map(({ from, to, color, part }, i) => {
          const a = laneX(from);
          const b = laneX(to);
          const start = part === "out" ? 12 : 0;
          const end = part === "in" ? 12 : 24;
          const d =
            a === b
              ? `M${a} ${start}V${end}`
              : part === "in"
                ? `M${a} 0 Q${a} 12 ${b} 12`
                : `M${a} 12 Q${b} 12 ${b} 24`;
          return <path key={i} d={d} data-track={color} vectorEffect="non-scaling-stroke" />;
        })}
      </svg>
      <g data-track={row.color}>
        <circle
          cx={x}
          cy="50%"
          r={merge ? 4.5 : 4}
          className={merge ? styles.merge : styles.node}
        />
        {merge ? <circle cx={x} cy="50%" r={1.9} fill="currentColor" /> : null}
      </g>
    </svg>
  );
});

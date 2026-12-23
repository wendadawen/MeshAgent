// Git 面板模式切换栏（工作区与历史 / 分支总改动 / 忽略空白）。

import { memo } from "react";
import { Button } from "../../components/controls";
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

export const IgnoreWsToggle = memo(function IgnoreWsToggle(props: {
  active: boolean;
  onToggle: () => void;
}) {
  return (
    <Button
      size="xs"
      variant={props.active ? "primary" : "ghost"}
      aria-pressed={props.active}
      onClick={props.onToggle}
    >
      忽略空白
    </Button>
  );
});

export const GitModeBar = memo(function GitModeBar(props: {
  viewMode: "history" | "branch";
  ignoreWhitespace: boolean;
  onSelectMode: (mode: "history" | "branch") => void;
  onToggleIgnoreWhitespace: () => void;
}) {
  const { viewMode, ignoreWhitespace } = props;
  return (
    <div className={styles.modeBar}>
      <div className={styles.modeSeg}>
        <button
          type="button"
          aria-label="工作区与历史"
          aria-pressed={viewMode === "history"}
          className={
            viewMode === "history" ? `${styles.modeBtn} ${styles.modeBtnOn}` : styles.modeBtn
          }
          onClick={() => props.onSelectMode("history")}
        >
          <span className={styles.modeFull} aria-hidden="true">
            工作区与历史
          </span>
          <span className={styles.modeShort} aria-hidden="true">
            历史
          </span>
        </button>
        <button
          type="button"
          aria-label="分支总改动"
          aria-pressed={viewMode === "branch"}
          className={
            viewMode === "branch" ? `${styles.modeBtn} ${styles.modeBtnOn}` : styles.modeBtn
          }
          onClick={() => props.onSelectMode("branch")}
        >
          <span className={styles.modeFull} aria-hidden="true">
            分支总改动
          </span>
          <span className={styles.modeShort} aria-hidden="true">
            分支改动
          </span>
        </button>
      </div>
      <span className={styles.modeSpacer} />
      {viewMode === "branch" ? (
        <div className={styles.modeActions}>
          <IgnoreWsToggle active={ignoreWhitespace} onToggle={props.onToggleIgnoreWhitespace} />
        </div>
      ) : null}
    </div>
  );
});

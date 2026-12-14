// 纯展示统一 Diff 视图：按新增、删除、区块头与上下文着色，供单文件预览 Diff 与 Git 提交详情复用。

import { memo, useMemo } from "react";
import styles from "./DiffLines.module.css";

function lineClass(line: string): string | undefined {
  if (line.startsWith("+") && !line.startsWith("+++")) return `${styles.line} ${styles.add}`;
  if (line.startsWith("-") && !line.startsWith("---")) return `${styles.line} ${styles.del}`;
  if (line.startsWith("@@")) return `${styles.line} ${styles.hunk}`;
  return styles.line;
}

export const DiffLines = memo(function DiffLines(props: {
  diff: string;
  variant?: "card" | "pane";
}) {
  const { diff, variant = "card" } = props;
  const lines = useMemo(() => (diff ? diff.split("\n") : []), [diff]);
  return (
    <pre className={variant === "pane" ? `${styles.pre} ${styles.pane}` : styles.pre}>
      {lines.map((line, i) => (
        <div key={i} className={lineClass(line)}>
          {line || " "}
        </div>
      ))}
    </pre>
  );
});

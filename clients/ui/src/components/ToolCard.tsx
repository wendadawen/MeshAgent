// 纯展示工具调用卡片：紧凑单行预览 + 终端风格展开面板 + 长输出「展开全部」。

import { useState } from "react";
import { Icon } from "./Icon";
import styles from "./ToolCard.module.css";

const PREVIEW_LIMIT = 1200;

export function ToolCard(props: {
  name: string;
  inputSummary: string;
  outputSummary: string | null;
  ok: boolean | null;
}) {
  const [open, setOpen] = useState(false);
  const [showFull, setShowFull] = useState(false);
  const running = props.ok === null;
  const output = props.outputSummary ?? "";
  const isLong = output.length > PREVIEW_LIMIT;
  const visibleOutput = isLong && !showFull ? `${output.slice(0, PREVIEW_LIMIT)}…` : output;

  const previewLine = firstLine(props.inputSummary);
  const statusIcon = running ? (
    <Icon name="spin" size={14} spin className={styles.stRun} />
  ) : props.ok ? (
    <Icon name="check" size={14} className={styles.stOk} />
  ) : (
    <Icon name="x" size={14} className={styles.stErr} />
  );

  return (
    <div className={open ? `${styles.tool} ${styles.open}` : styles.tool}>
      <button type="button" className={styles.head} onClick={() => setOpen((v) => !v)}>
        {statusIcon}
        <span className={styles.kind}>{props.name}</span>
        <span className={styles.preview}>{previewLine || (running ? "执行中…" : "完成")}</span>
        <span className={styles.chev}>
          <Icon name="chevR" size={13} />
        </span>
      </button>
      {open ? (
        <div className={styles.term}>
          {props.inputSummary ? (
            <div className={styles.cmd}>
              <span className={styles.prompt}>$</span>
              <span>{props.inputSummary}</span>
            </div>
          ) : null}
          {visibleOutput ? <pre className={styles.out}>{visibleOutput}</pre> : null}
          {isLong ? (
            <div className={styles.moreBar}>
              <button
                type="button"
                className={styles.moreBtn}
                onClick={() => setShowFull((v) => !v)}
              >
                {showFull ? "收起长输出" : `展开全部（共 ${output.length} 字符）`}
              </button>
            </div>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

function firstLine(text: string): string {
  const line = text.split("\n")[0]?.trim() ?? "";
  return line.length > 96 ? `${line.slice(0, 96)}…` : line;
}

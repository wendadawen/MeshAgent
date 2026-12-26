// 选行引用与行内审查批注浮条：支持直接引用选中行区间、按当前 Hub 分桶暂存多条批注并一键汇总回流至输入框。

import { createContext, memo, useContext, useEffect, useState, type KeyboardEvent } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import {
  addReviewAnnotation,
  clearReviewAnnotations,
  flushReviewAnnotationsToComposer,
  formatLineRangeLabel,
  formatQuoteMention,
  removeReviewAnnotation,
  useReviewAnnotations,
  type LineSelection,
} from "../../state/reviewAnnotations";
import { toast, useMesh } from "../../state/store";
import { insertToComposer } from "../../state/ui";
import { useNarrow } from "../hooks";
import styles from "./ReviewQuoteBar.module.css";

/** 全屏预览退出回调上下文：引用或批量批注回流输入框时同步退出全屏，避免全屏层遮挡输入框。 */
export const FullscreenExitContext = createContext<(() => void) | null>(null);

export const ReviewSelectionBar = memo(function ReviewSelectionBar(props: {
  sessionId: string;
  selection: LineSelection;
  onClear: () => void;
}) {
  const { sessionId, selection, onClear } = props;
  const exitFullscreen = useContext(FullscreenExitContext);
  const hubId = useMesh((s) => s.hubId);
  const archived = useMesh((s) =>
    Boolean(s.sessions.find((item) => item.id === sessionId)?.archived),
  );
  const narrow = useNarrow();
  const ime = useCompositionGuard();
  const [composing, setComposing] = useState(false);
  const [note, setNote] = useState("");
  const label = formatLineRangeLabel(selection.path, selection.startLine, selection.endLine);

  // 选区跨文件/跨行、切换会话或切换 Hub 时立即重置批注草稿，防止草稿串台错绑。
  useEffect(() => {
    setComposing(false);
    setNote("");
  }, [hubId, sessionId, selection.path, selection.startLine, selection.endLine]);

  const handleQuote = () => {
    if (archived) return;
    const mention = formatQuoteMention(selection.path, selection.startLine, selection.endLine);
    exitFullscreen?.();
    insertToComposer(sessionId, mention);
    toast(`已引用 ${mention}`, "check");
    setComposing(false);
    setNote("");
    onClear();
  };

  const handleSaveNote = () => {
    if (archived) return;
    const saved = addReviewAnnotation({
      sessionId,
      hubId,
      path: selection.path,
      startLine: selection.startLine,
      endLine: selection.endLine,
      note,
    });
    if (!saved) return;
    toast(`已暂存批注 ${label}`, "check");
    setNote("");
    setComposing(false);
    onClear();
  };

  const handleKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (ime.shouldIgnoreKeyDown(e)) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      setComposing(false);
      setNote("");
    } else if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      handleSaveNote();
    }
  };

  return (
    <div className={styles.selectionBar} role="region" aria-label="选行引用与批注">
      <div className={styles.selectionHead}>
        <span className={styles.rangeTag} title={label}>
          {label}
        </span>
        {narrow ? null : <span className={styles.hint}>Shift+点击扩展区间</span>}
        <div className={styles.actions}>
          <Button size="xs" disabled={archived} onClick={handleQuote}>
            直接引用
          </Button>
          <Button
            size="xs"
            disabled={archived}
            variant={composing ? "primary" : "ghost"}
            onClick={() => setComposing((v) => !v)}
          >
            添加批注
          </Button>
          <IconButton title="取消选择" onClick={onClear}>
            <Icon name="x" size={12} />
          </IconButton>
        </div>
      </div>
      {composing && !archived ? (
        <div className={styles.noteRow}>
          <input
            type="text"
            className={styles.noteInput}
            placeholder={narrow ? "输入行内审查批注…" : "输入行内审查批注（Enter 暂存，Esc 取消）…"}
            value={note}
            autoFocus
            onChange={(e) => setNote(e.target.value)}
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={handleKeyDown}
          />
          <Button size="xs" variant="primary" disabled={!note.trim()} onClick={handleSaveNote}>
            暂存批注
          </Button>
        </div>
      ) : null}
    </div>
  );
});

export const ReviewBatchDock = memo(function ReviewBatchDock(props: { sessionId: string }) {
  const { sessionId } = props;
  const exitFullscreen = useContext(FullscreenExitContext);
  const hubId = useMesh((s) => s.hubId);
  const archived = useMesh((s) =>
    Boolean(s.sessions.find((item) => item.id === sessionId)?.archived),
  );
  const items = useReviewAnnotations(sessionId);
  const [expanded, setExpanded] = useState(false);

  useEffect(() => {
    if (items.length === 0 && expanded) setExpanded(false);
  }, [items.length, expanded]);

  if (items.length === 0) return null;

  const handleFlush = () => {
    if (archived) return;
    const count = flushReviewAnnotationsToComposer(sessionId, hubId);
    if (count > 0) {
      exitFullscreen?.();
      toast(`已汇总回流 ${count} 条批注到输入框`, "check");
      setExpanded(false);
    }
  };

  return (
    <div className={styles.dock} role="region" aria-label="暂存的审查批注">
      <div className={styles.dockHead}>
        <button
          type="button"
          className={styles.dockToggle}
          aria-expanded={expanded}
          onClick={() => setExpanded((v) => !v)}
        >
          <Icon name={expanded ? "chevD" : "chevR"} size={12} />
          <span>已收集 {items.length} 条批注</span>
        </button>
        <div className={styles.actions}>
          <Button
            size="xs"
            variant="primary"
            disabled={archived}
            title={archived ? "会话已归档，无法写入输入框" : undefined}
            onClick={handleFlush}
          >
            一键汇总回流输入框
          </Button>
          <Button size="xs" onClick={() => clearReviewAnnotations(sessionId, hubId)}>
            清空
          </Button>
        </div>
      </div>
      {expanded ? (
        <div className={styles.dockList}>
          {items.map((item) => {
            const label = formatLineRangeLabel(item.path, item.startLine, item.endLine);
            const slash = label.lastIndexOf("/");
            const dirPart = slash >= 0 ? label.slice(0, slash + 1) : "";
            const filePart = slash >= 0 ? label.slice(slash + 1) : label;
            return (
              <div key={item.id} className={styles.dockItem}>
                <span className={styles.dockItemLoc} title={label}>
                  {dirPart ? <span className={styles.dockItemDir}>{dirPart}</span> : null}
                  <span className={styles.dockItemFile}>{filePart}</span>
                </span>
                <span className={styles.dockItemNote}>{item.note}</span>
                <IconButton
                  title="删除批注"
                  onClick={() => removeReviewAnnotation(sessionId, item.id, hubId)}
                >
                  <Icon name="x" size={11} />
                </IconButton>
              </div>
            );
          })}
        </div>
      ) : null}
    </div>
  );
});

// 无缝贴合输入舱顶部的排队消息托盘：支持多行原地编辑、按条目互斥锁操作、立即发送、搁置态一键续队与移动端折叠。

import { memo, useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { useKeyedLock, useMountedRef } from "../../components/asyncHooks";
import { IconButton } from "../../components/controls";
import { shouldIgnoreImeKeyDown } from "../../components/keys";
import { cancelQueued, sendQueuedNow } from "../../state/actions";
import { capabilities } from "../../state/connection";
import { prependHubDraft } from "../../state/drafts";
import { reportError } from "../../state/errors";
import { usePendingQueue } from "../../state/pendingSends";
import { resumeQueue, updateQueued } from "../../state/sessionOps";
import { useMesh } from "../../state/store";
import type { QueuedMessage } from "../../state/types";
import styles from "./QueueTray.module.css";

/** 编辑框高度受限时保证光标所在行留在可视区域内。 */
function revealEditCaret(el: HTMLTextAreaElement) {
  if (el.scrollHeight <= el.clientHeight) return;
  const pos = el.selectionEnd ?? el.value.length;
  if (pos >= el.value.length) {
    el.scrollTop = el.scrollHeight;
    return;
  }
  if (pos <= 0) {
    el.scrollTop = 0;
    return;
  }
  const totalLines = el.value.split("\n").length;
  const caretLine = el.value.slice(0, pos).split("\n").length;
  const approxY = ((caretLine - 0.5) / totalLines) * el.scrollHeight;
  const pad = 12;
  if (approxY < el.scrollTop + pad) {
    el.scrollTop = Math.max(0, approxY - pad);
  } else if (approxY > el.scrollTop + el.clientHeight - pad) {
    el.scrollTop = approxY - el.clientHeight + pad;
  }
}

/** 输入舱排队消息操作 Hook：按 item.id 互斥锁住编辑、提权与撤回，并支持搁置态续队。 */
export function useComposerQueue(sid: string, onReturned: () => void) {
  const { busyKeys, run } = useKeyedLock(reportError);
  const lockKey = (queueId: string) => `${sid}:${queueId}`;
  const isQueueItemBusy = useCallback(
    (queueId: string) => busyKeys.has(`${sid}:${queueId}`),
    [busyKeys, sid],
  );
  const sendQueuedItem = useCallback(
    (item: QueuedMessage) => {
      run(lockKey(item.id), () => sendQueuedNow(sid, item));
    },
    [sid, run],
  );
  const editQueuedItem = useCallback(
    (queueId: string, text: string): Promise<boolean> =>
      new Promise<boolean>((resolve) => {
        let ran = false;
        run(lockKey(queueId), async () => {
          ran = true;
          try {
            const ok = await updateQueued(sid, queueId, text);
            resolve(ok);
          } catch (err) {
            resolve(false);
            throw err;
          }
        });
        if (!ran) resolve(false);
      }),
    [sid, run],
  );
  /** 撤回后文字和图片回到输入框，接在已经写的内容前面。 */
  const returnQueuedItem = useCallback(
    (item: QueuedMessage) => {
      run(lockKey(item.id), async () => {
        const { hubId } = useMesh.getState();
        const message = await cancelQueued(sid, item.id);
        if (!message) return;
        const { text, images } = message;
        useMesh.setState((s) => prependHubDraft(s, hubId, sid, { text, images }));
        onReturned();
      });
    },
    [sid, run, onReturned],
  );
  const resumeHeldQueue = useCallback(() => resumeQueue(sid), [sid]);
  return { sendQueuedItem, editQueuedItem, returnQueuedItem, resumeHeldQueue, isQueueItemBusy };
}

export const QueueTray = memo(function QueueTray(props: {
  sessionId: string;
  queue: QueuedMessage[];
  held: boolean;
  interactive: boolean;
  archived: boolean;
  isBusy?: (queueId: string) => boolean;
  onSendNow?: (item: QueuedMessage) => void;
  onEdit: (queueId: string, text: string) => Promise<boolean>;
  onReturn: (item: QueuedMessage) => void;
  onResume: () => Promise<boolean>;
  onReturnFocus?: () => void;
}) {
  const {
    sessionId,
    queue,
    held,
    interactive,
    archived,
    isBusy,
    onSendNow,
    onEdit,
    onReturn,
    onResume,
    onReturnFocus,
  } = props;
  const sending = usePendingQueue(sessionId);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [draftText, setDraftText] = useState("");
  const [savingId, setSavingId] = useState<string | null>(null);
  const [resuming, setResuming] = useState(false);
  const [mobileExpanded, setMobileExpanded] = useState(false);
  const trayRef = useRef<HTMLDivElement>(null);
  const editInputRef = useRef<HTMLTextAreaElement>(null);
  const prevMeasuredIdRef = useRef<string | null>(null);
  const prevEditLenRef = useRef(0);
  const lastTaHRef = useRef(0);
  const prevEditStateRef = useRef<{ sessionId: string; editingId: string | null }>({
    sessionId,
    editingId: null,
  });
  const mountedRef = useMountedRef();
  const sessionIdRef = useRef(sessionId);
  sessionIdRef.current = sessionId;
  const editingIdRef = useRef<string | null>(editingId);
  editingIdRef.current = editingId;
  const savingIdRef = useRef<string | null>(null);
  const saveSeqRef = useRef(0);

  useEffect(() => {
    saveSeqRef.current += 1;
    savingIdRef.current = null;
    setEditingId(null);
    setDraftText("");
    setSavingId(null);
    setResuming(false);
    setMobileExpanded(false);
  }, [sessionId]);

  // 正在编辑或保存的条目已出队或被删除时自动退出编辑态并释放保存锁。
  useEffect(() => {
    if (editingId && !queue.some((it) => it.id === editingId)) {
      if (savingIdRef.current === editingId) {
        saveSeqRef.current += 1;
        savingIdRef.current = null;
      }
      setEditingId(null);
      setDraftText("");
      setSavingId((prev) => (prev === editingId ? null : prev));
    } else if (savingIdRef.current && !queue.some((it) => it.id === savingIdRef.current)) {
      saveSeqRef.current += 1;
      savingIdRef.current = null;
      setSavingId(null);
    }
  }, [editingId, queue]);

  useEffect(() => {
    if (!editingId) return;
    const el = editInputRef.current;
    if (!el) return;
    el.focus({ preventScroll: true });
    el.setSelectionRange(el.value.length, el.value.length);
    revealEditCaret(el);
    if (typeof ResizeObserver === "undefined") return;
    let prevW = el.clientWidth;
    let prevH = el.clientHeight;
    const ro = new ResizeObserver(() => {
      const w = el.clientWidth;
      const h = el.clientHeight;
      const widthChanged = w !== prevW;
      if (widthChanged) {
        prevW = w;
        const prevTop = el.scrollTop;
        el.style.setProperty("--q-ta-h", "0px");
        const nextH = Math.max(0, el.scrollHeight);
        lastTaHRef.current = nextH;
        if (nextH > 0) el.style.setProperty("--q-ta-h", `${nextH}px`);
        else el.style.removeProperty("--q-ta-h");
        el.scrollTop = prevTop;
      }
      if (widthChanged || h !== prevH) {
        prevH = el.clientHeight;
        if (document.activeElement === el) revealEditCaret(el);
      }
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [editingId]);

  // 退出原地编辑后在桌面端安全归还焦点（仅当焦点落回 body 且无模态浮层时生效）。
  useEffect(() => {
    const prev = prevEditStateRef.current;
    prevEditStateRef.current = { sessionId, editingId };
    if (prev.sessionId !== sessionId || !prev.editingId || editingId !== null) return;
    if (!capabilities().hasHardwareKeyboard) return;
    const active = document.activeElement;
    if (active && active !== document.body) return;
    if (
      document.querySelector('[data-fullscreen-overlay], [role="dialog"], [role="alertdialog"]')
    ) {
      return;
    }
    if (onReturnFocus) {
      onReturnFocus();
    } else {
      const fallback = trayRef.current?.querySelector<HTMLElement>(
        'button[aria-label="编辑排队消息"]:not(:disabled)',
      );
      fallback?.focus({ preventScroll: true });
    }
  }, [sessionId, editingId, onReturnFocus]);

  // 多行编辑框按内容自动增高：仅在文本缩短时重置 0px 探测，同行或正向输入零回流。
  useLayoutEffect(() => {
    const el = editInputRef.current;
    if (!editingId || !el) {
      prevMeasuredIdRef.current = null;
      prevEditLenRef.current = 0;
      lastTaHRef.current = 0;
      return;
    }
    const switchedItem = prevMeasuredIdRef.current !== editingId;
    const shrank = !switchedItem && draftText.length < prevEditLenRef.current;
    prevMeasuredIdRef.current = editingId;
    prevEditLenRef.current = draftText.length;
    if (switchedItem) lastTaHRef.current = 0;
    if (!draftText) {
      if (lastTaHRef.current !== 0) {
        lastTaHRef.current = 0;
        el.style.removeProperty("--q-ta-h");
      }
      return;
    }
    if (!shrank || lastTaHRef.current === 0) {
      const sh = el.scrollHeight;
      if (sh > el.clientHeight + 1 && sh !== lastTaHRef.current) {
        lastTaHRef.current = sh;
        el.style.setProperty("--q-ta-h", `${sh}px`);
      }
      if (!switchedItem && document.activeElement === el) revealEditCaret(el);
      return;
    }
    const prevTop = el.scrollTop;
    el.style.setProperty("--q-ta-h", "0px");
    const nextH = Math.max(0, el.scrollHeight);
    if (nextH > 0) {
      lastTaHRef.current = nextH;
      el.style.setProperty("--q-ta-h", `${nextH}px`);
    } else {
      lastTaHRef.current = 0;
      el.style.removeProperty("--q-ta-h");
    }
    el.scrollTop = prevTop;
    if (document.activeElement === el) revealEditCaret(el);
  }, [editingId, draftText]);

  const count = queue.length + sending.length;
  if (count === 0) return null;

  const canMutate = interactive && !archived;
  const editingItem = editingId ? (queue.find((it) => it.id === editingId) ?? null) : null;
  const showHeader = held || count > 1;
  const collapseMobile = count > 1 && !mobileExpanded;

  const saving = savingId !== null && savingId === editingId;

  const beginEdit = (item: QueuedMessage) => {
    if (!canMutate || isBusy?.(item.id) || savingIdRef.current !== null) return;
    setEditingId(item.id);
    setDraftText(item.text);
  };

  const cancelEdit = () => {
    saveSeqRef.current += 1;
    savingIdRef.current = null;
    setEditingId(null);
    setDraftText("");
    setSavingId(null);
  };

  const commitEdit = async (item: QueuedMessage) => {
    if (savingIdRef.current !== null || !canMutate || isBusy?.(item.id)) return;
    const trimmed = draftText.trim();
    if (!trimmed && item.images.length === 0) return;
    if (trimmed === item.text.trim()) {
      cancelEdit();
      return;
    }
    const expectedSid = sessionId;
    const expectedEditId = item.id;
    const seq = (saveSeqRef.current += 1);
    // 同步武装 ref 守卫，防止同 tick 双击保存并发触发两次 onEdit。
    savingIdRef.current = expectedEditId;
    setSavingId(expectedEditId);
    try {
      const ok = await onEdit(item.id, trimmed);
      if (
        !mountedRef.current ||
        saveSeqRef.current !== seq ||
        sessionIdRef.current !== expectedSid ||
        editingIdRef.current !== expectedEditId
      ) {
        return;
      }
      if (ok) cancelEdit();
    } finally {
      if (saveSeqRef.current === seq) {
        savingIdRef.current = null;
        if (mountedRef.current && sessionIdRef.current === expectedSid) {
          setSavingId((prev) => (prev === expectedEditId ? null : prev));
        }
      }
    }
  };

  const handleResume = async () => {
    if (resuming || !canMutate) return;
    const expectedSid = sessionId;
    setResuming(true);
    try {
      await onResume();
    } finally {
      if (mountedRef.current && sessionIdRef.current === expectedSid) {
        setResuming(false);
      }
    }
  };

  return (
    <div
      ref={trayRef}
      className={held ? `${styles.tray} ${styles.trayHeld}` : styles.tray}
      data-queue-tray
    >
      {showHeader ? (
        <div className={styles.head}>
          <span className={styles.headLeft}>
            <Icon name="queue" size={13} className={held ? styles.heldIco : styles.ico} />
            <span className={styles.headTitle}>
              {held ? `队列已暂停 · ${count} 条` : `排队中 · ${count} 条`}
            </span>
          </span>
          <span className={styles.headRight}>
            {held && !archived ? (
              <button
                type="button"
                className={styles.resumeBtn}
                disabled={!canMutate || resuming}
                onClick={() => void handleResume()}
              >
                {resuming ? "恢复中…" : "继续队列"}
              </button>
            ) : null}
            {count > 1 && !editingItem ? (
              <button
                type="button"
                className={styles.mobileToggle}
                aria-expanded={!collapseMobile}
                onClick={() => setMobileExpanded((v) => !v)}
              >
                {!collapseMobile ? "收起" : "展开"}
                <Icon name={!collapseMobile ? "chevD" : "chevR"} size={12} />
              </button>
            ) : null}
          </span>
        </div>
      ) : null}
      {editingItem ? (
        (() => {
          const itemBusy = Boolean(isBusy?.(editingItem.id));
          const hasImages = editingItem.images.length > 0;
          return (
            <div className={styles.editRow}>
              <textarea
                ref={editInputRef}
                rows={1}
                className={styles.editInput}
                value={draftText}
                disabled={!canMutate || saving || itemBusy}
                aria-label="编辑排队消息"
                placeholder={hasImages ? "补充文字说明…" : "输入消息内容…"}
                onChange={(e) => setDraftText(e.target.value)}
                onKeyDown={(e) => {
                  if (shouldIgnoreImeKeyDown(e)) return;
                  if (
                    e.key === "Enter" &&
                    capabilities().hasHardwareKeyboard &&
                    !e.shiftKey &&
                    !e.metaKey &&
                    !e.ctrlKey &&
                    !e.altKey
                  ) {
                    e.preventDefault();
                    void commitEdit(editingItem);
                  } else if (e.key === "Escape") {
                    e.preventDefault();
                    e.stopPropagation();
                    cancelEdit();
                  }
                }}
              />
              <span className={styles.acts}>
                <IconButton
                  size="row"
                  title="保存"
                  aria-label="保存"
                  disabled={!canMutate || saving || itemBusy || (!draftText.trim() && !hasImages)}
                  onClick={() => void commitEdit(editingItem)}
                >
                  <Icon name="check" size={13} />
                </IconButton>
                <IconButton
                  size="row"
                  title="取消编辑"
                  aria-label="取消编辑"
                  disabled={saving || itemBusy}
                  onClick={cancelEdit}
                >
                  <Icon name="x" size={13} />
                </IconButton>
              </span>
            </div>
          );
        })()
      ) : (
        <div
          className={collapseMobile ? `${styles.list} ${styles.listCollapsedMobile}` : styles.list}
        >
          {queue.map((item) => {
            const itemBusy = Boolean(isBusy?.(item.id));
            return (
              <div key={item.id} className={styles.row}>
                <QueueItemLabel item={item} tagged={!showHeader} />
                <span className={styles.acts}>
                  {onSendNow ? (
                    <IconButton
                      size="row"
                      title="立即发送"
                      aria-label="立即发送"
                      disabled={!canMutate || itemBusy}
                      onClick={() => onSendNow(item)}
                    >
                      <Icon name="up" size={13} />
                    </IconButton>
                  ) : null}
                  <IconButton
                    size="row"
                    title="编辑排队消息"
                    aria-label="编辑排队消息"
                    disabled={!canMutate || itemBusy}
                    onClick={() => beginEdit(item)}
                  >
                    <Icon name="compose" size={13} />
                  </IconButton>
                  <IconButton
                    size="row"
                    title="撤回到输入框"
                    aria-label="撤回到输入框"
                    disabled={!canMutate || itemBusy}
                    onClick={() => onReturn(item)}
                  >
                    <Icon name="restore" size={13} />
                  </IconButton>
                </span>
              </div>
            );
          })}
          {sending.map((item) => (
            <div key={item.key} className={styles.row}>
              <QueueItemLabel item={item} tagged={!showHeader} />
              <span className={styles.sending} role="status" aria-label="发送中">
                <Icon name="spin" size={12} spin />
              </span>
            </div>
          ))}
        </div>
      )}
    </div>
  );
});

function QueueItemLabel(props: { item: Pick<QueuedMessage, "text" | "images">; tagged: boolean }) {
  const { text, images } = props.item;
  const label = text || images[0]?.name || "图片消息";
  return (
    <>
      {props.tagged ? (
        <>
          <Icon name="queue" size={13} className={styles.ico} />
          <span className={styles.queueTag}>排队中</span>
        </>
      ) : null}
      <span className={styles.text} title={label}>
        {label}
      </span>
      {images.length > 0 ? (
        <span className={styles.imgBadge} title={`附带 ${images.length} 张图片`}>
          <Icon name="image" size={11} />
          {images.length}
        </span>
      ) : null}
    </>
  );
}

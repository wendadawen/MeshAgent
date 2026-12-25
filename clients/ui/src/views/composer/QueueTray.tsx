// 无缝贴合输入舱顶部的排队消息托盘：支持多行原地编辑、按条目互斥锁操作、立即发送、搁置态一键续队与移动端折叠。

import { memo, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { useMountedRef } from "../../components/asyncHooks";
import { IconButton } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { capabilities } from "../../state/connection";
import type { QueuedMessage } from "../../state/types";
import styles from "./QueueTray.module.css";

export const QueueTray = memo(function QueueTray(props: {
  sessionId: string;
  queue: QueuedMessage[];
  held: boolean;
  interactive: boolean;
  archived: boolean;
  isBusy?: (queueId: string) => boolean;
  onSendNow?: (item: QueuedMessage) => void;
  onEdit: (queueId: string, text: string) => Promise<boolean>;
  onDelete: (item: QueuedMessage) => void;
  onResume: () => Promise<boolean>;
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
    onDelete,
    onResume,
  } = props;
  const [editingId, setEditingId] = useState<string | null>(null);
  const [draftText, setDraftText] = useState("");
  const [saving, setSaving] = useState(false);
  const [resuming, setResuming] = useState(false);
  const [mobileExpanded, setMobileExpanded] = useState(false);
  const editInputRef = useRef<HTMLTextAreaElement>(null);
  const mountedRef = useMountedRef();
  const sessionIdRef = useRef(sessionId);
  sessionIdRef.current = sessionId;
  const editingIdRef = useRef<string | null>(editingId);
  editingIdRef.current = editingId;
  const ime = useCompositionGuard();

  useEffect(() => {
    setEditingId(null);
    setDraftText("");
    setSaving(false);
    setResuming(false);
    setMobileExpanded(false);
  }, [sessionId]);

  // 正在编辑的条目已出队或被删除时自动退出编辑态。
  useEffect(() => {
    if (editingId && !queue.some((it) => it.id === editingId)) {
      setEditingId(null);
      setDraftText("");
      setSaving(false);
    }
  }, [editingId, queue]);

  useEffect(() => {
    if (!editingId) return;
    const el = editInputRef.current;
    if (!el) return;
    el.focus({ preventScroll: true });
    el.setSelectionRange(el.value.length, el.value.length);
  }, [editingId]);

  // 多行编辑框按内容自动增高，保留换行符并避免单行挤压。
  useLayoutEffect(() => {
    const el = editInputRef.current;
    if (!editingId || !el) return;
    el.style.setProperty("--q-ta-h", "0px");
    const sh = el.scrollHeight;
    if (sh > 0) el.style.setProperty("--q-ta-h", `${sh}px`);
    else el.style.removeProperty("--q-ta-h");
  }, [editingId, draftText]);

  if (queue.length === 0) return null;

  const canMutate = interactive && !archived;
  const showHeader = held || queue.length > 1;
  const collapseMobile = queue.length > 1 && !mobileExpanded && editingId === null;

  const beginEdit = (item: QueuedMessage) => {
    if (!canMutate || isBusy?.(item.id)) return;
    setEditingId(item.id);
    setDraftText(item.text);
    setMobileExpanded(true);
  };

  const cancelEdit = () => {
    setEditingId(null);
    setDraftText("");
    setSaving(false);
  };

  const commitEdit = async (item: QueuedMessage) => {
    if (saving || !canMutate || isBusy?.(item.id)) return;
    const trimmed = draftText.trim();
    if (!trimmed && item.images.length === 0) return;
    if (trimmed === item.text.trim()) {
      cancelEdit();
      return;
    }
    const expectedSid = sessionId;
    const expectedEditId = item.id;
    setSaving(true);
    try {
      const ok = await onEdit(item.id, trimmed);
      if (
        !mountedRef.current ||
        sessionIdRef.current !== expectedSid ||
        editingIdRef.current !== expectedEditId
      ) {
        return;
      }
      if (ok) cancelEdit();
    } finally {
      if (
        mountedRef.current &&
        sessionIdRef.current === expectedSid &&
        editingIdRef.current === expectedEditId
      ) {
        setSaving(false);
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
    <div className={held ? `${styles.tray} ${styles.trayHeld}` : styles.tray} data-queue-tray>
      {showHeader ? (
        <div className={styles.head}>
          <span className={styles.headLeft}>
            <Icon name="queue" size={13} className={held ? styles.heldIco : styles.ico} />
            <span className={styles.headTitle}>
              {held ? `队列已暂停 · ${queue.length} 条` : `排队中 · ${queue.length} 条`}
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
            {queue.length > 1 ? (
              <button
                type="button"
                className={styles.mobileToggle}
                aria-expanded={mobileExpanded}
                onClick={() => setMobileExpanded((v) => !v)}
              >
                {mobileExpanded ? "收起" : "展开"}
                <Icon name={mobileExpanded ? "chevD" : "chevR"} size={12} />
              </button>
            ) : null}
          </span>
        </div>
      ) : null}
      <div
        className={collapseMobile ? `${styles.list} ${styles.listCollapsedMobile}` : styles.list}
      >
        {queue.map((item) => {
          const isEditing = editingId === item.id;
          const itemBusy = Boolean(isBusy?.(item.id));
          const hasImages = item.images.length > 0;
          const label = item.text || item.images[0]?.name || "图片消息";
          if (isEditing) {
            return (
              <div key={item.id} className={`${styles.row} ${styles.rowEdit}`}>
                <textarea
                  ref={editInputRef}
                  rows={1}
                  className={styles.editInput}
                  value={draftText}
                  disabled={saving || itemBusy}
                  aria-label="编辑排队消息"
                  placeholder={hasImages ? "补充文字说明…" : "输入消息内容…"}
                  onChange={(e) => setDraftText(e.target.value)}
                  onCompositionStart={ime.onCompositionStart}
                  onCompositionEnd={ime.onCompositionEnd}
                  onKeyDown={(e) => {
                    if (ime.shouldIgnoreKeyDown(e)) return;
                    if (
                      e.key === "Enter" &&
                      capabilities().hasHardwareKeyboard &&
                      !e.shiftKey &&
                      !e.metaKey &&
                      !e.ctrlKey &&
                      !e.altKey
                    ) {
                      e.preventDefault();
                      void commitEdit(item);
                    } else if (e.key === "Escape") {
                      e.preventDefault();
                      cancelEdit();
                    }
                  }}
                />
                <IconButton
                  size="row"
                  title="保存"
                  aria-label="保存"
                  disabled={saving || itemBusy || (!draftText.trim() && !hasImages)}
                  onClick={() => void commitEdit(item)}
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
              </div>
            );
          }

          return (
            <div key={item.id} className={styles.row}>
              {!showHeader ? (
                <>
                  <Icon name="queue" size={13} className={styles.ico} />
                  <span className={styles.queueTag}>排队中</span>
                </>
              ) : null}
              <span className={styles.text} title={label}>
                {label}
              </span>
              {hasImages ? (
                <span className={styles.imgBadge} title={`附带 ${item.images.length} 张图片`}>
                  <Icon name="image" size={11} />
                  {item.images.length}
                </span>
              ) : null}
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
                  title="删除排队消息"
                  aria-label="删除排队消息"
                  disabled={!canMutate || itemBusy}
                  onClick={() => onDelete(item)}
                >
                  <Icon name="trash" size={13} />
                </IconButton>
              </span>
            </div>
          );
        })}
      </div>
    </div>
  );
});

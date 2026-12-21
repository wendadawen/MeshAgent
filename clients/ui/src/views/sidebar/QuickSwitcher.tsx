// 轻量 Mod+K 会话快切弹层：按标题/项目目录模糊筛选，优先展示待处理会话，完整兼容中文输入法。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Icon, VendorMark } from "../../components/Icon";
import { StatusDot, type DotTone } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { registerEscapeHandler, useFocusTrap } from "../../components/overlays";
import { selectSession } from "../../state/actions";
import { baseName, titleOf } from "../../state/format";
import { sessionById, sessionGroups } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { attentionOf, type SessionAttention } from "../../state/triage";
import type { Session } from "../../state/types";
import { searchMainSessions } from "./SessionList";
import { useSessionContentSearch } from "./useSessionContentSearch";
import styles from "./QuickSwitcher.module.css";

const ATTENTION_RANK: Record<SessionAttention, number> = {
  waiting: 0,
  error: 1,
  unread: 2,
  running: 3,
  idle: 4,
};

const ATTENTION_TONE: Record<SessionAttention, DotTone> = {
  waiting: "waiting",
  error: "error",
  unread: "unread",
  running: "running",
  idle: "idle",
};

const ATTENTION_TAG: Partial<Record<SessionAttention, { label: string; cls: string | undefined }>> =
  {
    waiting: { label: "待处理", cls: styles.tagWait },
    error: { label: "失败", cls: styles.tagErr },
    unread: { label: "未读", cls: styles.tagUnread },
  };

interface QuickItem {
  session: Session;
  attention: SessionAttention;
  note?: string;
  source: "local" | "content";
}

export function QuickSwitcher(props: { open: boolean; onClose: () => void }) {
  const { open, onClose } = props;
  const [query, setQuery] = useState("");
  const [activeIdx, setActiveIdx] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const switchedRef = useRef(false);
  const listRef = useRef<HTMLDivElement>(null);
  const ime = useCompositionGuard();
  const sessions = useMesh((s) => s.sessions);
  const currentId = useMesh((s) => s.activeId);
  const { hits: ftsHits, loading: ftsLoading } = useSessionContentSearch(query, open, true, 16);

  const { items, localCount } = useMemo(() => {
    if (!open) return { items: [] as QuickItem[], localCount: 0 };
    const { top, waitingParents, busyParents } = sessionGroups(sessions);
    const q = query.trim().toLowerCase();
    const raw = q
      ? searchMainSessions(sessions, q)
      : top.map((session) => ({ session, note: undefined }));
    const localItems: QuickItem[] = raw
      .map(({ session, note }) => ({
        session,
        note,
        source: "local" as const,
        attention: attentionOf(
          session,
          !session.archived && waitingParents.has(session.id),
          !session.archived && busyParents.has(session.id),
        ),
      }))
      .sort(
        (a, b) =>
          ATTENTION_RANK[a.attention] - ATTENTION_RANK[b.attention] ||
          b.session.updated_at - a.session.updated_at,
      );

    if (!q || ftsHits.length === 0) {
      return { items: localItems, localCount: localItems.length };
    }
    const seen = new Set(localItems.map((it) => it.session.id));
    const contentItems: QuickItem[] = [];
    for (const hit of ftsHits) {
      if (seen.has(hit.session_id)) continue;
      const matched = sessionById(sessions, hit.session_id);
      if (!matched || matched.parent_id) continue;
      seen.add(matched.id);
      const prefix = matched.archived ? "已归档 · " : "";
      contentItems.push({
        session: matched,
        note: `${prefix}${hit.snippet || "对话内容命中"}`,
        source: "content",
        attention: attentionOf(
          matched,
          !matched.archived && waitingParents.has(matched.id),
          !matched.archived && busyParents.has(matched.id),
        ),
      });
    }
    return { items: [...localItems, ...contentItems], localCount: localItems.length };
  }, [open, query, sessions, ftsHits]);

  const safeIdx = items.length > 0 ? Math.min(activeIdx, items.length - 1) : 0;

  const finishClose = useCallback(() => {
    onCloseRef.current();
  }, []);

  const pickItem = useCallback((item: QuickItem) => {
    switchedRef.current = true;
    selectSession(item.session.id);
    onCloseRef.current();
  }, []);

  useEffect(() => {
    if (!open) return;
    switchedRef.current = false;
    setQuery("");
    setActiveIdx(0);
    const raf = window.requestAnimationFrame(() => inputRef.current?.focus());
    const unregEsc = registerEscapeHandler(() => {
      onCloseRef.current();
      return true;
    }, 3);
    return () => {
      window.cancelAnimationFrame(raf);
      unregEsc();
    };
  }, [open]);

  useFocusTrap(panelRef, open, () => !switchedRef.current);

  useEffect(() => {
    if (!open || !listRef.current) return;
    const el = listRef.current.querySelector<HTMLElement>(`[data-idx="${safeIdx}"]`);
    el?.scrollIntoView?.({ block: "nearest" });
  }, [open, safeIdx]);

  if (!open) return null;

  return createPortal(
    <div
      className={styles.ovl}
      onClick={(e) => {
        if (e.target === e.currentTarget) finishClose();
      }}
    >
      <div
        ref={panelRef}
        tabIndex={-1}
        className={styles.panel}
        role="dialog"
        aria-modal="true"
        aria-label="快速切换会话"
      >
        <div className={styles.inputWrap}>
          <Icon name="search" size={16} />
          <input
            ref={inputRef}
            className={styles.input}
            value={query}
            placeholder="切换会话、搜项目目录或历史对话…"
            autoComplete="off"
            aria-label="搜索会话"
            onChange={(e) => {
              setQuery(e.target.value);
              setActiveIdx(0);
            }}
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={(e) => {
              if (ime.shouldIgnoreKeyDown(e)) return;
              if (e.key === "ArrowDown") {
                e.preventDefault();
                if (items.length > 0) setActiveIdx((i) => (i + 1) % items.length);
              } else if (e.key === "ArrowUp") {
                e.preventDefault();
                if (items.length > 0) setActiveIdx((i) => (i - 1 + items.length) % items.length);
              } else if (e.key === "Enter") {
                e.preventDefault();
                const target = items[safeIdx];
                if (target) pickItem(target);
              }
            }}
          />
          <span className={styles.hint}>Esc</span>
        </div>
        <div ref={listRef} className={styles.list} role="listbox">
          {items.length === 0 ? (
            <div className={styles.empty}>
              {ftsLoading ? "正在检索对话内容…" : "没有匹配的会话"}
            </div>
          ) : (
            items.map((item, idx) => {
              const { session, attention, note, source } = item;
              const selected = idx === safeIdx;
              const tag = ATTENTION_TAG[attention];
              const sub =
                note ??
                (!session.archived &&
                session.status === "waiting_approval" &&
                session.pending_summary
                  ? session.pending_summary
                  : session.cwd
                    ? baseName(session.cwd)
                    : "无项目");
              const showContentDivider = source === "content" && idx === localCount;
              return (
                <div key={session.id}>
                  {showContentDivider ? <div className={styles.sec}>对话内容命中</div> : null}
                  <button
                    type="button"
                    role="option"
                    aria-selected={selected}
                    data-idx={idx}
                    data-session-id={session.id}
                    className={selected ? `${styles.item} ${styles.itemActive}` : styles.item}
                    onMouseEnter={() => setActiveIdx(idx)}
                    onClick={() => pickItem(item)}
                  >
                    <StatusDot tone={ATTENTION_TONE[attention]} />
                    <span className={styles.body}>
                      <span className={styles.title}>{titleOf(session)}</span>
                      <span className={styles.sub}>{sub}</span>
                    </span>
                    <span className={styles.meta}>
                      {source === "content" ? <span className={styles.tag}>内容命中</span> : null}
                      {tag ? (
                        <span className={tag.cls ? `${styles.tag} ${tag.cls}` : styles.tag}>
                          {tag.label}
                        </span>
                      ) : null}
                      {session.id === currentId ? <span>当前</span> : null}
                      <VendorMark kind={session.provider} />
                    </span>
                  </button>
                </div>
              );
            })
          )}
          {ftsLoading && items.length > 0 ? (
            <div className={styles.sec}>正在检索对话内容…</div>
          ) : null}
        </div>
      </div>
    </div>,
    document.body,
  );
}

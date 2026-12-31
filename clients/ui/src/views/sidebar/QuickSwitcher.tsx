// 轻量 Mod+K 会话快切弹层：按标题/项目目录模糊筛选，优先展示待处理会话，完整兼容中文输入法。

import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Icon, VendorMark } from "../../components/Icon";
import { StatusDot, type DotTone } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import {
  registerEscapeHandler,
  useFocusTrap,
  useOverlayVisualViewport,
} from "../../components/overlays";
import { selectSession } from "../../state/actions";
import { baseName, titleOf } from "../../lib/format";
import { sessionGroups } from "../../state/sessionIndex";
import { useMesh } from "../../state/store";
import { attentionOf, type SessionAttention } from "../../state/triage";
import type { Session } from "../../state/types";
import { useModalBack } from "../hooks";
import { safeBidiText } from "../../lib/format";
import {
  mergeContentSearchHits,
  searchMainSessions,
  useSessionContentSearch,
} from "./useSessionContentSearch";
import styles from "./QuickSwitcher.module.css";

const ATTENTION_RANK: Record<SessionAttention, number> = {
  waiting: 0,
  error: 1,
  unread: 2,
  running: 3,
  idle: 4,
};

const ATTENTION_TONE: Partial<Record<SessionAttention, DotTone>> = {
  waiting: "waiting",
  error: "error",
  unread: "unread",
  running: "running",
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
  const ovlRef = useRef<HTMLDivElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const backdropDownRef = useRef(false);
  const listboxId = useId();
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const switchedRef = useRef(false);
  const listRef = useRef<HTMLDivElement>(null);
  const ime = useCompositionGuard();
  const hubId = useMesh((s) => s.hubId);
  const sessions = useMesh((s) => s.sessions);
  const currentId = useMesh((s) => s.activeId);
  const {
    hits: ftsHits,
    loading: ftsLoading,
    resultQuery,
  } = useSessionContentSearch(query, open, true, 16);

  const { items, localCount } = useMemo(() => {
    if (!open) return { items: [] as QuickItem[], localCount: 0 };
    const { top, waitingParents, busyParents } = sessionGroups(sessions);
    const trimmed = query.trim();
    const q = trimmed.toLowerCase();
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

    if (!q || resultQuery !== trimmed || ftsHits.length === 0) {
      return { items: localItems, localCount: localItems.length };
    }
    const seen = new Set(localItems.map((it) => it.session.id));
    const contentItems: QuickItem[] = mergeContentSearchHits(sessions, ftsHits, seen).map(
      ({ session, note }) => ({
        session,
        note,
        source: "content",
        attention: attentionOf(
          session,
          !session.archived && waitingParents.has(session.id),
          !session.archived && busyParents.has(session.id),
        ),
      }),
    );
    return { items: [...localItems, ...contentItems], localCount: localItems.length };
  }, [open, query, sessions, ftsHits, resultQuery]);

  const safeIdx = items.length > 0 ? Math.min(activeIdx, items.length - 1) : 0;

  useEffect(() => {
    setActiveIdx((prev) => {
      const clamped = items.length > 0 ? Math.min(prev, items.length - 1) : 0;
      return clamped === prev ? prev : clamped;
    });
  }, [items.length]);

  useEffect(() => {
    setQuery("");
    setActiveIdx(0);
  }, [hubId]);

  const finishClose = useCallback(() => {
    onCloseRef.current();
  }, []);

  const pickItem = useCallback(
    (item: QuickItem) => {
      // 选中当前已在查看的会话时不跳过焦点归还，避免焦点掉落至 body。
      switchedRef.current = item.session.id !== currentId;
      selectSession(item.session.id);
      onCloseRef.current();
    },
    [currentId],
  );

  useEffect(() => {
    if (!open) return;
    switchedRef.current = false;
    setQuery("");
    setActiveIdx(0);
    const raf = window.requestAnimationFrame(() =>
      inputRef.current?.focus({ preventScroll: true }),
    );
    const unregEsc = registerEscapeHandler(() => {
      onCloseRef.current();
      return true;
    }, 3);
    return () => {
      window.cancelAnimationFrame(raf);
      unregEsc();
    };
  }, [open]);

  useOverlayVisualViewport(ovlRef, open);
  useFocusTrap(panelRef, open, () => !switchedRef.current);
  useModalBack(finishClose, open);

  useEffect(() => {
    if (!open || !listRef.current) return;
    const el = listRef.current.querySelector<HTMLElement>(`[data-idx="${safeIdx}"]`);
    el?.scrollIntoView?.({ block: "nearest" });
  }, [open, safeIdx]);

  if (!open) return null;

  return createPortal(
    <div
      ref={ovlRef}
      className={styles.ovl}
      onPointerDown={(e) => {
        backdropDownRef.current = e.target === e.currentTarget;
      }}
      onPointerCancel={() => {
        backdropDownRef.current = false;
      }}
      onClick={(e) => {
        const fromBackdrop = backdropDownRef.current;
        backdropDownRef.current = false;
        if (fromBackdrop && e.target === e.currentTarget) finishClose();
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
            role="combobox"
            aria-expanded={true}
            aria-controls={listboxId}
            aria-autocomplete="list"
            aria-activedescendant={items[safeIdx] ? `${listboxId}-opt-${safeIdx}` : undefined}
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
              if (ime.shouldIgnoreKeyDown(e)) {
                if (e.key === "Escape") {
                  e.preventDefault();
                  e.stopPropagation();
                }
                return;
              }
              if (e.key === "ArrowDown") {
                e.preventDefault();
                if (items.length > 0) {
                  setActiveIdx((i) => (Math.min(i, items.length - 1) + 1) % items.length);
                }
              } else if (e.key === "ArrowUp") {
                e.preventDefault();
                if (items.length > 0) {
                  setActiveIdx(
                    (i) => (Math.min(i, items.length - 1) - 1 + items.length) % items.length,
                  );
                }
              } else if (e.key === "Enter") {
                e.preventDefault();
                const target = items[safeIdx];
                if (target) pickItem(target);
              }
            }}
          />
          <span className={styles.hint}>Esc</span>
        </div>
        <div
          id={listboxId}
          ref={listRef}
          className={styles.list}
          role="listbox"
          aria-label="会话列表"
        >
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
                (!session.archived && session.pending_summary
                  ? session.pending_summary
                  : session.cwd
                    ? baseName(session.cwd)
                    : "无项目");
              const showContentDivider = source === "content" && idx === localCount;
              return (
                <div key={session.id}>
                  {showContentDivider ? <div className={styles.sec}>对话内容命中</div> : null}
                  <button
                    id={`${listboxId}-opt-${idx}`}
                    type="button"
                    role="option"
                    tabIndex={-1}
                    aria-selected={selected}
                    data-idx={idx}
                    data-session-id={session.id}
                    className={selected ? `${styles.item} ${styles.itemActive}` : styles.item}
                    onMouseEnter={() => setActiveIdx(idx)}
                    onClick={() => pickItem(item)}
                  >
                    {ATTENTION_TONE[attention] ? (
                      <StatusDot tone={ATTENTION_TONE[attention]} />
                    ) : null}
                    <span className={styles.body}>
                      <span className={styles.title}>
                        <bdi>{safeBidiText(titleOf(session))}</bdi>
                      </span>
                      <span className={styles.sub}>
                        <bdi>{safeBidiText(sub)}</bdi>
                      </span>
                    </span>
                    <span className={styles.meta}>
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

// 轻量 Mod+K 会话快切弹层：按标题/项目目录模糊筛选并融合对话全文检索，共享 CommandPalette 弹层内核。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { CommandPalette } from "../../components/CommandPalette";
import { VendorMark } from "../../components/Icon";
import { StatusDot, type DotTone } from "../../components/controls";
import { baseName, safeBidiText, titleOf } from "../../lib/format";
import { selectSession } from "../../state/actions";
import { sessionGroups, sessionSortTs } from "../../state/sessionIndex";
import { useMesh } from "../../state/store";
import { attentionOf, type SessionAttention } from "../../state/triage";
import type { Session } from "../../state/types";
import { useModalBack } from "../hooks";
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
    error: { label: "出错", cls: styles.tagErr },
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
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const switchedRef = useRef(false);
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
          sessionSortTs(b.session) - sessionSortTs(a.session),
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

  useEffect(() => {
    setQuery("");
  }, [hubId]);

  useEffect(() => {
    if (!open) return;
    switchedRef.current = false;
    setQuery("");
  }, [open]);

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

  useModalBack(finishClose, open);

  return (
    <CommandPalette
      open={open}
      query={query}
      onQueryChange={setQuery}
      onClose={finishClose}
      dialogLabel="快速切换会话"
      inputLabel="搜索会话"
      inputPlaceholder="搜索会话或内容…"
      listboxLabel="会话列表"
      items={items}
      getItemKey={(item) => item.session.id}
      getItemDataAttrs={(item) => ({ "data-session-id": item.session.id })}
      getDivider={(item, idx) =>
        item.source === "content" && idx === localCount ? "对话内容命中" : null
      }
      onPick={pickItem}
      emptyText={ftsLoading ? "正在检索对话内容…" : "没有匹配的会话"}
      footerHint={ftsLoading ? "正在检索对话内容…" : null}
      resetSignal={hubId}
      shouldRestoreFocus={() => !switchedRef.current}
      renderItem={(item) => {
        const { session, attention, note } = item;
        const tag = ATTENTION_TAG[attention];
        const sub =
          note ??
          (!session.archived && session.pending_summary
            ? session.pending_summary
            : session.cwd
              ? baseName(session.cwd)
              : "无项目");
        return (
          <>
            <span className={styles.status}>
              {ATTENTION_TONE[attention] ? <StatusDot tone={ATTENTION_TONE[attention]} /> : null}
            </span>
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
          </>
        );
      }}
    />
  );
}

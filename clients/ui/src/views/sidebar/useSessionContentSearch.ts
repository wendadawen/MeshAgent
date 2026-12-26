// 跨会话 SQLite FTS5 内容全文检索 Hook 与统一命中归并（含子会话折叠至主会话，防陈旧结果串读）。

import { useEffect, useRef, useState } from "react";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { reportError } from "../../state/errors";
import { titleOf, VENDOR_NAME } from "../../lib/format";
import { sessionById } from "../../state/sessionIndex";
import { searchSessionsFullText } from "../../state/sessionOps";
import { useMesh } from "../../state/store";
import type { Session, SessionSearchHit } from "../../state/types";

const DEBOUNCE_MS = 180;
const MIN_QUERY_LEN = 2;
const EMPTY_HITS: SessionSearchHit[] = [];

function matchesQuery(s: Session, q: string): boolean {
  return `${titleOf(s)} ${s.cwd ?? ""} ${VENDOR_NAME[s.provider]}`.toLowerCase().includes(q);
}

/** 搜索同时检索主会话及其协作记录（含旧归档），结果统一收敛到原主会话。 */
export function searchMainSessions(
  sessions: Session[],
  q: string,
): { session: Session; note?: string }[] {
  const topIds = new Set(sessions.filter((s) => !s.parent_id).map((s) => s.id));
  const kidHitsByParent = new Map<string, Session[]>();
  for (const s of sessions) {
    if (!s.parent_id || !topIds.has(s.parent_id) || !matchesQuery(s, q)) continue;
    const list = kidHitsByParent.get(s.parent_id) ?? [];
    list.push(s);
    kidHitsByParent.set(s.parent_id, list);
  }
  const hits: { session: Session; note?: string }[] = [];
  for (const s of sessions) {
    if (s.parent_id) continue;
    const kidHits = kidHitsByParent.get(s.id);
    if (!matchesQuery(s, q) && !kidHits?.length) continue;
    let note: string | undefined;
    if (kidHits?.length) {
      const prefix = s.archived ? "已归档 · 含协作" : "含协作";
      note =
        kidHits.length === 1
          ? `${prefix}：${titleOf(kidHits[0])}`
          : `${prefix}：${titleOf(kidHits[0])} 等 ${kidHits.length} 项`;
    } else if (s.archived) {
      note = "已归档";
    }
    hits.push({ session: s, note });
  }
  return hits;
}

interface MergedContentHit {
  session: Session;
  note: string;
}

/** 将 FTS 命中归并到顶层主会话（子会话命中自动归属其父会话，保留协作标题与摘录，去重已有命中）。 */
export function mergeContentSearchHits(
  sessions: readonly Session[],
  ftsHits: readonly SessionSearchHit[],
  existingIds: ReadonlySet<string>,
): MergedContentHit[] {
  if (ftsHits.length === 0) return [];
  const seen = new Set(existingIds);
  const out: MergedContentHit[] = [];
  for (const hit of ftsHits) {
    const matched = sessionById(sessions, hit.session_id);
    if (!matched) continue;
    if (matched.parent_id) {
      const parent = sessionById(sessions, matched.parent_id);
      if (!parent || parent.parent_id || seen.has(parent.id)) continue;
      seen.add(parent.id);
      const prefix = parent.archived ? "已归档 · " : "";
      const snippet = hit.snippet || "对话内容命中";
      out.push({ session: parent, note: `${prefix}协作「${titleOf(matched)}」：${snippet}` });
      continue;
    }
    if (seen.has(matched.id)) continue;
    seen.add(matched.id);
    const prefix = matched.archived ? "已归档 · " : "";
    out.push({ session: matched, note: `${prefix}${hit.snippet || "对话内容命中"}` });
  }
  return out;
}

export function useSessionContentSearch(
  query: string,
  enabled: boolean,
  includeArchived = true,
  limit = 16,
): { hits: SessionSearchHit[]; loading: boolean; resultQuery: string } {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const trimmed = query.trim();
  const [state, setState] = useState<{
    hits: SessionSearchHit[];
    resultQuery: string;
    loading: boolean;
  }>({ hits: EMPTY_HITS, resultQuery: "", loading: false });
  const seqRef = useRef(0);

  useEffect(() => {
    const seq = (seqRef.current += 1);
    if (!enabled || !connected || trimmed.length < MIN_QUERY_LEN) {
      setState({ hits: EMPTY_HITS, resultQuery: "", loading: false });
      return () => {
        seqRef.current += 1;
      };
    }

    const expectedHub = hubId;
    const epoch = currentHubEpoch();
    // 查询词变化立即清空过期结果并置 loading，避免防抖窗口内 Enter 误跳旧结果。
    setState({ hits: EMPTY_HITS, resultQuery: "", loading: true });
    const timer = window.setTimeout(() => {
      void searchSessionsFullText(trimmed, includeArchived, limit)
        .then((result) => {
          if (
            seqRef.current !== seq ||
            !isHubEpoch(epoch) ||
            useMesh.getState().hubId !== expectedHub
          ) {
            return;
          }
          setState({ hits: result, resultQuery: trimmed, loading: false });
        })
        .catch((err) => {
          if (
            seqRef.current !== seq ||
            !isHubEpoch(epoch) ||
            useMesh.getState().hubId !== expectedHub
          ) {
            return;
          }
          // 仅静默连接类错误；存储或权限异常如实提示，不伪装成无结果（V50-705）。
          reportError(err);
          setState({ hits: EMPTY_HITS, resultQuery: trimmed, loading: false });
        });
    }, DEBOUNCE_MS);

    return () => {
      seqRef.current += 1;
      window.clearTimeout(timer);
    };
  }, [trimmed, enabled, includeArchived, limit, hubId, connected]);

  const fresh = enabled && trimmed.length >= MIN_QUERY_LEN && state.resultQuery === trimmed;
  return {
    hits: fresh ? state.hits : EMPTY_HITS,
    loading: enabled && connected && trimmed.length >= MIN_QUERY_LEN && state.loading,
    resultQuery: fresh ? state.resultQuery : "",
  };
}

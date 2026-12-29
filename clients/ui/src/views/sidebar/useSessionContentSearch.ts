// 跨会话 SQLite FTS5 内容全文检索 Hook 与统一命中归并（含子会话折叠至主会话，防陈旧结果串读）。

import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { reportError } from "../../state/errors";
import { titleOf, VENDOR_NAME } from "../../lib/format";
import { currentHubEpoch, isHubEpoch, subscribeHubEpoch } from "../../state/rpc";
import { sessionById } from "../../state/sessionIndex";
import { searchSessionsFullText } from "../../state/sessionOps";
import { useMesh } from "../../state/store";
import type { Session, SessionSearchHit } from "../../state/types";

const DEBOUNCE_MS = 180;
const MIN_QUERY_LEN = 2;
// 与后端 crates/server/src/storage/sqlite/search_tokens.rs::is_cjk / is_emoji 及 ß/ẞ 折叠严格对齐，
// 剔除 532 个非字母数字部首/带圈符号并保留 ー/ｰ/ﾞ/ﾟ/・。
const CJK_CHAR_RE =
  /[\u3040-\u3098\u309b-\u30ff\u31f0-\u31ff\u3400-\u4dbf\u4e00-\u9fff\uac00-\ud7af\uf900-\ufaff\uff65-\uff9f\u{20000}-\u{2a6df}\u{2a700}-\u{2ee5f}\u{2f800}-\u{2fa1f}\u{30000}-\u{323af}]/u;
const EMOJI_CHAR_RE = /[\u2600-\u27bf\u{1f000}-\u{1faff}]/u;
const GERMAN_SHARP_S_RE = /[\u00df\u1e9e]/;
const ZERO_WIDTH_AND_FORMAT_RE =
  /[\u00ad\u061c\u180e\u200b-\u200f\u202a-\u202e\u2060-\u206f\ufeff]/g;
// 仅剥离通用/拉丁/符号/日文组合音标（对齐 is_combining_diacritic），保留天城文、泰文等合法元音与声调组合符。
const COMBINING_DIACRITIC_RE =
  /[\u0300-\u036f\u1ab0-\u1aff\u1dc0-\u1dff\u20d0-\u20ff\u3099\u309a\ufe20-\ufe2f]/g;
const VARIATION_SELECTOR_RE = /[\ufe00-\ufe0f\u{e0100}-\u{e01ef}]/gu;
const EMPTY_HITS: SessionSearchHit[] = [];

/** 判断查询词是否允许触发后端全文检索（NFC 归一化并剔除零宽/格式符、通用组合音标与变体选择符/IVS 后，常规 ≥2 码点或含单个后端可索引 CJK/Emoji/ß/ẞ）。 */
export function isSearchableContentQuery(raw: string): boolean {
  const normalized = raw
    .normalize("NFC")
    .replace(ZERO_WIDTH_AND_FORMAT_RE, "")
    .replace(COMBINING_DIACRITIC_RE, "")
    .replace(VARIATION_SELECTOR_RE, "")
    .trim();
  return (
    Array.from(normalized).length >= MIN_QUERY_LEN ||
    CJK_CHAR_RE.test(normalized) ||
    EMOJI_CHAR_RE.test(normalized) ||
    GERMAN_SHARP_S_RE.test(normalized)
  );
}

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
): {
  hits: SessionSearchHit[];
  loading: boolean;
  resultQuery: string;
  settledQuery: string;
  truncated: boolean;
} {
  const hubId = useMesh((s) => s.hubId);
  const hubEpoch = useSyncExternalStore(subscribeHubEpoch, currentHubEpoch, currentHubEpoch);
  const connected = useMesh((s) => s.connection.state === "connected");
  const trimmed = query.trim();
  const canSearch = enabled && connected && isSearchableContentQuery(trimmed);
  const [state, setState] = useState<{
    hits: SessionSearchHit[];
    settledQuery: string;
    hubId: string | null;
    hubEpoch: number;
    includeArchived: boolean;
    limit: number;
  }>({ hits: EMPTY_HITS, settledQuery: "", hubId, hubEpoch, includeArchived, limit });
  const seqRef = useRef(0);

  useEffect(() => {
    const seq = (seqRef.current += 1);
    if (!canSearch) {
      setState({ hits: EMPTY_HITS, settledQuery: "", hubId, hubEpoch, includeArchived, limit });
      return () => {
        seqRef.current += 1;
      };
    }

    const expectedHub = hubId;
    const epoch = hubEpoch;
    // 查询词/参数/hubEpoch 变化时不提前伪造 settledQuery，首帧即呈现检索中并在 seqRolledBack 后自动重发。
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
          setState({
            hits: result,
            settledQuery: trimmed,
            hubId: expectedHub,
            hubEpoch: epoch,
            includeArchived,
            limit,
          });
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
          setState({
            hits: EMPTY_HITS,
            settledQuery: trimmed,
            hubId: expectedHub,
            hubEpoch: epoch,
            includeArchived,
            limit,
          });
        });
    }, DEBOUNCE_MS);

    return () => {
      seqRef.current += 1;
      window.clearTimeout(timer);
    };
  }, [trimmed, canSearch, includeArchived, limit, hubId, hubEpoch]);

  const settled =
    canSearch &&
    state.hubId === hubId &&
    state.hubEpoch === hubEpoch &&
    state.includeArchived === includeArchived &&
    state.limit === limit &&
    state.settledQuery === trimmed;
  return {
    hits: settled ? state.hits : EMPTY_HITS,
    loading: canSearch && !settled,
    resultQuery: settled ? state.settledQuery : "",
    settledQuery: settled ? state.settledQuery : "",
    truncated: settled && state.hits.length >= limit,
  };
}

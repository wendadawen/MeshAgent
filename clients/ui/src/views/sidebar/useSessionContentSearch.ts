// 跨会话 SQLite FTS5 内容全文检索 Hook（带 180ms 防抖与竞态屏蔽，供侧栏搜索与 Cmd+K 共用）。

import { useEffect, useRef, useState } from "react";
import { searchSessionsFullText } from "../../state/sessionOps";
import { useMesh } from "../../state/store";
import type { SessionSearchHit } from "../../state/types";

const DEBOUNCE_MS = 180;
const MIN_QUERY_LEN = 2;

export function useSessionContentSearch(
  query: string,
  enabled: boolean,
  includeArchived = true,
  limit = 16,
): { hits: SessionSearchHit[]; loading: boolean } {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const [hits, setHits] = useState<SessionSearchHit[]>([]);
  const [loading, setLoading] = useState(false);
  const seqRef = useRef(0);

  useEffect(() => {
    const trimmed = query.trim();
    const seq = (seqRef.current += 1);
    if (!enabled || !connected || trimmed.length < MIN_QUERY_LEN) {
      setHits([]);
      setLoading(false);
      return;
    }

    const expectedHub = hubId;
    setLoading(true);
    const timer = window.setTimeout(() => {
      void searchSessionsFullText(trimmed, includeArchived, limit)
        .then((result) => {
          if (seqRef.current !== seq || useMesh.getState().hubId !== expectedHub) return;
          setHits(result);
        })
        .catch(() => {
          if (seqRef.current !== seq || useMesh.getState().hubId !== expectedHub) return;
          setHits([]);
        })
        .finally(() => {
          if (seqRef.current === seq) setLoading(false);
        });
    }, DEBOUNCE_MS);

    return () => {
      window.clearTimeout(timer);
    };
  }, [query, enabled, includeArchived, limit, hubId, connected]);

  return { hits, loading };
}

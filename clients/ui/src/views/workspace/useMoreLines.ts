// 大文件续读：首段之外的行按需一段段接上，界面只管说「还要」。

import { useCallback, useMemo, useRef, useState } from "react";
import type { FileContent } from "../../state/types";
import { readWorkspaceLines } from "../../state/workspace";
import { useHubSlotGuard } from "../hooks";

interface Tail {
  file: FileContent;
  lines: string[];
  done: boolean;
  failed: boolean;
}

export function useMoreLines(sessionId: string, file: FileContent, head: readonly string[]) {
  const [stored, setTail] = useState<Tail>({ file, lines: [], done: false, failed: false });
  let tail = stored;
  if (stored.file !== file) {
    // 重读后开头没变就保留已续读的部分，末行可能刚写到一半，重新读它。
    const same = stored.file.path === file.path && stored.file.content === file.content;
    tail = { file, lines: same ? stored.lines.slice(0, -1) : [], done: false, failed: false };
    setTail(tail);
  }
  const guard = useHubSlotGuard<"more">();
  const loadingRef = useRef<Tail | null>(null);
  const hasMore = file.truncated && !file.binary && !tail.done;

  // 首段的最后一行多半被截断，续读从这一行重新开始。
  const lines = useMemo(
    () => (tail.lines.length > 0 ? [...head.slice(0, -1), ...tail.lines] : head),
    [head, tail.lines],
  );

  const more = useCallback(() => {
    if (!hasMore || tail.failed || loadingRef.current === tail) return;
    loadingRef.current = tail;
    const alive = guard.begin("more");
    const cut = tail.lines.length === 0 ? (head.at(-1) ?? "") : null;
    const start = head.length + Math.max(0, tail.lines.length - 1) + (cut === null ? 1 : 0);
    void readWorkspaceLines(sessionId, { path: file.path }, start)
      .then((page) => {
        if (!alive()) return;
        const [first = "", ...rest] = page.lines;
        // 单行就超过一段上限时 Hub 只回开头并以「…」收尾，已读得更长就留着已读的，同样标明没读完。
        const clipped =
          cut !== null && cut !== first && cut.length >= first.length && first.endsWith("…");
        if (cut !== null && !(clipped ? cut.startsWith(first.slice(0, -1)) : first.startsWith(cut)))
          throw new Error();
        const fresh = clipped ? [`${cut}…`, ...rest] : page.lines;
        setTail({
          ...tail,
          lines: [...tail.lines, ...fresh],
          done: page.lines.length === 0 || start + page.lines.length > page.total,
        });
      })
      .catch(() => {
        if (alive()) setTail({ ...tail, failed: true });
      });
  }, [hasMore, tail, guard, head, sessionId, file.path]);

  return { lines, hasMore, failed: tail.failed, more };
}

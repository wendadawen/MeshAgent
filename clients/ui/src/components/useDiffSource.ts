// 差异里补丁没带的行：滚到哪读到哪，读不到或对不上就退回只看补丁。

import { useCallback, useMemo, useRef, useState } from "react";
import { useMountedRef } from "./asyncHooks";
import {
  needsSource,
  sourceMatches,
  type ReadSource,
  type SourcePage,
  type SourceText,
} from "./diffContext";
import type { DiffFileBlock, ParsedDiffLine } from "./diffParser";

/** 按固定边界取段，来回滚动时落在同一段上。 */
const PAGE_STEP = 500;
const EMPTY: SourceText = new Map();

interface State {
  block: DiffFileBlock | null;
  total: number | null;
  size: number | null;
  text: SourceText;
  failed: boolean;
}

export function useDiffSource(
  block: DiffFileBlock | null,
  read: ReadSource | undefined,
  truncated: boolean,
) {
  const fresh: State = { block, total: null, size: null, text: EMPTY, failed: false };
  const [stored, setState] = useState<State>(fresh);
  const state = stored.block === block ? stored : fresh;
  const wanted = useMemo(
    () => Boolean(block && read && needsSource(block, truncated)),
    [block, read, truncated],
  );
  const filling = wanted && !state.failed;
  const mountedRef = useMountedRef();
  const readRef = useRef(read);
  readRef.current = read;
  const askedRef = useRef<{ block: DiffFileBlock | null; starts: Set<number> }>({
    block: null,
    starts: new Set(),
  });

  const load = useCallback(
    (start: number) => {
      if (askedRef.current.block !== block) askedRef.current = { block, starts: new Set() };
      const { starts } = askedRef.current;
      const source = readRef.current;
      if (!block || !source || starts.has(start)) return;
      starts.add(start);
      const settle = (page: SourcePage | null) => {
        if (!mountedRef.current) return;
        setState((prev) => {
          const base: State = prev.block === block ? prev : { ...fresh, block };
          if (!page || !sourceMatches(block, page)) return { ...base, failed: true };
          const text = new Map(base.text);
          page.lines.forEach((line, i) => text.set(page.start + i, line));
          const { total = null, size = null } = base;
          return {
            block,
            total: total ?? page.total,
            size: size ?? page.size,
            text,
            failed: base.failed,
          };
        });
      };
      void source(start).then(settle, () => settle(null));
    },
    [block, mountedRef],
  );

  /** 报告当前露出的行，缺正文的才去读。 */
  const showLines = useCallback(
    (lines: Iterable<ParsedDiffLine | null>) => {
      if (!filling) return;
      let missing = 0;
      let last = 1;
      for (const line of lines) {
        last = line?.newLine ?? last;
        if (!line?.fill || !line.newLine || state.text.has(line.newLine)) continue;
        missing = line.newLine;
        break;
      }
      if (!missing && state.total !== null) return;
      const at = missing || last;
      const page = Math.floor((at - 1) / PAGE_STEP) * PAGE_STEP + 1;
      // 行很长时一段装不下整页，接着从缺的那行读。
      const known = askedRef.current.block === block && state.text.has(page);
      load(known && missing ? missing : page);
    },
    [filling, state.text, state.total, load, block],
  );

  return { filling, total: state.total, size: state.size, text: state.text, showLines };
}

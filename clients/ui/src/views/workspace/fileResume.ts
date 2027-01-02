// 离开会话时记下正在看的文件、视图和滚动位置，回来时原样恢复（内存 LRU，不落盘）。

import { useEffect, type RefObject } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { toHistoryItem, type PreviewEntry, type PreviewHistoryItem } from "./fileReviewHelpers";

export type FileViewMode = "preview" | "source" | "diff";

export interface FileView {
  mode: FileViewMode;
  top: number;
}

interface FileResume {
  entry: PreviewHistoryItem;
  history: PreviewHistoryItem[];
  view: FileView | null;
}

const MAX_SCOPES = 20;
const saved = new Map<string, FileResume>();

export function saveFileResume(
  scopeKey: string,
  entry: PreviewEntry | null,
  history: PreviewHistoryItem[],
  view: FileView | null,
) {
  if (!entry) return;
  saved.delete(scopeKey);
  // 跳转行只在打开那一刻有效，恢复时以滚动位置为准。
  const resting = { ...entry, line: undefined, endLine: undefined, jumpTick: undefined };
  saved.set(scopeKey, { entry: toHistoryItem(resting), history, view });
  const oldest = saved.keys().next().value;
  if (saved.size > MAX_SCOPES && oldest !== undefined) saved.delete(oldest);
}

export function takeFileResume(scopeKey: string, path: string | null): FileResume | null {
  const hit = saved.get(scopeKey);
  return hit && hit.entry.file.path === path ? hit : null;
}

/** 内容可能分几次长高（图片、公式、差异回包），够高时才落到原位；用户一碰就不再干预。 */
export function useResumeScroll(rootRef: RefObject<HTMLElement | null>, top: number | undefined) {
  useEffect(() => {
    const root = rootRef.current;
    if (!root || !top) return;
    let offResize = () => undefined as void;
    const observer = new MutationObserver(() => attach());
    const stop = () => {
      observer.disconnect();
      offResize();
      for (const name of ["wheel", "pointerdown", "keydown"]) root.removeEventListener(name, stop);
    };
    const attach = () => {
      const scroller = root.querySelector<HTMLElement>("[data-view-scroll]");
      if (!scroller?.firstElementChild) return;
      observer.disconnect();
      const apply = () => {
        scroller.scrollTop = top;
        if (Math.abs(scroller.scrollTop - top) < 1) stop();
      };
      offResize = observeElementResize(scroller.firstElementChild, apply);
      apply();
    };
    for (const name of ["wheel", "pointerdown", "keydown"])
      root.addEventListener(name, stop, { passive: true });
    observer.observe(root, { childList: true, subtree: true });
    attach();
    return stop;
  }, [rootRef, top]);
}

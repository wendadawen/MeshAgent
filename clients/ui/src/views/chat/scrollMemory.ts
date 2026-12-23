// 会话阅读滚动位置 32 条内存 LRU：仅记忆非贴底会话的阅读位置，切回时原位恢复；贴底会话始终跟底。

import { entryNodes, escAttr } from "./chatWindow";

export interface SavedScrollPosition {
  top: number;
  anchorKey: string | null;
  /** 锚点节点顶边相对滚动容器顶边的偏移量，用于虚拟高度回流后精确定位。 */
  anchorOffset: number;
}

const MAX_SCROLL_MEMORY = 32;
const scrollPositions = new Map<string, SavedScrollPosition>();

export function rememberScrollPosition(key: string, pos: SavedScrollPosition) {
  if (!key) return;
  scrollPositions.delete(key);
  scrollPositions.set(key, {
    top: Math.max(0, Math.round(pos.top)),
    anchorKey: pos.anchorKey,
    anchorOffset: Math.round(pos.anchorOffset),
  });
  while (scrollPositions.size > MAX_SCROLL_MEMORY) {
    const oldest = scrollPositions.keys().next().value;
    if (oldest === undefined) break;
    scrollPositions.delete(oldest);
  }
}

export function readScrollPosition(key: string | undefined): SavedScrollPosition | null {
  if (!key) return null;
  const hit = scrollPositions.get(key);
  if (!hit) return null;
  // 命中时刷新 LRU 顺序。
  scrollPositions.delete(key);
  scrollPositions.set(key, hit);
  return hit;
}

export function forgetScrollPosition(key: string | undefined) {
  if (!key) return;
  scrollPositions.delete(key);
}

export function clearScrollMemory() {
  scrollPositions.clear();
}

/** 采集当前可见首条消息的锚点快照，供切换会话时持久化阅读位置。 */
export function captureSavedScrollPosition(
  box: HTMLDivElement,
  area: HTMLDivElement | null,
): SavedScrollPosition {
  let anchorKey: string | null = null;
  let anchorOffset = 0;
  if (area) {
    const boxRect = box.getBoundingClientRect();
    const boxTop = boxRect.top;
    const boxBottom = boxRect.height > 0 ? boxRect.bottom : boxTop + box.clientHeight;
    for (const node of entryNodes(area)) {
      const rect = node.getBoundingClientRect();
      if (rect.bottom > boxTop + 1 && node.dataset.entryKey) {
        if (boxBottom > boxTop && rect.top >= boxBottom) break;
        anchorKey = node.dataset.entryKey;
        anchorOffset = rect.top - boxTop;
        break;
      }
    }
  }
  return { top: box.scrollTop, anchorKey, anchorOffset };
}

/** 根据已记忆快照计算恢复目标 scrollTop（优先按锚点对齐，缺锚点时回落到像素坐标）。 */
export function computeRestoredScrollTop(
  box: HTMLDivElement,
  area: HTMLDivElement,
  saved: SavedScrollPosition,
): number {
  const maxTop = Math.max(0, box.scrollHeight - box.clientHeight);
  if (saved.anchorKey) {
    const anchorNode = area.querySelector<HTMLElement>(
      `[data-entry-key="${escAttr(saved.anchorKey)}"]`,
    );
    if (anchorNode) {
      const curOffset = anchorNode.getBoundingClientRect().top - box.getBoundingClientRect().top;
      return Math.max(0, Math.min(maxTop, box.scrollTop + (curOffset - saved.anchorOffset)));
    }
  }
  return Math.max(0, Math.min(maxTop, saved.top));
}

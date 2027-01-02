// 对话虚拟窗口：条目估高、按像素取挂载区间、按消息记录与找回阅读位置。

import { escapeCssIdent } from "../../lib/utils";
import type { Entry } from "../../state/types";

/** 条目不超过这个数就全部挂载。 */
export const MOUNT_ALL = 24;

export interface ChatWindowRange {
  start: number;
  end: number;
  topPx: number;
  bottomPx: number;
}

/** 从未挂载过的条目先按类型估高。 */
const estimateEntryHeight = (entry: Entry): number =>
  entry.kind === "turn" ? 320 : entry.kind === "user" ? 76 : 56;

export const entryHeight = (entry: Entry, heights: ReadonlyMap<string, number>): number =>
  heights.get(entry.key) ?? estimateEntryHeight(entry);

/** 取与 [top, bottom] 像素区间相交的条目；区间落在列表之外时取最近的一端。 */
export function pickRange(
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  top: number,
  bottom: number,
): { start: number; end: number } {
  const last = entries.length - 1;
  let start = last;
  let end = last;
  let y = 0;
  for (let i = 0; i <= last; i += 1) {
    const next = y + entryHeight(entries[i]!, heights);
    if (start === last && next > top) start = i;
    if (next >= bottom) {
      end = i;
      break;
    }
    y = next;
  }
  return { start: Math.min(start, end), end };
}

export const sumHeights = (
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  from: number,
  to: number,
): number => {
  let sum = 0;
  for (let i = from; i < to; i += 1) sum += entryHeight(entries[i]!, heights);
  return sum;
};

export const entryNodes = (flow: HTMLElement | null) =>
  Array.from(flow?.children ?? []).filter(
    (c): c is HTMLElement => c instanceof HTMLElement && Boolean(c.dataset.entryKey),
  );

export const findEntryNode = (flow: HTMLElement | null, key: string): HTMLElement | null =>
  flow?.querySelector<HTMLElement>(`[data-entry-key="${escapeCssIdent(key)}"]`) ?? null;

/** 阅读位置：可视区最上面的消息（长回答再细到其中一段），以及它相对可视区顶边的高度。 */
export interface ReadingPosition {
  key: string;
  top: number;
  bottom: number;
  part: { id: string; top: number } | null;
}

/** 当前读到哪里；block 是长回答里可视区最上面的那一块。 */
export function capturePosition(
  box: HTMLElement,
  flow: HTMLElement | null,
): { at: ReadingPosition; node: HTMLElement; block: HTMLElement | null } | null {
  const view = box.getBoundingClientRect();
  const visible = (el: Element): el is HTMLElement => {
    const r = el.getBoundingClientRect();
    return el instanceof HTMLElement && r.bottom > view.top + 1 && r.top < view.bottom;
  };
  const node = entryNodes(flow).find(visible);
  if (!node) return null;
  const rect = node.getBoundingClientRect();
  const blocks =
    rect.top < view.top ? (node.querySelector("[data-turn-card]")?.children ?? []) : [];
  const block = Array.from(blocks).find(visible) ?? null;
  const partId = block?.dataset.partId;
  return {
    node,
    block,
    at: {
      key: node.dataset.entryKey!,
      top: rect.top - view.top,
      bottom: rect.bottom - view.top,
      part:
        block && partId ? { id: partId, top: block.getBoundingClientRect().top - view.top } : null,
    },
  };
}

const keySeq = (key: string) => Number(/^[a-z]+(\d+)$/.exec(key)?.[1] ?? NaN);

/**
 * 找回消息所在的条目。回合被分页截断时 key 取首个已加载事件，补全后序号会变小，
 * 因此 key 变了就按序号归入包含它的条目；比已加载的都早则取最早一条。
 */
export function locateEntry(entries: readonly Entry[], key: string): number {
  const exact = entries.findIndex((e) => e.key === key);
  const seq = keySeq(key);
  if (exact >= 0 || Number.isNaN(seq) || entries.length === 0) return exact;
  return Math.max(
    0,
    entries.findLastIndex((e) => keySeq(e.key) <= seq),
  );
}

/**
 * 把记录的消息放回原来的屏幕高度，条目没有挂载时返回 false。
 * 上方补进了内容时用底边对齐，其余情况用段落或消息的顶边对齐。
 */
export function applyPosition(
  box: HTMLElement,
  flow: HTMLElement | null,
  key: string,
  at: ReadingPosition,
  edge: "top" | "bottom",
): boolean {
  const node = findEntryNode(flow, key);
  if (!node) return false;
  const viewTop = box.getBoundingClientRect().top;
  const part =
    edge === "top" && at.part
      ? node.querySelector<HTMLElement>(`[data-part-id="${escapeCssIdent(at.part.id)}"]`)
      : null;
  const now = (part ?? node).getBoundingClientRect()[edge] - viewTop;
  box.scrollTop += now - (part && at.part ? at.part.top : at[edge]);
  return true;
}

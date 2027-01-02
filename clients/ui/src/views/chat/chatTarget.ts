// 搜索命中与通知目标的定位：找到节点，算出它该停在可视区的哪个高度。

import type { NotifyKind } from "../../bridge/interface";
import { escapeCssIdent } from "../../lib/utils";
import type { Entry } from "../../state/types";
import { findEntryNode } from "./chatWindow";

const TOP_GAP = 24;
const BOTTOM_GAP = 32;

export interface ScrollNotificationTarget {
  id: number;
  kind: NotifyKind;
  turnId?: string;
  requestId?: string;
}

/** 通知目标所在条目；历史里没有时返回 -1。 */
export function findNotificationEntry(
  entries: readonly Entry[],
  target: ScrollNotificationTarget,
): number {
  return entries.findIndex(
    (e) =>
      e.kind === "turn" &&
      (target.turnId
        ? e.turnId === target.turnId
        : Boolean(target.requestId) &&
          e.parts.some(
            (p) => (p.kind === "approval" || p.kind === "question") && p.id === target.requestId,
          )),
  );
}

function findNotificationNode(
  flow: HTMLElement,
  target: ScrollNotificationTarget,
): HTMLElement | null {
  const q = (sel: string, root: ParentNode = flow) => root.querySelector<HTMLElement>(sel);
  if (target.kind === "approval" || target.kind === "question") {
    const exact = target.requestId
      ? q(`[data-request-id="${escapeCssIdent(target.requestId)}"][data-needs-input]`)
      : null;
    return exact ?? q("[data-needs-input]") ?? q("[data-reply-start]");
  }
  const turn = target.turnId ? q(`[data-turn-id="${escapeCssIdent(target.turnId)}"]`) : null;
  if (target.kind === "failed") {
    if (turn) return q("[data-turn-error]", turn) ?? turn;
    return Array.from(flow.querySelectorAll<HTMLElement>("[data-turn-error]")).at(-1) ?? null;
  }
  return turn ? (q("[data-turn-reply-start]", turn) ?? turn) : q("[data-reply-start]");
}

/** 待办停在中上部，失败停在底部，回复从开头读起；都保证卡片底边不被裁切。 */
export function scrollToNotification(
  box: HTMLElement,
  flow: HTMLElement,
  target: ScrollNotificationTarget,
): boolean {
  const node = findNotificationNode(flow, target);
  if (!node) return false;
  const view = box.getBoundingClientRect();
  const rect = node.getBoundingClientRect();
  const lowest = view.height - BOTTOM_GAP - rect.height;
  const want =
    target.kind === "approval" || target.kind === "question"
      ? Math.min(view.height * 0.35, lowest)
      : target.kind === "failed"
        ? lowest
        : TOP_GAP;
  box.scrollTop += rect.top - view.top - Math.max(TOP_GAP, want);
  return true;
}

/** 长回答里用首个包含搜索词的文字定位，而不是整条消息。 */
function findHitRect(node: HTMLElement, query: string): DOMRect | null {
  const token = query.trim().toLowerCase().split(/\s+/)[0];
  if (!token) return null;
  const walker = document.createTreeWalker(node, NodeFilter.SHOW_TEXT);
  while (walker.nextNode()) {
    const text = walker.currentNode.nodeValue ?? "";
    const at = text.toLowerCase().indexOf(token);
    if (at < 0) continue;
    const range = document.createRange();
    range.setStart(walker.currentNode, at);
    range.setEnd(walker.currentNode, Math.min(text.length, at + token.length));
    const rect = range.getBoundingClientRect();
    if (rect.height > 0) return rect;
  }
  return null;
}

/** 把搜索命中放到可视区中间。 */
export function scrollToMatch(
  box: HTMLElement,
  flow: HTMLElement,
  entryKey: string,
  query: string,
): boolean {
  const entry = findEntryNode(flow, entryKey);
  if (!entry) return false;
  const node = entry.querySelector<HTMLElement>("[data-search-part-hit]") ?? entry;
  const view = box.getBoundingClientRect();
  const rect = findHitRect(node, query) ?? node.getBoundingClientRect();
  const want = Math.max(TOP_GAP, (view.height - rect.height) / 2);
  box.scrollTop += rect.top - view.top - want;
  return true;
}

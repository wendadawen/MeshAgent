import type { NotifyKind } from "../../bridge/interface";

// 视口锚点采集、同条目子块回补与超长搜索命中行定位纯工具（零反向依赖）。

const MAX_SUB_DEPTH = 6;
export const ANCHOR_TOP_GAP = 24;
export const ANCHOR_BOTTOM_GAP = 32;

const escAttr = (v: string) =>
  typeof CSS !== "undefined" && typeof CSS.escape === "function"
    ? CSS.escape(v)
    : v.replace(/\\/g, "\\\\").replace(/"/g, '\\"');

export const entryNodes = (flowEl: HTMLDivElement) =>
  Array.from(flowEl.children).filter(
    (c): c is HTMLElement => c instanceof HTMLElement && Boolean(c.dataset.entryKey),
  );

/** 按 data-entry-key 在消息流中精确查找已挂载条目节点，避免各模块重复拼接选择器。 */
export function findEntryNode(flowEl: HTMLDivElement | null, key: string): HTMLElement | null {
  if (!flowEl || !key) return null;
  return flowEl.querySelector<HTMLElement>(`[data-entry-key="${escAttr(key)}"]`);
}

interface SubAnchor {
  /** 优先使用稳定的语义部件 ID（data-part-id），上方执行过程自动折叠重组 DOM 时依然精准回补不跳屏。 */
  partId?: string;
  path: number[];
  tag: string;
  docTop: number;
}

export interface ViewportAnchor {
  key: string;
  /** 锚点节点在滚动内容坐标系中的顶边位置：(node.top - box.top) + box.scrollTop。 */
  docTop: number;
  /** 当条目顶边高于视口顶线时记录视口顶部可见子块，补偿同条目内 Mermaid/折叠等异步高度突变。 */
  sub?: SubAnchor | null;
}

function captureSubAnchor(entryEl: HTMLElement, boxTop: number, baseTop: number): SubAnchor | null {
  let path: number[] = [];
  let partId: string | undefined;
  let cur: HTMLElement = entryEl;
  for (let depth = 0; depth < MAX_SUB_DEPTH; depth += 1) {
    const children = cur.children;
    if (children.length === 0) break;
    let pickedIdx = -1;
    let pickedEl: HTMLElement | null = null;
    for (let i = 0; i < children.length; i += 1) {
      const child = children[i];
      if (!(child instanceof HTMLElement)) continue;
      const r = child.getBoundingClientRect();
      if (r.height <= 0 || r.bottom <= boxTop + 1) continue;
      pickedIdx = i;
      pickedEl = child;
      break;
    }
    if (!pickedEl || pickedIdx < 0) break;
    if (pickedEl.dataset.partId) {
      partId = pickedEl.dataset.partId;
      path = [];
    } else {
      path.push(pickedIdx);
    }
    cur = pickedEl;
    const r = cur.getBoundingClientRect();
    // 命中刚好跨越视口顶边的叶子块或其顶边已落在视口内时停止下钻。
    if (r.top >= boxTop - 2 || cur.children.length === 0) break;
  }
  if (!partId && path.length === 0) return null;
  const r = cur.getBoundingClientRect();
  if (r.height <= 0) return null;
  return partId
    ? { partId, path, tag: cur.tagName, docTop: r.top + baseTop }
    : { path, tag: cur.tagName, docTop: r.top + baseTop };
}

function resolveSubNode(entryEl: HTMLElement, sub: SubAnchor): HTMLElement | null {
  const root: Element | null = sub.partId
    ? entryEl.querySelector<HTMLElement>(`[data-part-id="${escAttr(sub.partId)}"]`)
    : entryEl;
  if (!root) return null;
  let cur: Element | null = root;
  for (const idx of sub.path) {
    if (!cur || idx < 0 || idx >= cur.children.length) {
      return sub.partId && root instanceof HTMLElement ? root : null;
    }
    cur = cur.children[idx] ?? null;
  }
  if (!(cur instanceof HTMLElement) || cur.tagName !== sub.tag) {
    return sub.partId && root instanceof HTMLElement ? root : null;
  }
  return cur;
}

/** 捕获当前视口最顶部的可见条目及其文档坐标系顶边位置，超长条目同步捕获子块锚点。 */
export function captureViewportAnchor(
  scrollEl: HTMLDivElement,
  flowEl: HTMLDivElement | null,
): ViewportAnchor | null {
  if (!flowEl) return null;
  const items = entryNodes(flowEl);
  if (items.length === 0) return null;
  const boxRect = scrollEl.getBoundingClientRect();
  const boxTop = boxRect.top;
  const boxBottom = boxRect.height > 0 ? boxRect.bottom : boxTop + scrollEl.clientHeight;
  const baseTop = scrollEl.scrollTop - boxTop;
  for (const node of items) {
    const rect = node.getBoundingClientRect();
    if (rect.bottom > boxTop + 1) {
      // 若所有已挂载节点都落在视口下方（如拖动滚动条跳进顶部垫片空白区），绝不捕获视口外远方节点。
      if (boxBottom > boxTop && rect.top >= boxBottom) return null;
      const key = node.dataset.entryKey;
      if (!key) continue;
      const sub = rect.top < boxTop - 8 ? captureSubAnchor(node, boxTop, baseTop) : null;
      return sub ? { key, docTop: rect.top + baseTop, sub } : { key, docTop: rect.top + baseTop };
    }
  }
  return null;
}

/** 仅按文档坐标系纯布局位移回补 scrollTop（与用户并发惯性滚动严格解耦），消除虚拟切窗、同条目异步出图与翻页跳动。 */
export function alignToViewportAnchor(
  scrollEl: HTMLDivElement,
  flowEl: HTMLDivElement | null,
  anchor: ViewportAnchor | null,
  prevScrollTop?: number,
): boolean | null {
  // null 表示找不到锚点；false 表示节点上方无布局位移，无需改动 scrollTop。
  if (!flowEl || !anchor) return null;
  const node = findEntryNode(flowEl, anchor.key);
  if (!node) return null;
  const boxTop = scrollEl.getBoundingClientRect().top;
  const curTop = scrollEl.scrollTop;
  const hasMetrics = scrollEl.scrollHeight > 0 && scrollEl.clientHeight > 0;
  const maxTop = hasMetrics
    ? Math.max(0, scrollEl.scrollHeight - scrollEl.clientHeight)
    : Number.POSITIVE_INFINITY;
  const nextNodeDocTop = node.getBoundingClientRect().top - boxTop + curTop;
  let drift = nextNodeDocTop - anchor.docTop;
  anchor.docTop = nextNodeDocTop;
  if (anchor.sub) {
    const prevPartId = anchor.sub.partId;
    const subNode = resolveSubNode(node, anchor.sub);
    if (subNode) {
      const subRect = subNode.getBoundingClientRect();
      if (subRect.height > 0) {
        const nextSubDocTop = subRect.top - boxTop + curTop;
        const subDrift = nextSubDocTop - anchor.sub.docTop;
        anchor.sub.docTop = nextSubDocTop;
        drift = subDrift;
      }
    } else {
      anchor.sub = null;
      // 若正在浏览的执行步骤部件因回合完成而折叠消失，将视口柔和拉回该回合顶部摘要与回复起首，避免落入深处正文。
      if (prevPartId && nextNodeDocTop < curTop) {
        const landingTop = Math.max(0, Math.min(maxTop, nextNodeDocTop - ANCHOR_TOP_GAP));
        if (Math.abs(landingTop - curTop) >= 1) {
          scrollEl.scrollTop = landingTop;
          return true;
        }
      }
    }
  }
  if (Math.abs(drift) < 1) return false;
  // 若总高骤减导致浏览器先把 scrollTop 被动夹到新底边，必须以夹前位置为基线回补，避免双倍扣减甩飞视口。
  const clampedByShrink =
    hasMetrics &&
    prevScrollTop !== undefined &&
    prevScrollTop > maxTop + 1 &&
    curTop < prevScrollTop &&
    Math.abs(curTop - maxTop) <= 2;
  const baseTop = clampedByShrink ? prevScrollTop : curTop;
  const targetTop = Math.max(0, Math.min(maxTop, baseTop + drift));
  if (Math.abs(targetTop - curTop) < 1) return false;
  scrollEl.scrollTop = targetTop;
  return true;
}

/** 在超长命中节点内定位首个包含搜索词的文本区间 Rect（不注入 <mark>、不改动 DOM）。 */
export function findSearchHitRect(hitNode: HTMLElement, query?: string): DOMRect | null {
  const mark = hitNode.querySelector<HTMLElement>("mark");
  if (mark) {
    const r = mark.getBoundingClientRect();
    if (r.height > 0) return r;
  }
  const token = query?.trim().toLowerCase().split(/\s+/).find(Boolean);
  if (!token || typeof document === "undefined" || typeof document.createRange !== "function") {
    return null;
  }
  const walker = document.createTreeWalker(hitNode, NodeFilter.SHOW_TEXT);
  let cur: Node | null = walker.nextNode();
  while (cur) {
    const text = cur.nodeValue;
    if (text) {
      const idx = text.toLowerCase().indexOf(token);
      if (idx >= 0) {
        const range = document.createRange();
        range.setStart(cur, idx);
        range.setEnd(cur, Math.min(text.length, idx + token.length));
        const rect = range.getBoundingClientRect();
        if (rect.height > 0 || rect.top !== 0 || rect.bottom !== 0) return rect;
      }
    }
    cur = walker.nextNode();
  }
  return null;
}

/** 计算通知目标或错误区在视口内的期望顶边偏移，确保卡片底边不被裁切。 */
export function computeNotificationAnchorOffset(
  viewH: number,
  targetHeight: number,
  kind?: NotifyKind,
): number {
  if (viewH <= 0) return 0;
  if (kind === "approval" || kind === "question") {
    const idealTop = Math.round(viewH * 0.35);
    return targetHeight > 0
      ? Math.max(ANCHOR_TOP_GAP, Math.min(idealTop, viewH - ANCHOR_BOTTOM_GAP - targetHeight))
      : idealTop;
  }
  if (kind === "failed") {
    return targetHeight > 0
      ? Math.max(ANCHOR_TOP_GAP, viewH - ANCHOR_BOTTOM_GAP - targetHeight)
      : Math.round(viewH * 0.55);
  }
  return ANCHOR_TOP_GAP;
}

/** 计算搜索命中节点在滚动容器中的目标 scrollTop（超长回合优先锚定文本命中行）。 */
export function computeSearchMatchTop(
  box: HTMLDivElement,
  hitNode: HTMLElement,
  query?: string,
): number | null {
  const boxRect = box.getBoundingClientRect();
  const targetRect = hitNode.getBoundingClientRect();
  if (boxRect.height <= 0 || targetRect.height <= 0) return null;
  const anchorRect =
    targetRect.height > boxRect.height * 0.75
      ? (findSearchHitRect(hitNode, query) ?? targetRect)
      : targetRect;
  const delta =
    anchorRect.height > boxRect.height * 0.75
      ? anchorRect.top - (boxRect.top + ANCHOR_TOP_GAP)
      : anchorRect.top - boxRect.top - (boxRect.height - anchorRect.height) / 2;
  return box.scrollTop + delta;
}

/** 依次尝试前插双候选锚点回补 scrollTop；返回是否发生了真实位移（null 表示全部失配）。 */
export function alignByPrependCandidates(
  el: HTMLDivElement,
  flowEl: HTMLDivElement | null,
  candidates: readonly { key: string; docTop: number }[] | undefined,
  prevTop: number,
): boolean | null {
  if (!candidates || candidates.length === 0) return null;
  for (const cand of candidates) {
    const res = alignToViewportAnchor(el, flowEl, { key: cand.key, docTop: cand.docTop }, prevTop);
    if (res !== null) return res;
  }
  return null;
}

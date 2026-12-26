// 行内代码审查批注暂存池：按 (hubId, sessionId) 分桶隔离收集多条批注，一键格式化汇总回流至当前会话输入框。

import { useSyncExternalStore } from "react";
import { onSessionsReconciled } from "./sessionIndex";
import { useMesh } from "./store";
import { insertToComposer } from "./ui";

interface ReviewAnnotation {
  id: string;
  sessionId: string;
  path: string;
  startLine: number;
  endLine: number;
  note: string;
}

export interface LineSelection {
  path: string;
  startLine: number;
  endLine: number;
  anchorLine?: number;
}

const EMPTY_LIST: readonly ReviewAnnotation[] = [];
const MAX_BUCKETS = 32;
const MAX_ANNOTATIONS_PER_BUCKET = 50;
const BIDI_AND_NEWLINE_RE = /[\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;

let seq = 0;
const nullBucketMap = (): Record<string, ReviewAnnotation[]> =>
  Object.create(null) as Record<string, ReviewAnnotation[]>;
let byBucket: Record<string, ReviewAnnotation[]> = nullBucketMap();
const listeners = new Set<() => void>();

function resolveHubId(hubId?: string | null): string {
  const effective = hubId === undefined ? useMesh.getState().hubId : hubId;
  return effective ?? "";
}

function bucketKey(sessionId: string, hubId?: string | null): string {
  return JSON.stringify([resolveHubId(hubId), sessionId]);
}

function parseBucketKey(key: string): [string, string] | null {
  try {
    const parsed: unknown = JSON.parse(key);
    if (
      Array.isArray(parsed) &&
      parsed.length === 2 &&
      typeof parsed[0] === "string" &&
      typeof parsed[1] === "string"
    ) {
      return [parsed[0], parsed[1]];
    }
    return null;
  } catch {
    return null;
  }
}

function sanitizeInlinePath(path: string): string {
  return path.replace(BIDI_AND_NEWLINE_RE, "").replace(/[\r\n]+/g, " ");
}

function emit() {
  for (const fn of listeners) fn();
}

function subscribe(fn: () => void) {
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}

function normalizeLineRange(startLine: number, endLine: number): [number, number] {
  const s = Number.isFinite(startLine) ? Math.max(1, Math.floor(startLine)) : 0;
  const e = Number.isFinite(endLine) ? Math.max(1, Math.floor(endLine)) : 0;
  if (s === 0 && e === 0) return [1, 1];
  if (s === 0) return [e, e];
  if (e === 0) return [s, s];
  return [Math.min(s, e), Math.max(s, e)];
}

export function formatLineRangeLabel(path: string, startLine: number, endLine: number): string {
  const safePath = sanitizeInlinePath(path);
  const [s, e] = normalizeLineRange(startLine, endLine);
  return e > s ? `${safePath}:L${s}-L${e}` : `${safePath}:L${s}`;
}

export function formatQuoteMention(path: string, startLine: number, endLine: number): string {
  return `@${formatLineRangeLabel(path, startLine, endLine)}`;
}

function formatAnnotationNote(note: string): string {
  const cleaned = note.replace(BIDI_AND_NEWLINE_RE, "").replace(/\r\n?/g, "\n").trim();
  if (!cleaned.includes("\n") && !cleaned.includes("```")) return cleaned;
  // 多行或含代码围栏的批注逐行缩进并转义围栏行，杜绝伪造顶级批注行或吞噬后续批注。
  const escapedLines = cleaned.split("\n").map((line) => {
    const safe = line.replace(/^(\s*)(`{3,})/, "$1\\$2");
    return `  ${safe}`;
  });
  return `\n${escapedLines.join("\n")}`;
}

function formatReviewAnnotationsBatch(items: readonly ReviewAnnotation[]): string {
  if (items.length === 0) return "";
  const lines = items.map(
    (item) =>
      `- ${formatQuoteMention(item.path, item.startLine, item.endLine)}：${formatAnnotationNote(item.note)}`,
  );
  return `代码审查批注：\n${lines.join("\n")}`;
}

export function listReviewAnnotations(
  sessionId: string,
  hubId?: string | null,
): readonly ReviewAnnotation[] {
  return byBucket[bucketKey(sessionId, hubId)] ?? EMPTY_LIST;
}

export function addReviewAnnotation(input: {
  sessionId: string;
  path: string;
  startLine: number;
  endLine: number;
  note: string;
  hubId?: string | null;
}): ReviewAnnotation | null {
  const cleanNote = input.note.trim();
  if (!cleanNote) return null;
  // 双端行号均非有限值（如 NaN）时拒收，防止污染批注并生成 "@file:LNaN"。
  if (!Number.isFinite(input.startLine) && !Number.isFinite(input.endLine)) return null;
  const [s, e] = normalizeLineRange(input.startLine, input.endLine);
  seq += 1;
  const item: ReviewAnnotation = {
    id: `ann-${seq}`,
    sessionId: input.sessionId,
    path: input.path,
    startLine: s,
    endLine: e,
    note: cleanNote,
  };
  const key = bucketKey(input.sessionId, input.hubId);
  const prev = byBucket[key] ?? [];
  const nextList = [...prev, item].slice(-MAX_ANNOTATIONS_PER_BUCKET);
  const nextBuckets = nullBucketMap();
  for (const [k, v] of Object.entries(byBucket)) {
    if (k !== key) nextBuckets[k] = v;
  }
  while (Object.keys(nextBuckets).length >= MAX_BUCKETS) {
    const oldest = Object.keys(nextBuckets)[0];
    if (!oldest) break;
    delete nextBuckets[oldest];
  }
  nextBuckets[key] = nextList;
  byBucket = nextBuckets;
  emit();
  return item;
}

export function removeReviewAnnotation(sessionId: string, id: string, hubId?: string | null) {
  const key = bucketKey(sessionId, hubId);
  const prev = byBucket[key];
  if (!prev) return;
  const next = prev.filter((item) => item.id !== id);
  if (next.length === prev.length) return;
  if (next.length === 0) {
    const rest = Object.assign(nullBucketMap(), byBucket);
    delete rest[key];
    byBucket = rest;
  } else {
    byBucket = Object.assign(nullBucketMap(), byBucket, { [key]: next });
  }
  emit();
}

export function clearReviewAnnotations(sessionId: string, hubId?: string | null) {
  const key = bucketKey(sessionId, hubId);
  if (!byBucket[key]) return;
  const rest = Object.assign(nullBucketMap(), byBucket);
  delete rest[key];
  byBucket = rest;
  emit();
}

/** 切换或移除 Hub 时清理归属该 Hub 的全部暂存审查批注，避免跨 Hub 同 sessionId 污染。 */
export function clearReviewAnnotationsForHub(hubId: string | null) {
  const target = hubId ?? "";
  let changed = false;
  const rest = nullBucketMap();
  for (const [key, items] of Object.entries(byBucket)) {
    const parsed = parseBucketKey(key);
    if (parsed && parsed[0] === target) {
      changed = true;
    } else {
      rest[key] = items;
    }
  }
  if (!changed) return;
  byBucket = rest;
  emit();
}

/** 裁剪已删除或已归档会话的审查批注分桶（供会话列表同步与连接重置时调用）。 */
export function pruneReviewAnnotations(keepSessionIds: ReadonlySet<string>, hubId?: string | null) {
  const target = resolveHubId(hubId);
  let changed = false;
  const rest = nullBucketMap();
  for (const [key, items] of Object.entries(byBucket)) {
    const parsed = parseBucketKey(key);
    if (parsed && parsed[0] === target && !keepSessionIds.has(parsed[1])) {
      changed = true;
    } else {
      rest[key] = items;
    }
  }
  if (!changed) return;
  byBucket = rest;
  emit();
}

onSessionsReconciled((hubId, keepIds) => {
  pruneReviewAnnotations(keepIds, hubId);
});

/** 将暂存的全部批注格式化插入当前会话输入框并清空暂存池（严禁跨 Hub 注入或丢失归档会话批注）。 */
export function flushReviewAnnotationsToComposer(sessionId: string, hubId?: string | null): number {
  const targetHubId = resolveHubId(hubId);
  const state = useMesh.getState();
  const activeHubId = state.hubId ?? "";
  if (targetHubId !== activeHubId) return 0;
  // 已归档会话的输入框会丢弃插入，保留暂存批注以免永久丢失。
  if (state.sessions.some((s) => s.id === sessionId && s.archived)) return 0;
  const key = JSON.stringify([targetHubId, sessionId]);
  const items = byBucket[key] ?? [];
  if (items.length === 0) return 0;
  const text = formatReviewAnnotationsBatch(items);
  insertToComposer(sessionId, text);
  // 显式传入捕获到的 targetHubId，防止 insertToComposer 同步订阅切 Hub 后误清另一 Hub 批注。
  clearReviewAnnotations(sessionId, targetHubId);
  return items.length;
}

export function useReviewAnnotations(sessionId: string): readonly ReviewAnnotation[] {
  const hubId = useMesh((s) => s.hubId);
  return useSyncExternalStore(
    subscribe,
    () => listReviewAnnotations(sessionId, hubId),
    () => EMPTY_LIST,
  );
}

/** 计算单行点击或 Shift+点击后的新选区区间。 */
export function nextLineSelection(
  prev: LineSelection | null,
  path: string,
  line: number,
  shiftKey: boolean,
): LineSelection {
  const safeLine = Number.isFinite(line) ? Math.max(1, Math.floor(line)) : 1;
  if (shiftKey && prev && prev.path === path) {
    const anchor = prev.anchorLine ?? prev.startLine;
    const [s, e] = normalizeLineRange(anchor, safeLine);
    return s === e
      ? { path, startLine: s, endLine: e }
      : { path, startLine: s, endLine: e, anchorLine: anchor };
  }
  return { path, startLine: safeLine, endLine: safeLine };
}

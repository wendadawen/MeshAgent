// 行内代码审查批注暂存池：按 (hubId, sessionId) 分桶隔离收集多条批注，一键格式化汇总回流至当前会话输入框。

import { useSyncExternalStore } from "react";
import { useMesh } from "./store";
import { insertToComposer } from "./ui";

export interface ReviewAnnotation {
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
}

const EMPTY_LIST: readonly ReviewAnnotation[] = [];

let seq = 0;
let byBucket: Record<string, ReviewAnnotation[]> = {};
const listeners = new Set<() => void>();

function resolveHubId(hubId?: string | null): string {
  const effective = hubId === undefined ? useMesh.getState().hubId : hubId;
  return effective ?? "";
}

function bucketKey(sessionId: string, hubId?: string | null): string {
  return `${resolveHubId(hubId)}\0${sessionId}`;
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

export function formatLineRangeLabel(path: string, startLine: number, endLine: number): string {
  const s = Math.max(1, Math.min(startLine, endLine));
  const e = Math.max(s, Math.max(startLine, endLine));
  return e > s ? `${path}:L${s}-L${e}` : `${path}:L${s}`;
}

export function formatQuoteMention(path: string, startLine: number, endLine: number): string {
  return `@${formatLineRangeLabel(path, startLine, endLine)}`;
}

export function formatReviewAnnotationsBatch(items: readonly ReviewAnnotation[]): string {
  if (items.length === 0) return "";
  const lines = items.map(
    (item) =>
      `- ${formatQuoteMention(item.path, item.startLine, item.endLine)}：${item.note.trim()}`,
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
  const s = Math.max(1, Math.min(input.startLine, input.endLine));
  const e = Math.max(s, Math.max(input.startLine, input.endLine));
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
  byBucket = { ...byBucket, [key]: [...prev, item] };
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
    const rest = { ...byBucket };
    delete rest[key];
    byBucket = rest;
  } else {
    byBucket = { ...byBucket, [key]: next };
  }
  emit();
}

export function clearReviewAnnotations(sessionId: string, hubId?: string | null) {
  const key = bucketKey(sessionId, hubId);
  if (!byBucket[key]) return;
  const rest = { ...byBucket };
  delete rest[key];
  byBucket = rest;
  emit();
}

/** 切换或移除 Hub 时清理归属该 Hub 的全部暂存审查批注，避免跨 Hub 同 sessionId 污染。 */
export function clearReviewAnnotationsForHub(hubId: string | null) {
  const prefix = `${hubId ?? ""}\0`;
  let changed = false;
  const rest: Record<string, ReviewAnnotation[]> = {};
  for (const [key, items] of Object.entries(byBucket)) {
    if (key.startsWith(prefix)) {
      changed = true;
    } else {
      rest[key] = items;
    }
  }
  if (!changed) return;
  byBucket = rest;
  emit();
}

/** 将暂存的全部批注格式化插入当前会话输入框并清空暂存池。 */
export function flushReviewAnnotationsToComposer(sessionId: string, hubId?: string | null): number {
  const key = bucketKey(sessionId, hubId);
  const items = byBucket[key] ?? [];
  if (items.length === 0) return 0;
  const text = formatReviewAnnotationsBatch(items);
  insertToComposer(sessionId, text);
  clearReviewAnnotations(sessionId, hubId);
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
  if (shiftKey && prev && prev.path === path) {
    return {
      path,
      startLine: Math.min(prev.startLine, line),
      endLine: Math.max(prev.startLine, line),
    };
  }
  return { path, startLine: line, endLine: line };
}

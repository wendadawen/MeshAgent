// 离线缓存快照结构、体量上限、时间线精简压缩与读取期损坏校验（纯逻辑模块）。

import type { Entry, ImageAttachment, Part, Session, Timeline, TurnEntry } from "./types";

export const CACHE_DB_NAME = "meshagent-offline-cache";
export const CACHE_SCHEMA_VERSION = 2;

export const MAX_SESSIONS_IN_SHELL = 200;
export const MAX_TIMELINES_PER_HUB = 16;
export const MAX_TOTAL_TIMELINES = 32;
export const MAX_TIMELINE_ENTRIES = 60;
export const MAX_IMAGE_BASE64_CHARS = 1024;
export const MAX_TEXT_CHARS = 8192;
export const MAX_SERIALIZED_BYTES = 256 * 1024;

export interface HubShellSnapshot {
  schemaVersion: number;
  hubId: string;
  sessions: Session[];
  lastActiveId: string | null;
  updatedAt: number;
}

export interface TimelineSnapshot {
  schemaVersion: number;
  key: string;
  hubId: string;
  sessionId: string;
  timeline: Timeline;
  updatedAt: number;
}

export interface TimelineSnapshotMeta {
  key: string;
  hubId: string;
  sessionId: string;
  updatedAt: number;
}

export const OFFLINE_CACHE_LIMITS = {
  MAX_TIMELINES_PER_HUB,
  MAX_TOTAL_TIMELINES,
  MAX_TIMELINE_ENTRIES,
  MAX_TEXT_CHARS,
  MAX_IMAGE_BASE64_CHARS,
  MAX_SERIALIZED_BYTES,
} as const;

const truncateText = (text: string, limit = MAX_TEXT_CHARS) =>
  text.length > limit ? `${text.slice(0, limit)}…` : text;

const compactImages = (images: ImageAttachment[]) =>
  images.filter(
    (img) => img.data_base64.length > 0 && img.data_base64.length <= MAX_IMAGE_BASE64_CHARS,
  );

function compactPart(part: Part): Part {
  switch (part.kind) {
    case "steer":
      return { ...part, text: truncateText(part.text), images: compactImages(part.images) };
    case "text":
    case "think":
      return { ...part, text: truncateText(part.text) };
    case "tool":
      return {
        ...part,
        input: truncateText(part.input),
        output: part.output === null ? null : truncateText(part.output),
      };
    case "approval":
      return { ...part, command: truncateText(part.command) };
    case "question":
      return part;
  }
}

function compactEntry(entry: Entry): Entry {
  if (entry.kind === "user")
    return { ...entry, text: truncateText(entry.text), images: compactImages(entry.images) };
  if (entry.kind === "note") return { ...entry, text: truncateText(entry.text) };
  if (entry.kind !== "turn") return entry;
  const turn: TurnEntry = {
    ...entry,
    parts: entry.parts.map(compactPart),
    retry: entry.retry
      ? { text: truncateText(entry.retry.text), images: compactImages(entry.retry.images) }
      : null,
    streamSamples: [],
  };
  return turn;
}

function sliceTimelineTail(entries: Entry[], open: number | null, maxCount: number) {
  if (entries.length <= maxCount) return { entries, open, trimmed: false };
  const drop = entries.length - maxCount;
  return {
    entries: entries.slice(drop),
    open: open !== null && open >= drop ? open - drop : null,
    trimmed: true,
  };
}

function firstSeqOf(entries: Entry[]): number | null {
  for (const e of entries) {
    const seq = Number(/^[a-z]+(\d+)$/.exec(e.key)?.[1] ?? 0);
    if (Number.isSafeInteger(seq) && seq > 0) return seq;
  }
  return null;
}

/** 精简时间线以便安全落盘：保留最近 N 条、剔除超大图片与冗长输出、裁头时同步更新 firstSeq 并标记 loaded=false。 */
export function compactTimelineForCache(timeline: Timeline): Timeline | null {
  const compacted = timeline.entries.map(compactEntry);
  let sliced = sliceTimelineTail(compacted, timeline.open, MAX_TIMELINE_ENTRIES);
  const lastUser = timeline.lastUser
    ? {
        text: truncateText(timeline.lastUser.text),
        images: compactImages(timeline.lastUser.images),
      }
    : null;
  const contextHistory = timeline.contextHistory.slice(-40);
  const build = (): Timeline => ({
    ...timeline,
    entries: sliced.entries,
    open: sliced.open,
    firstSeq: sliced.trimmed ? firstSeqOf(sliced.entries) : timeline.firstSeq,
    loaded: false,
    loadingMore: false,
    loadEarlierFailed: false,
    hasMore: timeline.hasMore || sliced.trimmed,
    lastUser,
    contextHistory,
  });
  let candidate = build();
  // 超出单会话字节预算时从头部逐步裁减旧条目，绝不撑爆移动端存储配额。
  while (sliced.entries.length > 0) {
    let size = 0;
    try {
      size = JSON.stringify(candidate).length * 2;
    } catch {
      return null;
    }
    if (size <= MAX_SERIALIZED_BYTES) return candidate;
    const nextCount = Math.floor(sliced.entries.length / 2);
    if (nextCount === 0) return null;
    sliced = sliceTimelineTail(sliced.entries, sliced.open, nextCount);
    candidate = build();
  }
  return null;
}

export function isValidShellSnapshot(raw: unknown, hubId: string): raw is HubShellSnapshot {
  const r = raw && typeof raw === "object" ? (raw as Partial<HubShellSnapshot>) : null;
  return Boolean(
    r &&
    r.schemaVersion === CACHE_SCHEMA_VERSION &&
    r.hubId === hubId &&
    Array.isArray(r.sessions) &&
    typeof r.updatedAt === "number",
  );
}

export function isValidTimelineSnapshot(
  raw: unknown,
  hubId: string,
  sessionId: string,
): raw is TimelineSnapshot {
  const r = raw && typeof raw === "object" ? (raw as Partial<TimelineSnapshot>) : null;
  return Boolean(
    r &&
    r.schemaVersion === CACHE_SCHEMA_VERSION &&
    r.hubId === hubId &&
    r.sessionId === sessionId &&
    typeof r.updatedAt === "number" &&
    r.timeline &&
    typeof r.timeline === "object" &&
    Array.isArray(r.timeline.entries),
  );
}

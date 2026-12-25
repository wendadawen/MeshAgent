// 离线缓存快照结构、体量上限、时间线精简压缩与读取期损坏校验（纯逻辑模块）。

import { sliceUtf16Safe } from "../lib/format";
import type { EventEnvelope } from "../protocol";
import type { Entry, ImageAttachment, Part, Session, Timeline, TurnEntry } from "./types";

export const CACHE_DB_NAME = "meshagent-offline-cache";
export const CACHE_SCHEMA_VERSION = 2;

export const MAX_SESSIONS_IN_SHELL = 200;
export const MAX_TIMELINES_PER_HUB = 16;
export const MAX_TOTAL_TIMELINES = 32;
const MAX_TIMELINE_ENTRIES = 60;
const MAX_IMAGE_BASE64_CHARS = 1024;
const MAX_TEXT_CHARS = 8192;
const MAX_SERIALIZED_BYTES = 256 * 1024;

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
  text.length > limit ? `${sliceUtf16Safe(text, limit)}…` : text;

const compactImages = (images: ImageAttachment[]) =>
  images.filter(
    (img) => img.data_base64.length > 0 && img.data_base64.length <= MAX_IMAGE_BASE64_CHARS,
  );

const SETTLED_TIMELINE_EVENTS: ReadonlySet<EventEnvelope["event"]["type"]> = new Set([
  "user_message",
  "user_steered",
  "turn_finished",
  "agent_switched",
  "approval_resolved",
  "question_resolved",
]);

/** 判断事件批次是否包含需触发离线时间线快照落盘的关键落定事件。 */
export function hasSettledTimelineCacheEvent(events: readonly EventEnvelope[]): boolean {
  return events.some((env) => SETTLED_TIMELINE_EVENTS.has(env.event.type));
}

function compactPart(part: Part, settleLiveTurn = false): Part {
  switch (part.kind) {
    case "steer":
      return { ...part, text: truncateText(part.text), images: compactImages(part.images) };
    case "text":
    case "think":
      return { ...part, text: truncateText(part.text) };
    case "tool":
      return {
        ...part,
        ok: part.ok ?? false,
        input: truncateText(part.input),
        output: part.output === null ? null : truncateText(part.output),
      };
    case "approval":
      return {
        ...part,
        ...(settleLiveTurn && part.decision === null ? { cancelled: true } : {}),
        command: truncateText(part.command),
      };
    case "question":
      return settleLiveTurn && part.answer === null && !part.deferred
        ? { ...part, cancelled: true }
        : part;
  }
}

function compactEntry(entry: Entry): Entry {
  if (entry.kind === "user")
    return { ...entry, text: truncateText(entry.text), images: compactImages(entry.images) };
  if (entry.kind === "note") return { ...entry, text: truncateText(entry.text) };
  if (entry.kind !== "turn") return entry;
  const wasLive = entry.state === "live";
  const turn: TurnEntry = {
    ...entry,
    state: wasLive ? "done" : entry.state,
    parts: entry.parts.map((part) => compactPart(part, wasLive)),
    retry: entry.retry
      ? { text: truncateText(entry.retry.text), images: compactImages(entry.retry.images) }
      : null,
    lastStreamAt: null,
    streamSamples: [],
  };
  return turn;
}

/** 将离线快照中的未闭合 live 回合与运行中工具归一化为静态收尾态，杜绝冷启动卡在假生成态。 */
export function normalizeOfflineTimeline(timeline: Timeline): Timeline {
  let entriesChanged = false;
  const entries = timeline.entries.map((entry) => {
    if (entry.kind !== "turn") return entry;
    const wasLive = entry.state === "live";
    let partsChanged = false;
    const parts = entry.parts.map((part) => {
      if (part.kind === "tool" && part.ok === null) {
        partsChanged = true;
        return { ...part, ok: false };
      }
      if (wasLive && part.kind === "approval" && part.decision === null && !part.cancelled) {
        partsChanged = true;
        return { ...part, cancelled: true };
      }
      if (
        wasLive &&
        part.kind === "question" &&
        part.answer === null &&
        !part.deferred &&
        !part.cancelled
      ) {
        partsChanged = true;
        return { ...part, cancelled: true };
      }
      return part;
    });
    if (wasLive || partsChanged || entry.lastStreamAt !== null || entry.streamSamples.length > 0) {
      entriesChanged = true;
      return {
        ...entry,
        state: wasLive ? "done" : entry.state,
        parts: partsChanged ? parts : entry.parts,
        lastStreamAt: null,
        streamSamples: [],
      };
    }
    return entry;
  });
  return {
    ...timeline,
    entries: entriesChanged ? entries : timeline.entries,
    open: null,
    userPending: false,
    loaded: false,
    loadingMore: false,
    loadEarlierFailed: false,
  };
}

function sliceTimelineTail(entries: Entry[], maxCount: number) {
  if (entries.length <= maxCount) return { entries, trimmed: false };
  const drop = entries.length - maxCount;
  return {
    entries: entries.slice(drop),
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

/** 精简时间线以便安全落盘：先截取最近 N 条再压缩条目，剔除超大图片与冗长输出、裁头时同步更新 firstSeq 并静态收尾。 */
export function compactTimelineForCache(timeline: Timeline): Timeline | null {
  const tail = sliceTimelineTail(timeline.entries, MAX_TIMELINE_ENTRIES);
  let sliced = { entries: tail.entries.map(compactEntry), trimmed: tail.trimmed };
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
    open: null,
    userPending: false,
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
    sliced = sliceTimelineTail(sliced.entries, nextCount);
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

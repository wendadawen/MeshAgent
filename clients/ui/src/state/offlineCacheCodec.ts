// 离线缓存快照结构、体量上限、时间线精简压缩与读取期损坏校验（纯逻辑模块）。

import { sliceUtf16Safe } from "../lib/format";
import { isSafeKey } from "../lib/utils";
import type { EventEnvelope } from "../protocol";
import type { Entry, ImageAttachment, Part, Session, Timeline, TurnEntry } from "./types";

export const CACHE_DB_NAME = "meshagent-offline-cache";
export const CACHE_SCHEMA_VERSION = 2;

export const MAX_SESSIONS_IN_SHELL = 200;
export const MAX_TIMELINES_PER_HUB = 16;
export const MAX_TOTAL_TIMELINES = 32;
export const timelineKey = (hubId: string, sessionId: string) => `${hubId}\0${sessionId}`;

const isSafeId = (id: string) => id.length > 0 && isSafeKey(id) && !id.includes("\0");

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
  "answer_pending",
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
        reason: part.reason === null ? null : truncateText(part.reason),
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
  if (entry.kind === "error") {
    return {
      ...entry,
      error: { ...entry.error, detail: truncateText(entry.error.detail) },
    };
  }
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
    fromCache: true,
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

const isRecord = (v: unknown): v is Record<string, unknown> =>
  v !== null && typeof v === "object" && !Array.isArray(v);
const isStr = (v: unknown): v is string => typeof v === "string";
const isFiniteNum = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v);
const isBool = (v: unknown): v is boolean => typeof v === "boolean";
const isNullOrStr = (v: unknown) => v === null || v === undefined || isStr(v);
const isNullOrFiniteNum = (v: unknown) => v === null || v === undefined || isFiniteNum(v);

const TURN_STATES = new Set(["live", "done", "stopped", "error"]);
const PROVIDER_KINDS = new Set(["mock", "codex", "claude", "agy"]);
const SESSION_STATUSES = new Set(["idle", "running", "waiting_approval", "error"]);
const APPROVAL_DECISIONS = new Set(["allow", "deny"]);
const DECISION_ACTORS = new Set(["human", "parent_session"]);
const CONTEXT_RESETS = new Set(["compact", "switch"]);

function isValidImage(v: unknown): boolean {
  return isRecord(v) && isStr(v.name) && isStr(v.mime_type) && isStr(v.data_base64);
}

function isValidImages(v: unknown): boolean {
  return Array.isArray(v) && v.every(isValidImage);
}

function isValidErrorPayload(v: unknown): boolean {
  return isRecord(v) && isStr(v.code) && isStr(v.detail);
}

function isValidQuestionOption(v: unknown): boolean {
  return (
    isRecord(v) &&
    isStr(v.id) &&
    isStr(v.label) &&
    (v.description === undefined || isStr(v.description))
  );
}

function isValidQuestionItem(v: unknown): boolean {
  return (
    isRecord(v) &&
    isStr(v.id) &&
    isStr(v.prompt) &&
    isBool(v.multi_select) &&
    isBool(v.required) &&
    isBool(v.allow_text) &&
    Array.isArray(v.options) &&
    v.options.every(isValidQuestionOption)
  );
}

function isValidContextSample(v: unknown): boolean {
  return (
    isRecord(v) &&
    isFiniteNum(v.seq) &&
    isFiniteNum(v.ts) &&
    isFiniteNum(v.used) &&
    isFiniteNum(v.limit) &&
    (v.reset === undefined || (isStr(v.reset) && CONTEXT_RESETS.has(v.reset))) &&
    (v.measured === undefined || isBool(v.measured))
  );
}

function isValidOrphanDecision(v: unknown): boolean {
  if (!isRecord(v) || !isStr(v.kind)) return false;
  switch (v.kind) {
    case "approval":
      return (
        isStr(v.decision) &&
        APPROVAL_DECISIONS.has(v.decision) &&
        isStr(v.by) &&
        DECISION_ACTORS.has(v.by) &&
        isFiniteNum(v.resolvedAt)
      );
    case "question":
      return (
        isStr(v.answer) && isStr(v.by) && DECISION_ACTORS.has(v.by) && isFiniteNum(v.resolvedAt)
      );
    case "delivery":
      return isBool(v.pending);
    case "escalated":
      return true;
    default:
      return false;
  }
}

function isValidOrphanDecisions(v: unknown): boolean {
  if (!isRecord(v)) return false;
  return Object.entries(v).every(([k, item]) => isSafeKey(k) && isValidOrphanDecision(item));
}

const PERMISSION_MODES = new Set(["ask", "auto"]);
const ROLLBACK_KINDS = new Set(["text", "think"]);
const isSafeNullOrId = (v: unknown) => v === null || v === undefined || (isStr(v) && isSafeId(v));

const isValidModelPref = (v: unknown) =>
  isRecord(v) &&
  isNullOrStr(v.model) &&
  isNullOrStr(v.effort) &&
  (v.fast === undefined || isBool(v.fast)) &&
  (v.thinking === undefined || isBool(v.thinking)) &&
  isNullOrStr(v.context_tier);

const isValidAgentModels = (v: unknown) =>
  v === undefined ||
  v === null ||
  (isRecord(v) &&
    Object.entries(v).every(
      ([k, item]) => isSafeKey(k) && PROVIDER_KINDS.has(k) && isValidModelPref(item),
    ));

function isValidSessionItem(v: unknown): boolean {
  return (
    isRecord(v) &&
    isStr(v.id) &&
    isSafeId(v.id) &&
    isStr(v.title) &&
    isStr(v.provider) &&
    PROVIDER_KINDS.has(v.provider) &&
    isStr(v.model) &&
    isNullOrStr(v.effort) &&
    isBool(v.fast) &&
    isBool(v.thinking) &&
    isNullOrStr(v.context_tier) &&
    isValidAgentModels(v.agent_models) &&
    isNullOrStr(v.cwd) &&
    isStr(v.permission) &&
    PERMISSION_MODES.has(v.permission) &&
    isStr(v.status) &&
    SESSION_STATUSES.has(v.status) &&
    isNullOrStr(v.external_id) &&
    isSafeNullOrId(v.parent_id) &&
    isBool(v.archived) &&
    isBool(v.unread) &&
    isNullOrFiniteNum(v.pinned_at) &&
    isNullOrFiniteNum(v.context_used) &&
    isFiniteNum(v.context_limit) &&
    isNullOrFiniteNum(v.auto_compact_threshold) &&
    isBool(v.process_alive) &&
    Number.isFinite(v.active_bg_tasks) &&
    Number.isFinite(v.running_commands) &&
    isNullOrStr(v.pending_summary) &&
    isFiniteNum(v.created_at) &&
    isFiniteNum(v.updated_at) &&
    (v.last_user_message_at === undefined || isFiniteNum(v.last_user_message_at))
  );
}

function isValidPart(v: unknown): boolean {
  if (!isRecord(v) || !isStr(v.id) || !isStr(v.kind)) return false;
  switch (v.kind) {
    case "text":
      return isStr(v.text);
    case "think":
      return isStr(v.text) && isFiniteNum(v.ts);
    case "steer":
      return isStr(v.text) && isFiniteNum(v.ts) && isValidImages(v.images);
    case "tool":
      return (
        isStr(v.name) &&
        isStr(v.input) &&
        (v.output === null || isStr(v.output)) &&
        (v.ok === null || isBool(v.ok)) &&
        isFiniteNum(v.startedAt) &&
        (v.durationMs === null || isFiniteNum(v.durationMs))
      );
    case "approval":
      return (
        isFiniteNum(v.ts) &&
        isStr(v.tool) &&
        isStr(v.command) &&
        (v.reason === null || isStr(v.reason)) &&
        (v.decision === null || (isStr(v.decision) && APPROVAL_DECISIONS.has(v.decision))) &&
        isStr(v.by) &&
        DECISION_ACTORS.has(v.by) &&
        (v.resolvedAt === null || v.resolvedAt === undefined || isFiniteNum(v.resolvedAt)) &&
        isBool(v.cancelled)
      );
    case "question":
      return (
        isFiniteNum(v.ts) &&
        Array.isArray(v.items) &&
        v.items.length > 0 &&
        v.items.every(isValidQuestionItem) &&
        isBool(v.deferred) &&
        (v.answer === null || isStr(v.answer)) &&
        isStr(v.by) &&
        DECISION_ACTORS.has(v.by) &&
        (v.awaitingParent === undefined || isBool(v.awaitingParent)) &&
        (v.resolvedAt === null || v.resolvedAt === undefined || isFiniteNum(v.resolvedAt)) &&
        isBool(v.cancelled)
      );
    default:
      return false;
  }
}

function isValidStreamSample(v: unknown): boolean {
  return isRecord(v) && isFiniteNum(v.ts) && isFiniteNum(v.tokens);
}

const isValidRollbackStep = (v: unknown) =>
  isRecord(v) &&
  isStr(v.kind) &&
  ROLLBACK_KINDS.has(v.kind) &&
  isFiniteNum(v.chars) &&
  v.chars >= 0;

const isValidPendingRollback = (v: unknown) =>
  isRecord(v) && isFiniteNum(v.text) && v.text >= 0 && isFiniteNum(v.think) && v.think >= 0;

const isValidTiming = (v: unknown) =>
  isRecord(v) &&
  (v.firstOutputAt === null || isFiniteNum(v.firstOutputAt)) &&
  isFiniteNum(v.firstEstTokens) &&
  isBool(v.preBlocked) &&
  isFiniteNum(v.streamChunks);

function isValidEntry(v: unknown): boolean {
  if (!isRecord(v) || !isStr(v.key) || !isFiniteNum(v.ts) || !isStr(v.kind)) return false;
  switch (v.kind) {
    case "user":
      return isStr(v.text) && isValidImages(v.images);
    case "note":
      return (
        isStr(v.text) &&
        (v.compactTo === undefined || isFiniteNum(v.compactTo)) &&
        (v.switched === undefined ||
          (isRecord(v.switched) &&
            isStr(v.switched.provider) &&
            PROVIDER_KINDS.has(v.switched.provider) &&
            isStr(v.switched.model)))
      );
    case "error":
      return isValidErrorPayload(v.error);
    case "turn":
      return (
        isStr(v.state) &&
        TURN_STATES.has(v.state) &&
        (v.endSeq === undefined || isFiniteNum(v.endSeq)) &&
        (v.turnId === undefined || isStr(v.turnId)) &&
        (v.hasStart === undefined || isBool(v.hasStart)) &&
        (v.gitBaseSha === undefined || isStr(v.gitBaseSha)) &&
        (v.gitHeadSha === undefined || isStr(v.gitHeadSha)) &&
        (v.error === null || v.error === undefined || isValidErrorPayload(v.error)) &&
        (v.finishedAt === null || v.finishedAt === undefined || isFiniteNum(v.finishedAt)) &&
        (v.provider === null ||
          v.provider === undefined ||
          (isStr(v.provider) && PROVIDER_KINDS.has(v.provider))) &&
        (v.model === null || v.model === undefined || isStr(v.model)) &&
        (v.usage === null || v.usage === undefined || isValidUsage(v.usage)) &&
        (v.compactFrom === null || v.compactFrom === undefined || isFiniteNum(v.compactFrom)) &&
        (v.timing === undefined || isValidTiming(v.timing)) &&
        (v.rollbackSteps === undefined ||
          (Array.isArray(v.rollbackSteps) && v.rollbackSteps.every(isValidRollbackStep))) &&
        (v.measuredContext === undefined || isFiniteNum(v.measuredContext)) &&
        (v.compactBoundary === undefined || isBool(v.compactBoundary)) &&
        (v.pendingRollback === undefined || isValidPendingRollback(v.pendingRollback)) &&
        Array.isArray(v.parts) &&
        v.parts.every(isValidPart) &&
        Array.isArray(v.streamSamples) &&
        v.streamSamples.every(isValidStreamSample) &&
        (v.lastStreamAt === null || isFiniteNum(v.lastStreamAt)) &&
        isFiniteNum(v.durationMs) &&
        isFiniteNum(v.waitMs) &&
        isFiniteNum(v.genMs) &&
        isFiniteNum(v.genEstTokens) &&
        (v.retry === null ||
          (isRecord(v.retry) && isStr(v.retry.text) && isValidImages(v.retry.images)))
      );
    default:
      return false;
  }
}

function isValidTurnInference(v: unknown): boolean {
  return (
    isRecord(v) &&
    (v.model === undefined || isStr(v.model)) &&
    isFiniteNum(v.input_tokens) &&
    isFiniteNum(v.output_tokens) &&
    isFiniteNum(v.cache_read_tokens) &&
    isFiniteNum(v.cache_creation_tokens) &&
    (v.stream_ms === undefined || isFiniteNum(v.stream_ms))
  );
}

function isValidUsage(v: unknown): boolean {
  return (
    isRecord(v) &&
    isFiniteNum(v.input_tokens) &&
    isFiniteNum(v.output_tokens) &&
    isFiniteNum(v.total_tokens) &&
    isFiniteNum(v.cache_read_tokens) &&
    isFiniteNum(v.cache_creation_tokens) &&
    (v.inference_totals === undefined ||
      (isRecord(v.inference_totals) &&
        isFiniteNum(v.inference_totals.steps) &&
        isFiniteNum(v.inference_totals.output_tokens) &&
        (v.inference_totals.stream_ms === undefined ||
          isFiniteNum(v.inference_totals.stream_ms)))) &&
    (v.inferences === undefined ||
      (Array.isArray(v.inferences) && v.inferences.every(isValidTurnInference)))
  );
}

export function isValidShellSnapshot(raw: unknown, hubId: string): raw is HubShellSnapshot {
  if (!isRecord(raw) || !isSafeId(hubId)) return false;
  return (
    raw.schemaVersion === CACHE_SCHEMA_VERSION &&
    raw.hubId === hubId &&
    isFiniteNum(raw.updatedAt) &&
    (raw.lastActiveId === null || (isStr(raw.lastActiveId) && isSafeId(raw.lastActiveId))) &&
    Array.isArray(raw.sessions) &&
    raw.sessions.every(isValidSessionItem)
  );
}

export function isValidTimelineSnapshot(
  raw: unknown,
  hubId: string,
  sessionId: string,
): raw is TimelineSnapshot {
  if (!isRecord(raw) || !isSafeId(hubId) || !isSafeId(sessionId)) return false;
  if (
    raw.schemaVersion !== CACHE_SCHEMA_VERSION ||
    raw.hubId !== hubId ||
    raw.sessionId !== sessionId ||
    raw.key !== timelineKey(hubId, sessionId) ||
    !isFiniteNum(raw.updatedAt) ||
    !isRecord(raw.timeline)
  ) {
    return false;
  }
  const tl = raw.timeline;
  return (
    (tl.orphanDecisions === undefined || isValidOrphanDecisions(tl.orphanDecisions)) &&
    (tl.contextSeq === undefined || isFiniteNum(tl.contextSeq)) &&
    (tl.headContext === undefined || isFiniteNum(tl.headContext)) &&
    (tl.headCompactBoundary === undefined || isBool(tl.headCompactBoundary)) &&
    Array.isArray(tl.entries) &&
    tl.entries.every(isValidEntry) &&
    Array.isArray(tl.contextHistory) &&
    tl.contextHistory.every(isValidContextSample) &&
    isFiniteNum(tl.lastSeq) &&
    isFiniteNum(tl.contextPeak) &&
    isFiniteNum(tl.contextCompactions) &&
    isFiniteNum(tl.turnCount) &&
    isFiniteNum(tl.statsSeq) &&
    (tl.firstSeq === null || isFiniteNum(tl.firstSeq)) &&
    (tl.open === null || isFiniteNum(tl.open)) &&
    (tl.context === null || isFiniteNum(tl.context)) &&
    isBool(tl.loaded) &&
    isBool(tl.hasMore) &&
    isBool(tl.loadingMore) &&
    isBool(tl.loadEarlierFailed) &&
    isBool(tl.userPending) &&
    isBool(tl.hasUsage) &&
    isBool(tl.statsAuthoritative) &&
    isValidUsage(tl.totalUsage) &&
    (tl.lastUser === null ||
      (isRecord(tl.lastUser) && isStr(tl.lastUser.text) && isValidImages(tl.lastUser.images)))
  );
}

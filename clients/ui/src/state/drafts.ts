// 按 Hub 隔离的草稿暂存与新建草稿保护（纯文字防抖落盘至 localStorage，不上传、不跨 Hub 混用）。

import type { AgentModelSelection } from "./modelPrefs";
import type { Draft, PermissionMode } from "./types";

export interface NewChatDraft {
  key: string;
  dir: string | null;
  noDir: boolean;
  selected?: AgentModelSelection;
  permission?: PermissionMode;
}

export interface HubDraftCache {
  drafts: Record<string, Draft>;
  newChat: NewChatDraft | null;
}

interface DraftSlice {
  hubId: string | null;
  hubs: ReadonlyArray<{ hubId: string }>;
  drafts: Record<string, Draft>;
  newChat: NewChatDraft | null;
  hubDrafts: Record<string, HubDraftCache>;
}

type DraftPatch = Partial<Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts">>;
type NewChatOpts = { dir?: string | null; noDir?: boolean; initialDraft?: string };

export const EMPTY_DRAFT: Draft = { text: "", images: [] };

const draftSendKeys = new WeakMap<Draft, string>();

/** 读取挂在草稿快照引用上的重试幂等键（未绑定时返回 undefined）。 */
export function readDraftSendKey(draft: Draft | undefined | null): string | undefined {
  return draft ? draftSendKeys.get(draft) : undefined;
}

/** 为草稿快照绑定发送幂等键（仅与当前不可变对象关联，用户编辑产生新对象时自动失效）。 */
export function attachDraftSendKey(draft: Draft, key: string): Draft {
  draftSendKeys.set(draft, key);
  return draft;
}

const hasDraft = (draft: Draft | undefined | null): draft is Draft =>
  Boolean(draft && (draft.text.length > 0 || draft.images.length > 0));

function mergeDrafts(first: Draft, second: Draft | undefined, maxImages?: number): Draft {
  const hasSecond = hasDraft(second);
  const images = hasSecond ? [...first.images, ...second.images] : first.images;
  const text =
    hasSecond && first.text.trim() && second.text.trim()
      ? `${first.text}\n${second.text}`
      : first.text.trim()
        ? first.text
        : second?.text || first.text || "";
  const sliced = maxImages ? images.slice(0, maxImages) : images;
  const merged: Draft = { text, images: sliced };
  // 仅当未拼入新草稿且图片未被截断时延续原幂等键；内容发生变化必须换新键。
  const key =
    !hasSecond && sliced.length === first.images.length ? draftSendKeys.get(first) : undefined;
  if (key) draftSendKeys.set(merged, key);
  return merged;
}

function pruneDrafts(drafts: Record<string, Draft>): Record<string, Draft> {
  const next: Record<string, Draft> = {};
  for (const [id, draft] of Object.entries(drafts)) {
    if (hasDraft(draft)) next[id] = draft;
  }
  return next;
}

function removeHubCache(
  hubDrafts: Record<string, HubDraftCache>,
  hubId: string,
): Record<string, HubDraftCache> {
  if (!(hubId in hubDrafts)) return hubDrafts;
  const { [hubId]: _removed, ...rest } = hubDrafts;
  return rest;
}

/** 显式移除已配对 Hub 的草稿缓存并同步清理对应 localStorage 分桶，防重绑复活旧草稿。 */
export function dropHubDrafts(
  hubDrafts: Record<string, HubDraftCache>,
  hubId: string,
): Record<string, HubDraftCache> {
  clearPersistedDraftsForHub(hubId);
  return removeHubCache(hubDrafts, hubId);
}

function setHubCache(
  hubDrafts: Record<string, HubDraftCache>,
  hubId: string,
  cache: HubDraftCache,
): Record<string, HubDraftCache> {
  return Object.keys(cache.drafts).length === 0 && !cache.newChat
    ? removeHubCache(hubDrafts, hubId)
    : { ...hubDrafts, [hubId]: cache };
}

function clearStashedKey(
  hubDrafts: Record<string, HubDraftCache>,
  hubId: string | null,
  key: string,
): Record<string, HubDraftCache> {
  const cache = hubId ? hubDrafts[hubId] : undefined;
  return cache?.newChat?.key === key
    ? setHubCache(hubDrafts, hubId!, { ...cache, newChat: null })
    : hubDrafts;
}

/** 切离新建页到同 Hub 已有会话或通知目标时，仅暂存非空的新建草稿元信息。 */
export function stashCurrentNewChat(
  s: Pick<DraftSlice, "hubId" | "drafts" | "newChat" | "hubDrafts">,
): DraftPatch {
  if (!s.newChat) return {};
  const { key } = s.newChat;
  if (!s.hubId || !hasDraft(s.drafts[key])) {
    if (s.hubId) persistHubDraft(s.hubId, key, "");
    if (!(key in s.drafts)) return {};
    const { [key]: _empty, ...drafts } = s.drafts;
    return { drafts };
  }
  const prev = s.hubDrafts[s.hubId];
  let drafts = s.drafts;
  if (prev?.newChat && prev.newChat.key !== key && prev.newChat.key in drafts) {
    persistHubDraft(s.hubId, prev.newChat.key, "");
    const { [prev.newChat.key]: _stale, ...rest } = drafts;
    drafts = rest;
  }
  return {
    drafts,
    hubDrafts: setHubCache(s.hubDrafts, s.hubId, {
      drafts: prev?.drafts ?? {},
      newChat: s.newChat,
    }),
  };
}

const matchesNewChat = (e: NewChatDraft, o: NewChatOpts, dir: string | null, noDir: boolean) =>
  !o.initialDraft &&
  ((o.dir === undefined && o.noDir === undefined) || (e.dir === dir && e.noDir === noDir));

/** 打开新建页时优先恢复当前或暂存的未发新建草稿，否则创建新 key 并保护已有非空草稿。 */
export function prepareNewChatState(
  s: Pick<DraftSlice, "hubId" | "drafts" | "newChat" | "hubDrafts">,
  options: NewChatOpts,
  dir: string | null,
  noDir: boolean,
  makeKey: () => string,
): DraftPatch {
  if (s.newChat && matchesNewChat(s.newChat, options, dir, noDir)) return {};
  const stashed = s.hubId ? (s.hubDrafts[s.hubId]?.newChat ?? null) : null;
  if (stashed && hasDraft(s.drafts[stashed.key]) && matchesNewChat(stashed, options, dir, noDir)) {
    return { newChat: stashed, hubDrafts: clearStashedKey(s.hubDrafts, s.hubId, stashed.key) };
  }
  const prev = stashCurrentNewChat(s);
  const key = makeKey();
  if (options.initialDraft && s.hubId) {
    persistHubDraft(s.hubId, key, options.initialDraft);
  }
  const drafts = options.initialDraft
    ? { ...(prev.drafts ?? s.drafts), [key]: { text: options.initialDraft, images: [] } }
    : prev.drafts;
  return {
    ...(prev.hubDrafts ? { hubDrafts: prev.hubDrafts } : {}),
    newChat: { key, dir, noDir },
    ...(drafts ? { drafts } : {}),
  };
}

/** 切换 Hub 时按 Hub 隔离保存旧主机非空草稿并恢复目标主机草稿，保持快照引用不变。 */
export function switchHubDrafts(
  s: Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts">,
  prevHubId: string | null,
  nextHubId: string | null,
): Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts"> {
  let hubDrafts = s.hubDrafts;
  if (prevHubId) {
    const saved = pruneDrafts(s.drafts);
    const prevNew = hubDrafts[prevHubId]?.newChat ?? null;
    const savedNewChat =
      s.newChat && hasDraft(saved[s.newChat.key])
        ? s.newChat
        : prevNew && hasDraft(saved[prevNew.key])
          ? prevNew
          : null;
    if (prevNew && savedNewChat && prevNew.key !== savedNewChat.key) {
      delete saved[prevNew.key];
    }
    hubDrafts = setHubCache(hubDrafts, prevHubId, { drafts: saved, newChat: savedNewChat });
  }
  if (!nextHubId) return { drafts: {}, newChat: null, hubDrafts };
  const target = hubDrafts[nextHubId];
  const drafts = target ? pruneDrafts(target.drafts) : {};
  const restoredNewChat =
    target?.newChat && hasDraft(drafts[target.newChat.key]) ? target.newChat : null;
  hubDrafts = setHubCache(hubDrafts, nextHubId, { drafts: {}, newChat: restoredNewChat });
  return { drafts, newChat: null, hubDrafts };
}

/** 按归属 Hub 更新草稿（当前 Hub 写 live drafts，后台已配对 Hub 写 hubDrafts，已移除 Hub 忽略）。 */
function patchTargetHub(
  s: DraftSlice,
  targetHubId: string | null,
  edit: (
    drafts: Record<string, Draft>,
    isCurrent: boolean,
    cache?: HubDraftCache,
  ) => { drafts: Record<string, Draft>; clearKey?: string } | null,
): DraftPatch {
  if (s.hubId === targetHubId) {
    const res = edit(s.drafts, true, targetHubId ? s.hubDrafts[targetHubId] : undefined);
    if (!res) return {};
    return {
      drafts: res.drafts,
      ...(res.clearKey
        ? { hubDrafts: clearStashedKey(s.hubDrafts, targetHubId, res.clearKey) }
        : {}),
    };
  }
  if (!targetHubId || !s.hubs.some((h) => h.hubId === targetHubId)) return {};
  const cache = s.hubDrafts[targetHubId];
  const res = edit(cache?.drafts ?? {}, false, cache);
  if (!res) return {};
  const newChat =
    res.clearKey && cache?.newChat?.key === res.clearKey ? null : (cache?.newChat ?? null);
  return { hubDrafts: setHubCache(s.hubDrafts, targetHubId, { drafts: res.drafts, newChat }) };
}

/** 乐观发送前按不可变草稿快照引用精确清空一次，重输同文案或跨主机同名会话绝不误清。 */
export function clearSentDraft(
  s: DraftSlice,
  targetHubId: string | null,
  sessionId: string,
  expected: Draft,
): DraftPatch {
  return patchTargetHub(s, targetHubId, (drafts, isCurrent) => {
    if (drafts[sessionId] !== expected) return null;
    persistHubDraft(targetHubId, sessionId, "");
    if (isCurrent) return { drafts: { ...drafts, [sessionId]: { text: "", images: [] } } };
    const { [sessionId]: _done, ...rest } = drafts;
    return { drafts: rest };
  });
}

/** 剥离已提交首句前缀与原图引用，兜底确保新建会话迁移草稿时绝不残留已发内容。 */
function stripSentDraftPrefix(latest: Draft, sent: Draft): Draft {
  let text = latest.text;
  if (sent.text && text.startsWith(sent.text)) {
    text = text.slice(sent.text.length).replace(/^\r?\n/, "");
  }
  const sentImgs = new Set(sent.images);
  const images = latest.images.filter((img) => !sentImgs.has(img));
  return { text, images };
}

/** 建会话成功后迁出新建草稿 key；切离原 Hub 时将未发内容留在该 Hub 新会话而不自动补发。 */
export function commitCreatedNewChatDraft(
  s: DraftSlice,
  targetHubId: string | null,
  key: string,
  sessionId: string,
  sentDraft: Draft,
  keepUnsentDraft: boolean,
  wasCleared = false,
): DraftPatch {
  return patchTargetHub(s, targetHubId, (drafts, isCurrent, cache) => {
    const latest = drafts[key];
    const hasKey =
      wasCleared ||
      hasDraft(latest) ||
      (isCurrent && s.newChat?.key === key) ||
      cache?.newChat?.key === key;
    if (keepUnsentDraft && !hasKey) return null;
    const next = { ...drafts };
    delete next[key];
    persistHubDraft(targetHubId, key, "");
    if (keepUnsentDraft) {
      const unsent = wasCleared
        ? mergeDrafts(sentDraft, latest)
        : hasDraft(latest)
          ? latest
          : sentDraft;
      const merged = mergeDrafts(unsent, next[sessionId]);
      next[sessionId] = merged;
      persistHubDraft(targetHubId, sessionId, merged.text);
    } else if (latest && latest !== sentDraft) {
      const remaining = wasCleared ? latest : stripSentDraftPrefix(latest, sentDraft);
      if (hasDraft(remaining)) {
        const merged = mergeDrafts(remaining, next[sessionId]);
        next[sessionId] = merged;
        persistHubDraft(targetHubId, sessionId, merged.text);
      }
    }
    return { drafts: next, clearKey: key };
  });
}

/** 建会话失败时无损回填乐观清空的新建草稿；若中途已切离新建页则同步恢复新建草稿元信息。 */
export function restoreFailedNewChatDraft(
  s: DraftSlice,
  targetHubId: string | null,
  savedNewChat: NewChatDraft,
  draft: Draft,
): DraftPatch {
  const key = savedNewChat.key;
  if (s.hubId === targetHubId) {
    const merged = mergeDrafts(draft, s.drafts[key]);
    persistHubDraft(targetHubId, key, merged.text);
    const drafts = { ...s.drafts, [key]: merged };
    if (s.newChat?.key === key || !targetHubId) return { drafts };
    const prev = s.hubDrafts[targetHubId];
    if (prev?.newChat && hasDraft(drafts[prev.newChat.key])) return { drafts };
    return {
      drafts,
      hubDrafts: setHubCache(s.hubDrafts, targetHubId, {
        drafts: prev?.drafts ?? {},
        newChat: savedNewChat,
      }),
    };
  }
  if (!targetHubId || !s.hubs.some((h) => h.hubId === targetHubId)) return {};
  const cache = s.hubDrafts[targetHubId];
  const merged = mergeDrafts(draft, cache?.drafts[key]);
  persistHubDraft(targetHubId, key, merged.text);
  const drafts = { ...(cache?.drafts ?? {}), [key]: merged };
  const newChat =
    cache?.newChat && hasDraft(drafts[cache.newChat.key]) ? cache.newChat : savedNewChat;
  return { hubDrafts: setHubCache(s.hubDrafts, targetHubId, { drafts, newChat }) };
}

/** 将发送失败或排队撤回的内容前置还原到归属 Hub 的目标会话；已移除的 Hub 不再复活。 */
export function prependHubDraft(
  s: DraftSlice,
  targetHubId: string | null,
  sessionId: string,
  draft: Draft,
  maxImages?: number,
): DraftPatch {
  return patchTargetHub(s, targetHubId, (drafts) => {
    const merged = mergeDrafts(draft, drafts[sessionId], maxImages);
    persistHubDraft(targetHubId, sessionId, merged.text);
    return { drafts: { ...drafts, [sessionId]: merged } };
  });
}

// ── 按 Hub 分桶的草稿文本持久化（仅存文字、有容量/条目上限与异常兜底，防刷新丢失与跨 Hub 串草稿）──

const DRAFTS_STORAGE_KEY = "meshagent:drafts:v1";
const PERSIST_DEBOUNCE_MS = 150;
const MAX_PERSISTED_HUBS = 10;
const MAX_PERSISTED_SESSIONS_PER_HUB = 30;
const MAX_PERSISTED_TEXT_CHARS = 64_000;
const MAX_PERSISTED_TOTAL_CHARS = 400_000;

interface PersistedDraftEntry {
  text: string;
  updatedAt: number;
}

type PersistedHubBuckets = Record<string, Record<string, PersistedDraftEntry>>;

let cachedBuckets: PersistedHubBuckets | null = null;
let lastRawStorage: string | null = null;
let lastFlushAt = 0;
let persistTimer: ReturnType<typeof setTimeout> | null = null;
let unloadBound = false;

function safeGetStorage(): string | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage.getItem(DRAFTS_STORAGE_KEY);
  } catch {
    return null;
  }
}

function parsePersistedBuckets(raw: string | null): PersistedHubBuckets {
  if (!raw) return {};
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return {};
    const out: PersistedHubBuckets = {};
    for (const [hub, sessions] of Object.entries(parsed as Record<string, unknown>)) {
      if (!sessions || typeof sessions !== "object") continue;
      const bucket: Record<string, PersistedDraftEntry> = {};
      for (const [sid, entry] of Object.entries(sessions as Record<string, unknown>)) {
        if (!entry || typeof entry !== "object") continue;
        const e = entry as Record<string, unknown>;
        if (typeof e.text === "string" && e.text.length > 0) {
          bucket[sid] = {
            text: e.text.slice(0, MAX_PERSISTED_TEXT_CHARS),
            updatedAt: typeof e.updatedAt === "number" ? e.updatedAt : 0,
          };
        }
      }
      if (Object.keys(bucket).length > 0) out[hub] = bucket;
    }
    return out;
  } catch {
    return {};
  }
}

function getPersistedBuckets(): PersistedHubBuckets {
  const raw = safeGetStorage();
  // 若外部（如测试清理）改写了 localStorage，重新水合镜像避免读到陈旧数据。
  if (cachedBuckets !== null && raw === lastRawStorage) return cachedBuckets;
  if (persistTimer !== null) {
    clearTimeout(persistTimer);
    persistTimer = null;
  }
  cachedBuckets = parsePersistedBuckets(raw);
  lastRawStorage = raw;
  return cachedBuckets;
}

function pruneBuckets(buckets: PersistedHubBuckets): PersistedHubBuckets {
  // 1) 每个 Hub 限制最多条目数，优先淘汰最久未更新的草稿。
  const hubStats: Array<{ hub: string; latest: number }> = [];
  for (const [hub, sessions] of Object.entries(buckets)) {
    const entries = Object.entries(sessions).sort((a, b) => b[1].updatedAt - a[1].updatedAt);
    const kept = entries.slice(0, MAX_PERSISTED_SESSIONS_PER_HUB);
    if (kept.length === 0) {
      delete buckets[hub];
      continue;
    }
    buckets[hub] = Object.fromEntries(kept);
    hubStats.push({ hub, latest: kept[0]?.[1].updatedAt ?? 0 });
  }
  // 2) 限制最多 Hub 分桶数。
  if (hubStats.length > MAX_PERSISTED_HUBS) {
    hubStats.sort((a, b) => b.latest - a.latest);
    for (const drop of hubStats.slice(MAX_PERSISTED_HUBS)) {
      delete buckets[drop.hub];
    }
  }
  // 3) 总字符预算封顶，超额时按全局时间从旧到新剔除。
  let total = 0;
  const all: Array<{ hub: string; sid: string; updatedAt: number; len: number }> = [];
  for (const [hub, sessions] of Object.entries(buckets)) {
    for (const [sid, entry] of Object.entries(sessions)) {
      total += entry.text.length;
      all.push({ hub, sid, updatedAt: entry.updatedAt, len: entry.text.length });
    }
  }
  if (total > MAX_PERSISTED_TOTAL_CHARS) {
    all.sort((a, b) => a.updatedAt - b.updatedAt);
    for (const item of all) {
      if (total <= MAX_PERSISTED_TOTAL_CHARS) break;
      const bucket = buckets[item.hub];
      if (!bucket) continue;
      delete bucket[item.sid];
      total -= item.len;
      if (Object.keys(bucket).length === 0) delete buckets[item.hub];
    }
  }
  return buckets;
}

function writePersistedBuckets(buckets: PersistedHubBuckets): void {
  if (typeof window === "undefined") return;
  try {
    const pruned = pruneBuckets(buckets);
    cachedBuckets = pruned;
    lastFlushAt = Date.now();
    if (Object.keys(pruned).length === 0) {
      window.localStorage.removeItem(DRAFTS_STORAGE_KEY);
      lastRawStorage = null;
      return;
    }
    const serialized = JSON.stringify(pruned);
    window.localStorage.setItem(DRAFTS_STORAGE_KEY, serialized);
    lastRawStorage = serialized;
  } catch {
    // 浏览器配额超限或隐私模式禁写时静默降级为纯内存态。
  }
}

/** 立即刷空防抖合并队列，将最新内存镜像写入 localStorage。 */
export function flushPersistedDrafts(): void {
  if (persistTimer !== null) {
    clearTimeout(persistTimer);
    persistTimer = null;
  }
  if (!cachedBuckets) return;
  if (safeGetStorage() !== lastRawStorage) {
    cachedBuckets = null;
    lastRawStorage = safeGetStorage();
    return;
  }
  writePersistedBuckets(cachedBuckets);
}

function schedulePersistFlush(): void {
  if (typeof window === "undefined") return;
  if (!unloadBound) {
    unloadBound = true;
    const onUnload = () => flushPersistedDrafts();
    window.addEventListener("pagehide", onUnload);
    window.addEventListener("beforeunload", onUnload);
  }
  const now = Date.now();
  // 首写或超过节流间隔时立即前缘落盘，窗口内连写合并为单次尾缘整包序列化。
  if (
    persistTimer === null &&
    (lastRawStorage === null || now - lastFlushAt >= PERSIST_DEBOUNCE_MS)
  ) {
    if (cachedBuckets) writePersistedBuckets(cachedBuckets);
    return;
  }
  if (persistTimer !== null) clearTimeout(persistTimer);
  persistTimer = setTimeout(() => {
    persistTimer = null;
    flushPersistedDrafts();
  }, PERSIST_DEBOUNCE_MS);
}

/** 按 Hub 持久化单条会话文字草稿（内存镜像立即可读，防抖合并整包落盘）；空文本清理对应条目。 */
export function persistHubDraft(hubId: string | null, sessionId: string, text: string): void {
  if (!hubId || !sessionId) return;
  const buckets = getPersistedBuckets();
  if (!text) {
    const bucket = buckets[hubId];
    if (!bucket || !(sessionId in bucket)) return;
    delete bucket[sessionId];
    if (Object.keys(bucket).length === 0) delete buckets[hubId];
    schedulePersistFlush();
    return;
  }
  const bucket = buckets[hubId] ?? {};
  bucket[sessionId] = {
    text: text.slice(0, MAX_PERSISTED_TEXT_CHARS),
    updatedAt: Date.now(),
  };
  buckets[hubId] = bucket;
  schedulePersistFlush();
}

/** 读取指定 Hub + 会话的已持久化文字草稿（缺失或异常返回空串）。 */
export function loadPersistedHubDraft(hubId: string | null, sessionId: string): string {
  if (!hubId || !sessionId) return "";
  return getPersistedBuckets()[hubId]?.[sessionId]?.text ?? "";
}

/** 清理指定 Hub 的全部持久化草稿分桶并立即同步落盘，防删除后刷新复活。 */
export function clearPersistedDraftsForHub(hubId: string): void {
  if (!hubId) return;
  const buckets = getPersistedBuckets();
  if (persistTimer !== null) {
    clearTimeout(persistTimer);
    persistTimer = null;
  }
  if (!(hubId in buckets)) return;
  delete buckets[hubId];
  writePersistedBuckets(buckets);
}

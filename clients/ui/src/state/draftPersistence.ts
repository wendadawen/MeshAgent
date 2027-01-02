// 按 Hub 分桶的草稿文字与新建会话选项持久化：有容量与条目上限，配额不足时降级。

import { sliceUtf16Safe } from "../lib/format";
import { isSafeKey, nullRecord, ownGet } from "../lib/utils";
import {
  createBoundedRecordStore,
  parseLocalRecord,
  readLocalRawResult,
  sanitizeUpdatedAt,
  writeLocalJson,
  type TimedEntry,
} from "./boundedStorage";
import { clearDraftImages } from "./draftImages";
import type { Draft, NewChatDraft } from "./types";

const DRAFTS_STORAGE_KEY = "meshagent:drafts:v1";
const PERSIST_DEBOUNCE_MS = 150;
const MAX_PERSISTED_HUBS = 10;
const MAX_PERSISTED_SESSIONS_PER_HUB = 30;
const MAX_PERSISTED_TEXT_CHARS = 64_000;
const MAX_PERSISTED_TOTAL_CHARS = 400_000;

type PersistedDraft = Omit<Draft, "images">;
interface PersistedDraftEntry extends PersistedDraft {
  updatedAt: number;
}
type PersistedHubBuckets = Record<string, Record<string, PersistedDraftEntry>>;

const entryKey = (hub: string, sid: string) => JSON.stringify([hub, sid]);

function parseKey(key: string): [string, string] | null {
  try {
    const parsed: unknown = JSON.parse(key);
    if (
      Array.isArray(parsed) &&
      parsed.length === 2 &&
      typeof parsed[0] === "string" &&
      typeof parsed[1] === "string" &&
      isSafeKey(parsed[0]) &&
      isSafeKey(parsed[1])
    ) {
      return [parsed[0], parsed[1]];
    }
  } catch {
    // 忽略损坏键
  }
  return null;
}

function parseRaw(raw: string | null): Map<string, TimedEntry<PersistedDraft>> {
  const out = new Map<string, TimedEntry<PersistedDraft>>();
  const parsed = parseLocalRecord(raw);
  if (!parsed) return out;
  for (const [hub, sessions] of Object.entries(parsed)) {
    if (!isSafeKey(hub) || !sessions || typeof sessions !== "object" || Array.isArray(sessions)) {
      continue;
    }
    for (const [sid, entry] of Object.entries(sessions as Record<string, unknown>)) {
      if (!isSafeKey(sid) || !entry || typeof entry !== "object" || Array.isArray(entry)) continue;
      const e = entry as Record<string, unknown>;
      if (typeof e.text !== "string") continue;
      const text = sliceUtf16Safe(e.text, MAX_PERSISTED_TEXT_CHARS);
      const unsent = e.unsent as Draft["unsent"];
      const value = { text, ...(unsent && text.length >= unsent.chars ? { unsent } : {}) };
      // 只发图片的消息没有文字，发送键仍要留住。
      if (!text && !value.unsent) continue;
      out.set(entryKey(hub, sid), { value, updatedAt: sanitizeUpdatedAt(e.updatedAt) });
    }
  }
  return out;
}

function serialize(map: Map<string, TimedEntry<PersistedDraft>>): PersistedHubBuckets | null {
  const buckets = nullRecord<Record<string, PersistedDraftEntry>>();
  for (const [key, entry] of map) {
    const pair = parseKey(key);
    if (!pair) continue;
    const [hub, sid] = pair;
    const bucket = buckets[hub] ?? (buckets[hub] = nullRecord<PersistedDraftEntry>());
    bucket[sid] = { ...entry.value, updatedAt: entry.updatedAt };
  }
  return Object.keys(buckets).length > 0 ? buckets : null;
}

function prune(map: Map<string, TimedEntry<PersistedDraft>>, priorityKey?: string): void {
  const byHub = new Map<string, Array<{ key: string; entry: TimedEntry<PersistedDraft> }>>();
  for (const [key, entry] of map) {
    const pair = parseKey(key);
    if (!pair) {
      map.delete(key);
      continue;
    }
    const list = byHub.get(pair[0]) ?? [];
    list.push({ key, entry });
    byHub.set(pair[0], list);
  }
  const hubStats: Array<{ hub: string; latest: number; keys: string[] }> = [];
  for (const [hub, list] of byHub) {
    list.sort((a, b) => {
      const ap = a.key === priorityKey ? 1 : 0;
      const bp = b.key === priorityKey ? 1 : 0;
      if (ap !== bp) return bp - ap;
      return b.entry.updatedAt - a.entry.updatedAt;
    });
    for (const drop of list.slice(MAX_PERSISTED_SESSIONS_PER_HUB)) map.delete(drop.key);
    const kept = list.slice(0, MAX_PERSISTED_SESSIONS_PER_HUB);
    hubStats.push({
      hub,
      latest: kept[0]?.entry.updatedAt ?? 0,
      keys: kept.map((item) => item.key),
    });
  }
  if (hubStats.length > MAX_PERSISTED_HUBS) {
    hubStats.sort((a, b) => b.latest - a.latest);
    for (const drop of hubStats.slice(MAX_PERSISTED_HUBS)) {
      for (const k of drop.keys) map.delete(k);
    }
  }
  let total = 0;
  const all: Array<{ key: string; updatedAt: number; len: number; protected: boolean }> = [];
  for (const [key, entry] of map) {
    total += entry.value.text.length;
    all.push({
      key,
      updatedAt: entry.updatedAt,
      len: entry.value.text.length,
      protected: key === priorityKey,
    });
  }
  if (total > MAX_PERSISTED_TOTAL_CHARS) {
    all.sort((a, b) =>
      a.protected !== b.protected ? (a.protected ? 1 : -1) : a.updatedAt - b.updatedAt,
    );
    for (const item of all) {
      if (total <= MAX_PERSISTED_TOTAL_CHARS) break;
      map.delete(item.key);
      total -= item.len;
    }
  }
}

const store = createBoundedRecordStore<PersistedDraft>({
  storageKey: DRAFTS_STORAGE_KEY,
  debounceMs: PERSIST_DEBOUNCE_MS,
  leadingFlush: true,
  parseRaw,
  serialize,
  prune,
  shrinkSingle(value, attempt) {
    const limit = Math.floor(value.text.length / 2 ** attempt);
    if (limit < 1) return null;
    const text = sliceUtf16Safe(value.text, limit);
    return text ? { text } : null;
  },
});

/** 立即写出防抖中的草稿文字。 */
export const flushPersistedDrafts = (): void => store.flush();

export function persistDraftText(hubId: string, sessionId: string, draft: Draft | undefined): void {
  if (!isSafeKey(hubId) || !isSafeKey(sessionId)) return;
  const key = entryKey(hubId, sessionId);
  const text = sliceUtf16Safe(draft?.text ?? "", MAX_PERSISTED_TEXT_CHARS);
  if (!text && !draft?.unsent) store.delete(key);
  else store.set(key, { text, ...(draft?.unsent ? { unsent: draft.unsent } : {}) });
}

/** 读出各 Hub 落盘的草稿文字；图片另存在 IndexedDB。 */
export function loadPersistedDrafts(): Record<string, Record<string, Draft>> {
  const hubs = nullRecord<Record<string, Draft>>();
  for (const [key, value] of store.entries()) {
    const pair = parseKey(key);
    if (!pair) continue;
    const drafts = (hubs[pair[0]] ??= nullRecord<Draft>());
    drafts[pair[1]] = { ...value, images: [] };
  }
  return hubs;
}

const NEW_CHAT_STORAGE_KEY = "meshagent:new_chat:v1";

/** 各 Hub 新建会话页已选的目录、模型与权限。 */
function readNewChats(): Record<string, unknown> {
  const read = readLocalRawResult(NEW_CHAT_STORAGE_KEY);
  return (read.ok && parseLocalRecord(read.value)) || {};
}

export function saveNewChat(hubId: string, draft: NewChatDraft): void {
  writeLocalJson(NEW_CHAT_STORAGE_KEY, { ...readNewChats(), [hubId]: draft });
}

export const loadNewChat = (hubId: string) =>
  ownGet(readNewChats() as Record<string, NewChatDraft>, hubId);

export function clearPersistedDraftsForHub(hubId: string): void {
  store.deleteWhere((key) => parseKey(key)?.[0] === hubId, true);
  const { [hubId]: _removed, ...rest } = readNewChats();
  writeLocalJson(NEW_CHAT_STORAGE_KEY, rest);
  clearDraftImages(hubId);
}

/** 仅供测试清理内存脏态与持久化存储，避免用例间残留未刷盘草稿串扰。 */
export const resetPersistedDraftsForTest = (): void => store.resetForTest();

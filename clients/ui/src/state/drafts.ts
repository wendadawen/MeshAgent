// 仅存本 Link 内存的按 Hub 草稿暂存与新建草稿保护（不落盘、不上传、不跨 Hub 混用）。

import type { Draft, ImageAttachment } from "./types";

export interface NewChatDraft {
  key: string;
  dir: string | null;
  noDir: boolean;
}

export interface HubDraftCache {
  drafts: Record<string, Draft>;
  newChat: NewChatDraft | null;
}

export interface DraftSlice {
  hubId: string | null;
  hubs: ReadonlyArray<{ hubId: string }>;
  drafts: Record<string, Draft>;
  newChat: NewChatDraft | null;
  hubDrafts: Record<string, HubDraftCache>;
}

export const EMPTY_DRAFT: Draft = { text: "", images: [] };

export function cloneDraft(draft: Draft): Draft {
  return { text: draft.text, images: [...draft.images] };
}

export function hasDraftContent(draft: Draft | undefined | null): draft is Draft {
  return Boolean(draft && (draft.text.length > 0 || draft.images.length > 0));
}

function sameImages(a: readonly ImageAttachment[], b: readonly ImageAttachment[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  return a.every(
    (item, i) =>
      item.name === b[i]?.name &&
      item.mime_type === b[i]?.mime_type &&
      item.data_base64 === b[i]?.data_base64,
  );
}

function sameDraft(a: Draft | undefined | null, b: Draft): boolean {
  return Boolean(a && a.text === b.text && sameImages(a.images, b.images));
}

function mergeDrafts(first: Draft, second: Draft | undefined): Draft {
  if (!hasDraftContent(second)) return cloneDraft(first);
  return {
    text: [first.text, second.text].filter(Boolean).join("\n"),
    images: [...first.images, ...second.images],
  };
}

function pruneEmptyDrafts(drafts: Record<string, Draft>): Record<string, Draft> {
  const next: Record<string, Draft> = {};
  for (const [id, draft] of Object.entries(drafts)) {
    if (hasDraftContent(draft)) next[id] = cloneDraft(draft);
  }
  return next;
}

function setHubCache(
  hubDrafts: Record<string, HubDraftCache>,
  hubId: string,
  cache: HubDraftCache,
): Record<string, HubDraftCache> {
  if (Object.keys(cache.drafts).length === 0 && !cache.newChat) {
    return dropHubDrafts(hubDrafts, hubId);
  }
  return { ...hubDrafts, [hubId]: cache };
}

function clearStashedKey(
  hubDrafts: Record<string, HubDraftCache>,
  hubId: string | null,
  key: string,
): Record<string, HubDraftCache> {
  if (!hubId) return hubDrafts;
  const cache = hubDrafts[hubId];
  if (!cache || cache.newChat?.key !== key) return hubDrafts;
  return setHubCache(hubDrafts, hubId, { ...cache, newChat: null });
}

export function dropHubDrafts(
  hubDrafts: Record<string, HubDraftCache>,
  hubId: string,
): Record<string, HubDraftCache> {
  if (!(hubId in hubDrafts)) return hubDrafts;
  const { [hubId]: _removed, ...rest } = hubDrafts;
  return rest;
}

/** 切离新建页到同 Hub 已有会话或通知目标时，仅暂存非空的新建草稿元信息。 */
export function stashCurrentNewChat(
  s: Pick<DraftSlice, "hubId" | "drafts" | "newChat" | "hubDrafts">,
): Partial<Pick<DraftSlice, "drafts" | "hubDrafts">> {
  if (!s.newChat) return {};
  const { key } = s.newChat;
  const draft = s.drafts[key];
  if (!s.hubId || !hasDraftContent(draft)) {
    if (!(key in s.drafts)) return {};
    const { [key]: _empty, ...restDrafts } = s.drafts;
    return { drafts: restDrafts };
  }
  const prev = s.hubDrafts[s.hubId];
  let drafts = s.drafts;
  if (prev?.newChat && prev.newChat.key !== key && prev.newChat.key in drafts) {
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

function matchesNewChatOptions(
  entry: NewChatDraft,
  options: { dir?: string | null; noDir?: boolean; initialDraft?: string },
  dir: string | null,
  noDir: boolean,
): boolean {
  if (options.initialDraft) return false;
  if (options.dir === undefined && options.noDir === undefined) return true;
  return entry.dir === dir && entry.noDir === noDir;
}

/** 打开新建页时优先恢复当前或暂存的未发新建草稿，否则创建新 key 并保护已有非空草稿。 */
export function prepareNewChatState(
  s: Pick<DraftSlice, "hubId" | "drafts" | "newChat" | "hubDrafts">,
  options: { dir?: string | null; noDir?: boolean; initialDraft?: string },
  dir: string | null,
  noDir: boolean,
  makeKey: () => string,
): Partial<Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts">> {
  if (s.newChat && matchesNewChatOptions(s.newChat, options, dir, noDir)) {
    return {};
  }
  const stashed = s.hubId ? (s.hubDrafts[s.hubId]?.newChat ?? null) : null;
  if (
    stashed &&
    hasDraftContent(s.drafts[stashed.key]) &&
    matchesNewChatOptions(stashed, options, dir, noDir)
  ) {
    return {
      newChat: stashed,
      hubDrafts: clearStashedKey(s.hubDrafts, s.hubId, stashed.key),
    };
  }
  const stashedPrev = stashCurrentNewChat(s);
  const key = makeKey();
  const baseDrafts = stashedPrev.drafts ?? s.drafts;
  return {
    ...(stashedPrev.hubDrafts ? { hubDrafts: stashedPrev.hubDrafts } : {}),
    newChat: { key, dir, noDir },
    ...(options.initialDraft
      ? { drafts: { ...baseDrafts, [key]: { text: options.initialDraft, images: [] } } }
      : stashedPrev.drafts
        ? { drafts: stashedPrev.drafts }
        : {}),
  };
}

/** 切换 Hub 时按 Hub 隔离保存旧主机非空草稿并恢复目标主机草稿，不跨 Hub 混用。 */
export function switchHubDrafts(
  s: Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts">,
  prevHubId: string | null,
  nextHubId: string | null,
): Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts"> {
  let hubDrafts = s.hubDrafts;
  if (prevHubId) {
    const savedDrafts = pruneEmptyDrafts(s.drafts);
    const prevStashed = hubDrafts[prevHubId]?.newChat ?? null;
    const savedNewChat =
      s.newChat && hasDraftContent(savedDrafts[s.newChat.key])
        ? s.newChat
        : prevStashed && hasDraftContent(savedDrafts[prevStashed.key])
          ? prevStashed
          : null;
    hubDrafts = setHubCache(hubDrafts, prevHubId, { drafts: savedDrafts, newChat: savedNewChat });
  }
  if (!nextHubId) {
    return { drafts: {}, newChat: null, hubDrafts };
  }
  const target = hubDrafts[nextHubId];
  const restoredDrafts = target ? pruneEmptyDrafts(target.drafts) : {};
  const restoredNewChat =
    target?.newChat && hasDraftContent(restoredDrafts[target.newChat.key]) ? target.newChat : null;
  hubDrafts = setHubCache(hubDrafts, nextHubId, { drafts: {}, newChat: restoredNewChat });
  return { drafts: restoredDrafts, newChat: null, hubDrafts };
}

/** 发送成功后仅清理归属原 Hub 且内容未改动的草稿，避免跨主机误清或切回复活。 */
export function clearSentDraft(
  s: DraftSlice,
  targetHubId: string | null,
  sessionId: string,
  text: string,
  images: readonly ImageAttachment[],
): Partial<Pick<DraftSlice, "drafts" | "hubDrafts">> {
  const sent: Draft = { text, images: [...images] };
  if (s.hubId === targetHubId) {
    if (!sameDraft(s.drafts[sessionId], sent)) return {};
    return { drafts: { ...s.drafts, [sessionId]: { text: "", images: [] } } };
  }
  if (!targetHubId) return {};
  const cache = s.hubDrafts[targetHubId];
  if (!cache || !sameDraft(cache.drafts[sessionId], sent)) return {};
  const { [sessionId]: _done, ...restDrafts } = cache.drafts;
  return { hubDrafts: setHubCache(s.hubDrafts, targetHubId, { ...cache, drafts: restDrafts }) };
}

/** 建会话成功后迁出新建草稿 key；若期间已切离原 Hub，则将未发内容留在该 Hub 新会话而不自动补发。 */
export function commitCreatedNewChatDraft(
  s: DraftSlice,
  targetHubId: string | null,
  key: string,
  sessionId: string,
  sentDraft: Draft,
  keepUnsentDraft: boolean,
): Partial<Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts">> {
  if (s.hubId === targetHubId) {
    const drafts = { ...s.drafts };
    const latest = drafts[key];
    const hasKey =
      hasDraftContent(latest) ||
      s.newChat?.key === key ||
      (targetHubId !== null && s.hubDrafts[targetHubId]?.newChat?.key === key);
    delete drafts[key];
    if (keepUnsentDraft) {
      if (!hasKey) return {};
      const carried = hasDraftContent(latest) ? latest : sentDraft;
      drafts[sessionId] = mergeDrafts(carried, drafts[sessionId]);
    } else if (latest && !sameDraft(latest, sentDraft)) {
      drafts[sessionId] = cloneDraft(latest);
    }
    return {
      drafts,
      hubDrafts: clearStashedKey(s.hubDrafts, targetHubId, key),
    };
  }
  if (!targetHubId || !s.hubs.some((h) => h.hubId === targetHubId)) return {};
  const cache = s.hubDrafts[targetHubId];
  if (!cache) return {};
  const nextDrafts = { ...cache.drafts };
  const latest = nextDrafts[key];
  const hasKey = hasDraftContent(latest) || cache.newChat?.key === key;
  delete nextDrafts[key];
  if (keepUnsentDraft) {
    if (!hasKey) return {};
    const carried = hasDraftContent(latest) ? latest : sentDraft;
    nextDrafts[sessionId] = mergeDrafts(carried, nextDrafts[sessionId]);
  } else if (latest && !sameDraft(latest, sentDraft)) {
    nextDrafts[sessionId] = cloneDraft(latest);
  }
  const nextNewChat = cache.newChat?.key === key ? null : cache.newChat;
  return {
    hubDrafts: setHubCache(s.hubDrafts, targetHubId, { drafts: nextDrafts, newChat: nextNewChat }),
  };
}

/** 建会话成功但首发失败时把原文留在该 Hub 真实会话里；已移除的 Hub 不再复活草稿。 */
export function restoreFailedSessionDraft(
  s: DraftSlice,
  targetHubId: string | null,
  sessionId: string,
  draft: Draft,
): Partial<Pick<DraftSlice, "drafts" | "hubDrafts">> {
  if (s.hubId === targetHubId) {
    return {
      drafts: { ...s.drafts, [sessionId]: mergeDrafts(draft, s.drafts[sessionId]) },
    };
  }
  if (!targetHubId || !s.hubs.some((h) => h.hubId === targetHubId)) return {};
  const cache = s.hubDrafts[targetHubId] ?? { drafts: {}, newChat: null };
  return {
    hubDrafts: setHubCache(s.hubDrafts, targetHubId, {
      ...cache,
      drafts: { ...cache.drafts, [sessionId]: mergeDrafts(draft, cache.drafts[sessionId]) },
    }),
  };
}

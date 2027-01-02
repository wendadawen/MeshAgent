// 按 Hub 隔离的草稿暂存与新建草稿保护（纯文字防抖落盘至 localStorage，不上传、不跨 Hub 混用）。

import { hasOwn, isSafeKey, ownGet } from "../lib/utils";
import { clearPersistedDraftsForHub, persistHubDraft } from "./draftPersistence";
import type { AgentModelSelection } from "./modelPrefs";
import type { Draft, ImageAttachment, PermissionMode, ProviderKind } from "./types";

export interface NewChatDraft {
  key: string;
  dir: string | null;
  noDir: boolean;
  selected?: AgentModelSelection;
  /** 按 provider 维度缓存本草稿页选过的模型与参数，切回原 provider 不丢失。 */
  selectedByProvider?: Partial<Record<ProviderKind, AgentModelSelection>>;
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

/** 读取新建草稿在指定 provider 下缓存的模型选择。 */
export function getNewChatProviderSelection(
  draft: NewChatDraft,
  provider: ProviderKind,
): AgentModelSelection | undefined {
  if (draft.selected?.provider === provider) return draft.selected;
  return ownGet(
    draft.selectedByProvider as Record<string, AgentModelSelection> | undefined,
    provider,
  );
}

/** 更新新建草稿并同步写入按 provider 维度的模型选择缓存，切回原 provider 不丢选项。 */
export function patchNewChatDraft(
  cur: NewChatDraft,
  patch: Partial<Omit<NewChatDraft, "key">>,
): NewChatDraft {
  const copySafe = (src: Partial<Record<ProviderKind, AgentModelSelection>> | undefined) => {
    const map = Object.create(null) as Partial<Record<ProviderKind, AgentModelSelection>>;
    if (!src) return map;
    for (const [k, v] of Object.entries(src)) {
      if (isSafeKey(k) && v) map[k as ProviderKind] = v;
    }
    return map;
  };
  let selectedByProvider = cur.selectedByProvider ? copySafe(cur.selectedByProvider) : undefined;
  if (patch.selectedByProvider) {
    selectedByProvider = Object.assign(
      copySafe(selectedByProvider),
      copySafe(patch.selectedByProvider),
    );
  }
  if (cur.selected && isSafeKey(cur.selected.provider)) {
    selectedByProvider = selectedByProvider ?? copySafe(undefined);
    if (!ownGet(selectedByProvider as Record<string, AgentModelSelection>, cur.selected.provider)) {
      selectedByProvider[cur.selected.provider] = cur.selected;
    }
  }
  if (patch.selected && isSafeKey(patch.selected.provider)) {
    selectedByProvider = selectedByProvider ?? copySafe(undefined);
    selectedByProvider[patch.selected.provider] = patch.selected;
  }
  return {
    ...cur,
    ...patch,
    ...(selectedByProvider ? { selectedByProvider } : {}),
  };
}

/** 修改草稿内容；开头仍是未确认的原文时保留其标记。 */
export function reviseDraft(
  cur: Draft | undefined,
  text: string,
  images: ImageAttachment[] = cur?.images ?? EMPTY_DRAFT.images,
): Draft {
  const unsent = cur?.unsent;
  const intact =
    unsent &&
    text.startsWith(unsent.text) &&
    images.length >= unsent.images &&
    cur.images.slice(0, unsent.images).every((img, i) => img === images[i]);
  return { text, images, ...(intact ? { unsent } : {}) };
}

/** 草稿仍是未确认的原文时返回其发送键，原样重发由 Hub 去重。 */
export function resendKeyOf(draft: Draft): string | undefined {
  const unsent = draft.unsent;
  return unsent && draft.text === unsent.text && draft.images.length === unsent.images
    ? unsent.key
    : undefined;
}

export const markUnsent = (draft: Draft, key: string): Draft => ({
  text: draft.text,
  images: draft.images,
  unsent: { key, text: draft.text, images: draft.images.length },
});

const hasDraft = (draft: Draft | undefined | null): draft is Draft =>
  Boolean(draft && (draft.text.length > 0 || draft.images.length > 0));

function mergeDrafts(first: Draft, second: Draft | undefined): Draft {
  if (!hasDraft(second)) return first;
  const text =
    first.text.trim() && second.text.trim()
      ? `${first.text}\n${second.text}`
      : first.text.trim()
        ? first.text
        : second.text || first.text;
  return reviseDraft(first, text, [...first.images, ...second.images]);
}

function pruneDrafts(drafts: Record<string, Draft>): Record<string, Draft> {
  const next = Object.create(null) as Record<string, Draft>;
  for (const [id, draft] of Object.entries(drafts)) {
    if (isSafeKey(id) && hasDraft(draft)) next[id] = draft;
  }
  return next;
}

function removeHubCache(
  hubDrafts: Record<string, HubDraftCache>,
  hubId: string,
): Record<string, HubDraftCache> {
  if (!hasOwn(hubDrafts, hubId)) return hubDrafts;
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
  if (!isSafeKey(hubId)) return hubDrafts;
  return Object.keys(cache.drafts).length === 0 && !cache.newChat
    ? removeHubCache(hubDrafts, hubId)
    : { ...hubDrafts, [hubId]: cache };
}

function clearStashedKey(
  hubDrafts: Record<string, HubDraftCache>,
  hubId: string | null,
  key: string,
): Record<string, HubDraftCache> {
  const cache = ownGet(hubDrafts, hubId);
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
  if (!s.hubId || !hasDraft(ownGet(s.drafts, key))) {
    if (s.hubId) persistHubDraft(s.hubId, key, "");
    if (!hasOwn(s.drafts, key)) return {};
    const { [key]: _empty, ...drafts } = s.drafts;
    return { drafts };
  }
  const prev = ownGet(s.hubDrafts, s.hubId);
  let drafts = s.drafts;
  if (prev?.newChat && prev.newChat.key !== key && hasOwn(drafts, prev.newChat.key)) {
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
  const stashed = ownGet(s.hubDrafts, s.hubId)?.newChat ?? null;
  if (
    stashed &&
    hasDraft(ownGet(s.drafts, stashed.key)) &&
    matchesNewChat(stashed, options, dir, noDir)
  ) {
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
  if (prevHubId === nextHubId) {
    return { drafts: s.drafts, newChat: s.newChat, hubDrafts: s.hubDrafts };
  }
  let hubDrafts = s.hubDrafts;
  if (prevHubId) {
    const saved = pruneDrafts(s.drafts);
    const prevNew = ownGet(hubDrafts, prevHubId)?.newChat ?? null;
    const savedNewChat =
      s.newChat && hasDraft(ownGet(saved, s.newChat.key))
        ? s.newChat
        : prevNew && hasDraft(ownGet(saved, prevNew.key))
          ? prevNew
          : null;
    if (prevNew && savedNewChat && prevNew.key !== savedNewChat.key) {
      // 同步清理存储层中被覆盖的旧新建草稿，防止残留孤儿条目。
      persistHubDraft(prevHubId, prevNew.key, "");
      delete saved[prevNew.key];
    }
    hubDrafts = setHubCache(hubDrafts, prevHubId, { drafts: saved, newChat: savedNewChat });
  }
  if (!nextHubId) return { drafts: {}, newChat: null, hubDrafts };
  const target = ownGet(hubDrafts, nextHubId);
  const drafts = target ? pruneDrafts(target.drafts) : {};
  const restoredNewChat =
    target?.newChat && hasDraft(ownGet(drafts, target.newChat.key)) ? target.newChat : null;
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
    const res = edit(s.drafts, true, ownGet(s.hubDrafts, targetHubId));
    if (!res) return {};
    return {
      drafts: res.drafts,
      ...(res.clearKey
        ? { hubDrafts: clearStashedKey(s.hubDrafts, targetHubId, res.clearKey) }
        : {}),
    };
  }
  if (!targetHubId || !isSafeKey(targetHubId) || !s.hubs.some((h) => h.hubId === targetHubId)) {
    return {};
  }
  const cache = ownGet(s.hubDrafts, targetHubId);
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
  if (!isSafeKey(sessionId)) return {};
  return patchTargetHub(s, targetHubId, (drafts, isCurrent) => {
    if (ownGet(drafts, sessionId) !== expected) return null;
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
  if (!isSafeKey(key) || !isSafeKey(sessionId)) return {};
  return patchTargetHub(s, targetHubId, (drafts, isCurrent, cache) => {
    const latest = ownGet(drafts, key);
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
      const merged = mergeDrafts(unsent, ownGet(next, sessionId));
      next[sessionId] = merged;
      persistHubDraft(targetHubId, sessionId, merged.text);
    } else if (latest && latest !== sentDraft) {
      const remaining = wasCleared ? latest : stripSentDraftPrefix(latest, sentDraft);
      if (hasDraft(remaining)) {
        const merged = mergeDrafts(remaining, ownGet(next, sessionId));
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
  if (!isSafeKey(key)) return {};
  if (s.hubId === targetHubId) {
    const merged = mergeDrafts(draft, ownGet(s.drafts, key));
    persistHubDraft(targetHubId, key, merged.text);
    const drafts = { ...s.drafts, [key]: merged };
    if (s.newChat?.key === key || !targetHubId || !isSafeKey(targetHubId)) return { drafts };
    // 当前已激活另一非空新建草稿页时不覆盖暂存槽，避免后续 stashCurrentNewChat 误删失败草稿。
    if (s.newChat && hasDraft(ownGet(drafts, s.newChat.key))) return { drafts };
    const prev = ownGet(s.hubDrafts, targetHubId);
    if (prev?.newChat && hasDraft(ownGet(drafts, prev.newChat.key))) return { drafts };
    return {
      drafts,
      hubDrafts: setHubCache(s.hubDrafts, targetHubId, {
        drafts: prev?.drafts ?? {},
        newChat: savedNewChat,
      }),
    };
  }
  if (!targetHubId || !isSafeKey(targetHubId) || !s.hubs.some((h) => h.hubId === targetHubId)) {
    return {};
  }
  const cache = ownGet(s.hubDrafts, targetHubId);
  const merged = mergeDrafts(draft, ownGet(cache?.drafts, key));
  persistHubDraft(targetHubId, key, merged.text);
  const drafts = { ...(cache?.drafts ?? {}), [key]: merged };
  const newChat =
    cache?.newChat && hasDraft(ownGet(drafts, cache.newChat.key)) ? cache.newChat : savedNewChat;
  return { hubDrafts: setHubCache(s.hubDrafts, targetHubId, { drafts, newChat }) };
}

/** 按归属 Hub 同步草稿文本（当前 Hub 写 live drafts，后台已配对 Hub 写 hubDrafts，已移除 Hub 忽略）。 */
export function syncHubDraftText(
  s: DraftSlice,
  targetHubId: string | null,
  sessionId: string,
  text: string,
): DraftPatch {
  if (!isSafeKey(sessionId)) return {};
  return patchTargetHub(s, targetHubId, (drafts, isCurrent) => {
    const cur = ownGet(drafts, sessionId);
    if ((cur?.text ?? "") === text) return null;
    persistHubDraft(targetHubId, sessionId, text);
    if (!isCurrent && text.length === 0 && !cur?.images.length) {
      const { [sessionId]: _empty, ...rest } = drafts;
      return { drafts: rest };
    }
    return { drafts: { ...drafts, [sessionId]: reviseDraft(cur, text) } };
  });
}

/** 将发送失败或排队撤回的内容前置还原到归属 Hub 的目标会话；已移除的 Hub 不再复活。 */
export function prependHubDraft(
  s: DraftSlice,
  targetHubId: string | null,
  sessionId: string,
  draft: Draft,
): DraftPatch {
  if (!isSafeKey(sessionId)) return {};
  return patchTargetHub(s, targetHubId, (drafts) => {
    const merged = mergeDrafts(draft, ownGet(drafts, sessionId));
    persistHubDraft(targetHubId, sessionId, merged.text);
    return { drafts: { ...drafts, [sessionId]: merged } };
  });
}

/** Hub 已收到这次发送：去掉回填在草稿开头的原文，保留其后新写的内容。 */
export function dropReceivedDraft(
  s: DraftSlice,
  targetHubId: string | null,
  sessionId: string,
  key: string,
): DraftPatch {
  return patchTargetHub(s, targetHubId, (drafts) => {
    const cur = ownGet(drafts, sessionId);
    if (!cur?.unsent || cur.unsent.key !== key) return null;
    const rest: Draft = {
      text: cur.text.slice(cur.unsent.text.length).replace(/^\r?\n/, ""),
      images: cur.images.slice(cur.unsent.images),
    };
    persistHubDraft(targetHubId, sessionId, rest.text);
    return { drafts: { ...drafts, [sessionId]: rest } };
  });
}

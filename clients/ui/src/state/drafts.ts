// 按 Hub 隔离的草稿：只存在本机，不上传、不跨 Hub 混用。

import { isSafeKey, nullRecord, ownGet } from "../lib/utils";
import { loadDraftImages, saveDraftImages } from "./draftImages";
import {
  clearPersistedDraftsForHub,
  loadNewChat,
  loadPersistedDrafts,
  persistDraftText,
} from "./draftPersistence";
import type { AgentModelSelection } from "./modelPrefs";
import {
  NEW_CHAT_KEY,
  type Draft,
  type ImageAttachment,
  type NewChatDraft,
  type ProviderKind,
} from "./types";

interface DraftSlice {
  hubId: string | null;
  hubs: ReadonlyArray<{ hubId: string }>;
  drafts: Record<string, Draft>;
  newChat: NewChatDraft | null;
  /** 切离的 Hub 在本次运行中的草稿。 */
  hubDrafts: Record<string, Record<string, Draft>>;
}

type DraftPatch = Partial<Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts">>;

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

export type NewChatPatch = Partial<Omit<NewChatDraft, "key" | "id">>;

/** 更新新建草稿并同步写入按 provider 维度的模型选择缓存，切回原 provider 不丢选项。 */
export function patchNewChatDraft(cur: NewChatDraft, patch: NewChatPatch): NewChatDraft {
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
    text.startsWith(cur.text.slice(0, unsent.chars)) &&
    images.length >= unsent.images &&
    cur.images.slice(0, unsent.images).every((img, i) => img === images[i]);
  return { text, images, ...(intact ? { unsent } : {}) };
}

/** 草稿仍是未确认的原文时返回其发送键，原样重发由 Hub 去重。 */
export function resendKeyOf(draft: Draft): string | undefined {
  const unsent = draft.unsent;
  return unsent && draft.text.length === unsent.chars && draft.images.length === unsent.images
    ? unsent.key
    : undefined;
}

export const markUnsent = (draft: Draft, key: string): Draft => ({
  text: draft.text,
  images: draft.images,
  unsent: { key, chars: draft.text.length, images: draft.images.length },
});

export const hasDraft = (draft: Draft | undefined | null): draft is Draft =>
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

/** 移除已配对 Hub 时一并删除它的草稿，防重绑复活。 */
export function dropHubDrafts(
  hubDrafts: DraftSlice["hubDrafts"],
  hubId: string,
): DraftSlice["hubDrafts"] {
  clearPersistedDraftsForHub(hubId);
  const { [hubId]: _removed, ...rest } = hubDrafts;
  return rest;
}

/** 读出各 Hub 落盘的草稿。文字和图片一次拼好，仓库里不会出现缺图的半份草稿。 */
export async function readStoredDrafts(): Promise<DraftSlice["hubDrafts"]> {
  const rows = await loadDraftImages();
  const hubs = loadPersistedDrafts();
  for (const { hubId, sessionId, images } of rows) {
    const drafts = (hubs[hubId] ??= nullRecord<Draft>());
    drafts[sessionId] = { ...(drafts[sessionId] ?? EMPTY_DRAFT), images };
  }
  return Object.fromEntries(
    Object.entries(hubs).map(([hubId, drafts]) => [hubId, pruneDrafts(drafts)]),
  );
}

/** 连接任何 Hub 之前放进内存；本次运行里已有的草稿更新，原样保留。 */
export function adoptStoredDrafts(
  s: Pick<DraftSlice, "hubId" | "hubDrafts">,
  stored: DraftSlice["hubDrafts"],
): Pick<DraftSlice, "hubDrafts"> {
  const hubDrafts = { ...stored, ...s.hubDrafts };
  if (s.hubId) delete hubDrafts[s.hubId];
  return { hubDrafts };
}

/** 切换 Hub：旧 Hub 的草稿留在内存，换上目标 Hub 的那份。 */
export function switchHubDrafts(
  s: Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts">,
  prevHubId: string | null,
  nextHubId: string | null,
): Pick<DraftSlice, "drafts" | "newChat" | "hubDrafts"> {
  if (prevHubId === nextHubId) {
    return { drafts: s.drafts, newChat: s.newChat, hubDrafts: s.hubDrafts };
  }
  const hubDrafts = { ...s.hubDrafts };
  if (prevHubId) hubDrafts[prevHubId] = pruneDrafts(s.drafts);
  const drafts = nextHubId ? (ownGet(hubDrafts, nextHubId) ?? {}) : {};
  if (nextHubId) delete hubDrafts[nextHubId];
  return { drafts, newChat: null, hubDrafts };
}

type DraftsState = Pick<DraftSlice, "hubId" | "drafts" | "hubDrafts">;
const draftsOfHub = (s: DraftsState, hubId: string) =>
  s.hubId === hubId ? s.drafts : ownGet(s.hubDrafts, hubId);

/** 草稿落盘的唯一入口：由仓库订阅调用，只写变化的条目。 */
export function persistDraftChanges(s: DraftsState, prev: DraftsState) {
  if (s.drafts === prev.drafts && s.hubDrafts === prev.hubDrafts) return;
  for (const hubId of new Set([s.hubId, ...Object.keys(s.hubDrafts)])) {
    if (!hubId) continue;
    const before = draftsOfHub(prev, hubId);
    const after = draftsOfHub(s, hubId);
    if (!before || !after || before === after) continue;
    for (const sid of new Set([...Object.keys(before), ...Object.keys(after)])) {
      const old = ownGet(before, sid);
      const next = ownGet(after, sid);
      if (old === next) continue;
      if (old?.text !== next?.text || old?.unsent !== next?.unsent) {
        persistDraftText(hubId, sid, next);
      }
      // 空草稿总是清图：启动时读图超时的话内存里没有，磁盘上仍可能有。
      if (!hasDraft(next)) saveDraftImages(hubId, sid, []);
      else if (old?.images !== next.images && (old?.images.length || next.images.length)) {
        saveDraftImages(hubId, sid, next.images);
      }
    }
  }
}

/** 按归属 Hub 更新草稿（当前 Hub 写 `drafts`，已切离的写 `hubDrafts`，已移除 Hub 忽略）。 */
function patchTargetHub(
  s: DraftSlice,
  targetHubId: string | null,
  edit: (drafts: Record<string, Draft>) => Record<string, Draft> | null,
): DraftPatch {
  if (s.hubId === targetHubId) {
    const drafts = edit(s.drafts);
    return drafts ? { drafts } : {};
  }
  if (!targetHubId || !s.hubs.some((h) => h.hubId === targetHubId)) return {};
  const drafts = edit(ownGet(s.hubDrafts, targetHubId) ?? {});
  return drafts ? { hubDrafts: { ...s.hubDrafts, [targetHubId]: pruneDrafts(drafts) } } : {};
}

/** 该草稿是否仍有内容可更新；建成会话后新建页卸载时不把末段输入写回。 */
export function hasStoredDraft(s: DraftsState, hubId: string | null, sessionId: string): boolean {
  return Boolean(hubId && ownGet(draftsOfHub(s, hubId) ?? {}, sessionId));
}

/** 乐观发送前按不可变草稿快照引用精确清空一次，重输同文案或跨主机同名会话绝不误清。 */
export function clearSentDraft(
  s: DraftSlice,
  targetHubId: string | null,
  sessionId: string,
  expected: Draft,
): DraftPatch {
  if (!isSafeKey(sessionId)) return {};
  return patchTargetHub(s, targetHubId, (drafts) =>
    ownGet(drafts, sessionId) === expected
      ? { ...drafts, [sessionId]: { text: "", images: [] } }
      : null,
  );
}

/** 建会话成功后把等待期间续写的内容迁到新会话；`unsent` 是没能自动发出的首条消息。 */
export function commitCreatedNewChatDraft(
  s: DraftSlice,
  targetHubId: string | null,
  newChatId: string,
  sessionId: string,
  unsent?: Draft,
): DraftPatch {
  if (!isSafeKey(sessionId)) return {};
  // 等待期间又点过新建，草稿已属于新的一页；切走或切了 Hub 后看落盘的那一页。
  const page =
    (s.hubId === targetHubId ? s.newChat : null) ??
    (targetHubId ? loadNewChat(targetHubId) : undefined);
  const reopened = page !== undefined && page !== null && page.id !== newChatId;
  return patchTargetHub(s, targetHubId, (drafts) => {
    const next = { ...drafts };
    const typed = reopened ? undefined : ownGet(drafts, NEW_CHAT_KEY);
    if (!reopened) delete next[NEW_CHAT_KEY];
    const moved = unsent ? mergeDrafts(unsent, typed) : typed;
    if (hasDraft(moved)) next[sessionId] = mergeDrafts(moved, ownGet(next, sessionId));
    return next;
  });
}

/** 按归属 Hub 同步草稿文本。 */
export function syncHubDraftText(
  s: DraftSlice,
  targetHubId: string | null,
  sessionId: string,
  text: string,
): DraftPatch {
  if (!isSafeKey(sessionId)) return {};
  return patchTargetHub(s, targetHubId, (drafts) => {
    const cur = ownGet(drafts, sessionId);
    return (cur?.text ?? "") === text ? null : { ...drafts, [sessionId]: reviseDraft(cur, text) };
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
  return patchTargetHub(s, targetHubId, (drafts) => ({
    ...drafts,
    [sessionId]: mergeDrafts(draft, ownGet(drafts, sessionId)),
  }));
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
    return {
      ...drafts,
      [sessionId]: {
        text: cur.text.slice(cur.unsent.chars).replace(/^\r?\n/, ""),
        images: cur.images.slice(cur.unsent.images),
      },
    };
  });
}

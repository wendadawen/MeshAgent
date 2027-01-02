// 草稿落盘夹具：按 Hub 与会话读写磁盘上的文字。
import { loadPersistedDrafts, persistDraftText } from "../../src/state/draftPersistence";

export const savedDraftText = (hubId: string, sessionId: string): string =>
  loadPersistedDrafts()[hubId]?.[sessionId]?.text ?? "";

export const saveDraftText = (hubId: string, sessionId: string, text: string) =>
  persistDraftText(hubId, sessionId, { text, images: [] });

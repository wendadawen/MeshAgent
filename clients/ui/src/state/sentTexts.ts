// 本会话里用户发过的文字，供输入框按 ↑ 调出。

import { parseSystemWakeMessage } from "../lib/systemMessage";
import { useMesh } from "./store";

/** 从新到旧，去掉连续重复；Hub 代发的唤醒消息不算。 */
export function sentTexts(sessionId: string): string[] {
  const texts: string[] = [];
  const entries = useMesh.getState().timelines[sessionId]?.entries ?? [];
  const add = (text: string) => {
    if (text.trim() && text !== texts.at(-1)) texts.push(text);
  };
  for (const entry of entries.toReversed()) {
    if (entry.kind === "user" && !parseSystemWakeMessage(entry.text)) add(entry.text);
    else if (entry.kind === "turn") {
      for (const part of entry.parts.toReversed()) if (part.kind === "steer") add(part.text);
    }
  }
  return texts;
}

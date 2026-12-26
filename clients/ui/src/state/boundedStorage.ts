// 有界 localStorage JSON 存储工具：安全读写、移除、对象解析与按 updatedAt 的 LRU 淘汰。

export type LocalReadResult = { ok: true; value: string | null } | { ok: false };

/** 读取 localStorage 原始字符串，明确区分「键不存在（value: null）」与「瞬态读取异常（ok: false）」。 */
export function readLocalRawResult(key: string): LocalReadResult {
  if (typeof window === "undefined") return { ok: true, value: null };
  try {
    return { ok: true, value: window.localStorage.getItem(key) };
  } catch {
    return { ok: false };
  }
}

export function readLocalRaw(key: string): string | null {
  const res = readLocalRawResult(key);
  return res.ok ? res.value : null;
}

export function removeLocalRaw(key: string): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.removeItem(key);
  } catch {
    // 隐私模式或禁写时静默忽略
  }
}

/** 写入或清理（value === null）JSON；成功返回序列化结果（删除为 null），失败返回 false。 */
export function writeLocalJson(key: string, value: unknown | null): string | null | false {
  if (typeof window === "undefined") return false;
  try {
    if (value === null) {
      window.localStorage.removeItem(key);
      return null;
    }
    const serialized = JSON.stringify(value);
    window.localStorage.setItem(key, serialized);
    return serialized;
  } catch {
    return false;
  }
}

export function parseLocalRecord(raw: string | null): Record<string, unknown> | null {
  if (!raw) return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    return parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? (parsed as Record<string, unknown>)
      : null;
  } catch {
    return null;
  }
}

/** 按 updatedAt 升序淘汰最旧条目，使 Map 大小不超过 maxEntries。 */
export function pruneByUpdatedAt<T extends { updatedAt: number }>(
  map: Map<string, T>,
  maxEntries: number,
): void {
  if (map.size <= maxEntries) return;
  const sorted = [...map.entries()].sort((a, b) => a[1].updatedAt - b[1].updatedAt);
  for (let i = 0; i < sorted.length - maxEntries; i += 1) {
    const item = sorted[i];
    if (item) map.delete(item[0]);
  }
}

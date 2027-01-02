// 有界 localStorage JSON 存储工具与共享防抖持久化内核（多窗增量合并、prevDisk 删键探测与配额降级）。

export type LocalReadResult = { ok: true; value: string | null } | { ok: false };

const MAX_FUTURE_SKEW_MS = 86_400_000;

/** 校验并清洗持久化时间戳，拦截 NaN/Infinity/负数/远未来时间戳。 */
export function sanitizeUpdatedAt(raw: unknown): number {
  if (typeof raw !== "number" || !Number.isFinite(raw) || raw < 0) return 0;
  return raw <= Date.now() + MAX_FUTURE_SKEW_MS ? raw : 0;
}

/** 读取 localStorage 原始字符串，明确区分「键不存在（value: null）」与「瞬态读取异常（ok: false）」。 */
export function readLocalRawResult(key: string): LocalReadResult {
  if (typeof window === "undefined") return { ok: true, value: null };
  try {
    return { ok: true, value: window.localStorage.getItem(key) };
  } catch {
    return { ok: false };
  }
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

export interface TimedEntry<V> {
  value: V;
  updatedAt: number;
}

export interface BoundedStoreConfig<V> {
  storageKey: string;
  debounceMs: number;
  /** true 时采用前缘立写+尾防抖（如草稿文本）；false 时纯尾防抖（如提问草稿）。 */
  leadingFlush: boolean;
  parseRaw(raw: string | null): Map<string, TimedEntry<V>>;
  serialize(map: Map<string, TimedEntry<V>>): unknown | null;
  prune(map: Map<string, TimedEntry<V>>, priorityKey?: string): void;
  /** 配额不足且仅剩单条记录时逐步折半截断；无法继续缩小返回 null。 */
  shrinkSingle(value: V, attempt: number): V | null;
}

export interface BoundedRecordStore<V> {
  subscribe(fn: () => void): () => void;
  /** 同步读取（可触发外部存储对齐），适用于命令式读取与写入前校准。 */
  get(key: string): V | undefined;
  /** 纯内存读取快照（仅冷启动首次水合），严禁在 React getSnapshot 中触发写盘或合并副作用。 */
  getCached(key: string): V | undefined;
  entries(): [string, V][];
  set(key: string, value: V): void;
  delete(key: string, immediate?: boolean): boolean;
  deleteWhere(predicate: (key: string) => boolean, immediate?: boolean): boolean;
  flush(): void;
  resetForTest(): void;
}

/** 创建带多标签增量合并、prevDisk 删键探测与配额降级的有界 localStorage 记录仓。 */
export function createBoundedRecordStore<V>(config: BoundedStoreConfig<V>): BoundedRecordStore<V> {
  const memory = new Map<string, TimedEntry<V>>();
  const listeners = new Set<() => void>();
  const dirtyWrites = new Set<string>();
  const pendingDeletes = new Map<string, number>();
  let hydrated = false;
  let lastRawStorage: string | null = null;
  let lastFlushAt = 0;
  let dirtyPersist = false;
  let priorityPersistKey: string | undefined;
  let persistTimer: ReturnType<typeof setTimeout> | null = null;
  let unloadBound = false;
  let storageBound = false;

  const emit = () => listeners.forEach((fn) => fn());

  const clearTimer = () => {
    if (persistTimer === null) return;
    clearTimeout(persistTimer);
    persistTimer = null;
  };

  const mergeExternal = (raw: string | null) => {
    const external = config.parseRaw(raw);
    if (!dirtyPersist) {
      clearTimer();
      memory.clear();
      for (const [k, v] of external) memory.set(k, v);
      dirtyWrites.clear();
      pendingDeletes.clear();
      priorityPersistKey = undefined;
      if (raw === null) lastFlushAt = 0;
      lastRawStorage = raw;
      return;
    }
    const prevDisk = config.parseRaw(lastRawStorage);
    const merged = new Map<string, TimedEntry<V>>();
    for (const k of new Set([...external.keys(), ...memory.keys()])) {
      const ext = external.get(k);
      const loc = memory.get(k);
      const prev = prevDisk.get(k);
      const delTs = pendingDeletes.get(k);
      if (dirtyWrites.has(k) && loc) {
        // 磁盘先前存在该键、而外部快照已将其移除（他窗已发送/清空），绝不凭旧防抖写复活。
        if (!ext && prev) {
          dirtyWrites.delete(k);
          if (priorityPersistKey === k) priorityPersistKey = undefined;
          continue;
        }
        merged.set(k, !ext || loc.updatedAt >= ext.updatedAt ? loc : ext);
      } else if (ext && (delTs === undefined || ext.updatedAt > delTs)) {
        merged.set(k, ext);
      }
    }
    config.prune(merged, priorityPersistKey);
    memory.clear();
    for (const [k, v] of merged) memory.set(k, v);
    if (raw === null && dirtyWrites.size === 0) {
      clearTimer();
      dirtyPersist = false;
      pendingDeletes.clear();
      priorityPersistKey = undefined;
      lastFlushAt = 0;
    }
    lastRawStorage = raw;
  };

  const ensureWindowListeners = () => {
    if (typeof window === "undefined") return;
    if (!unloadBound) {
      unloadBound = true;
      const onUnload = () => flush();
      window.addEventListener("pagehide", onUnload);
      window.addEventListener("beforeunload", onUnload);
    }
    if (!storageBound) {
      storageBound = true;
      window.addEventListener("storage", (event: StorageEvent) => {
        if (event.key !== null && event.key !== config.storageKey) return;
        const read = readLocalRawResult(config.storageKey);
        if (!read.ok) return;
        if (hydrated && read.value === lastRawStorage) return;
        hydrated = true;
        mergeExternal(read.value);
        emit();
      });
    }
  };

  const ensureSynced = () => {
    ensureWindowListeners();
    const read = readLocalRawResult(config.storageKey);
    // 瞬态读取异常绝不能折叠为 null 清空内存草稿。
    if (!read.ok) return;
    if (hydrated && read.value === lastRawStorage) return;
    hydrated = true;
    mergeExternal(read.value);
  };

  const ensureColdHydrated = () => {
    if (hydrated) return;
    ensureWindowListeners();
    const read = readLocalRawResult(config.storageKey);
    if (!read.ok) return;
    hydrated = true;
    const external = config.parseRaw(read.value);
    for (const [k, v] of external) {
      if (!memory.has(k)) memory.set(k, v);
    }
    lastRawStorage = read.value;
  };

  const writeWithQuotaFallback = (priorityKey?: string) => {
    config.prune(memory, priorityKey);
    let written = writeLocalJson(
      config.storageKey,
      memory.size === 0 ? null : config.serialize(memory),
    );
    let degraded = false;
    if (written === false && memory.size > 0) {
      // 配额不足时仅在落盘副本上淘汰/折半截断，绝不反向覆写活内存。
      const shrink = new Map(memory);
      const sorted = [...shrink.entries()].sort((a, b) => a[1].updatedAt - b[1].updatedAt);
      for (const [k] of sorted) {
        if (shrink.size <= 1) break;
        if (k === priorityKey) continue;
        shrink.delete(k);
        written = writeLocalJson(config.storageKey, config.serialize(shrink));
        if (written !== false) {
          degraded = true;
          break;
        }
      }
      if (written === false && shrink.size === 1) {
        const only = [...shrink.entries()][0];
        if (only) {
          const [onlyKey, onlyEntry] = only;
          for (let attempt = 1; attempt <= 24; attempt += 1) {
            const trimmed = config.shrinkSingle(onlyEntry.value, attempt);
            if (trimmed === null) break;
            shrink.set(onlyKey, { ...onlyEntry, value: trimmed });
            written = writeLocalJson(config.storageKey, config.serialize(shrink));
            if (written !== false) {
              degraded = true;
              break;
            }
          }
        }
      }
    }
    lastFlushAt = Date.now();
    if (written === false) return;
    lastRawStorage = written;
    if (degraded) return;
    dirtyPersist = false;
    dirtyWrites.clear();
    pendingDeletes.clear();
    priorityPersistKey = undefined;
  };

  const flush = () => {
    clearTimer();
    if (!dirtyPersist) return;
    const read = readLocalRawResult(config.storageKey);
    if (read.ok && read.value !== lastRawStorage) mergeExternal(read.value);
    writeWithQuotaFallback(priorityPersistKey);
  };

  const schedulePersist = (priorityKey?: string) => {
    if (priorityKey) priorityPersistKey = priorityKey;
    if (typeof window === "undefined") {
      if (!config.leadingFlush) flush();
      return;
    }
    ensureWindowListeners();
    if (config.leadingFlush) {
      const now = Date.now();
      const elapsed = now >= lastFlushAt ? now - lastFlushAt : config.debounceMs;
      if (persistTimer === null && (lastFlushAt === 0 || elapsed >= config.debounceMs)) {
        writeWithQuotaFallback(priorityPersistKey);
        return;
      }
    }
    clearTimer();
    persistTimer = setTimeout(() => {
      persistTimer = null;
      flush();
    }, config.debounceMs);
  };

  return {
    subscribe(fn) {
      ensureWindowListeners();
      listeners.add(fn);
      return () => {
        listeners.delete(fn);
      };
    },
    get(key) {
      ensureSynced();
      return memory.get(key)?.value;
    },
    getCached(key) {
      ensureColdHydrated();
      return memory.get(key)?.value;
    },
    entries() {
      ensureSynced();
      return Array.from(memory, ([key, entry]) => [key, entry.value]);
    },
    set(key, value) {
      ensureSynced();
      memory.set(key, { value, updatedAt: Date.now() });
      dirtyWrites.add(key);
      pendingDeletes.delete(key);
      config.prune(memory, key);
      dirtyPersist = true;
      schedulePersist(key);
      emit();
    },
    delete(key, immediate = false) {
      ensureSynced();
      if (!memory.delete(key)) return false;
      dirtyWrites.delete(key);
      pendingDeletes.set(key, Date.now());
      if (priorityPersistKey === key) priorityPersistKey = undefined;
      dirtyPersist = true;
      if (immediate) flush();
      else schedulePersist();
      emit();
      return true;
    },
    deleteWhere(predicate, immediate = true) {
      ensureSynced();
      let changed = false;
      const now = Date.now();
      for (const key of Array.from(memory.keys())) {
        if (!predicate(key)) continue;
        memory.delete(key);
        dirtyWrites.delete(key);
        pendingDeletes.set(key, now);
        if (priorityPersistKey === key) priorityPersistKey = undefined;
        changed = true;
      }
      if (!changed) return false;
      dirtyPersist = true;
      if (immediate) flush();
      else schedulePersist();
      emit();
      return true;
    },
    flush,
    resetForTest() {
      clearTimer();
      memory.clear();
      dirtyWrites.clear();
      pendingDeletes.clear();
      hydrated = false;
      lastRawStorage = null;
      lastFlushAt = 0;
      dirtyPersist = false;
      priorityPersistKey = undefined;
      removeLocalRaw(config.storageKey);
      emit();
    },
  };
}

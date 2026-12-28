// 按 Hub + 会话隔离的多文件标签页与滚动位置记忆 store（含严格 LRU 封顶与原型污染防护）。

import { create } from "zustand";

export interface OpenFileTab {
  path: string;
  title: string;
  gitStatus?: string;
  gitPath?: string;
  gitStaged?: boolean;
  lastOpenedAt: number;
}

export interface CodeReaderScope {
  tabs: OpenFileTab[];
  activePath: string | null;
  scrolls: Record<string, number>;
  scrollOrder: string[];
  lastUsedAt: number;
}

export interface CodeReaderState {
  scopes: Record<string, CodeReaderScope>;
  scopeOrder: string[];
}

export const MAX_READER_SCOPES = 20;
export const MAX_OPEN_TABS = 24;
export const MAX_SCROLL_ENTRIES = 64;

const UNSAFE_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const isSafeKey = (key: string): boolean => key.length > 0 && !UNSAFE_KEYS.has(key);
const hasOwn = (obj: object, key: string): boolean =>
  Object.prototype.hasOwnProperty.call(obj, key);
const nullRecord = <T>(): Record<string, T> => Object.create(null) as Record<string, T>;

/** 构造按 Hub 与会话严格隔离的作用域键。 */
export function makeCodeReaderScopeKey(hubId: string | null, sessionId: string): string {
  return `${hubId ?? ""}\0${sessionId}`;
}

function emptyScope(now: number): CodeReaderScope {
  return {
    tabs: [],
    activePath: null,
    scrolls: nullRecord<number>(),
    scrollOrder: [],
    lastUsedAt: now,
  };
}

function touchOrder(order: string[], key: string): string[] {
  const idx = order.indexOf(key);
  if (idx === order.length - 1 && idx >= 0) return order;
  const next = idx >= 0 ? order.filter((item) => item !== key) : order.slice();
  next.push(key);
  return next;
}

function commitScope(
  state: CodeReaderState,
  scopeKey: string,
  nextScope: CodeReaderScope,
): CodeReaderState {
  const scopes = Object.assign(nullRecord<CodeReaderScope>(), state.scopes);
  scopes[scopeKey] = nextScope;
  let scopeOrder = touchOrder(state.scopeOrder, scopeKey);
  while (scopeOrder.length > MAX_READER_SCOPES) {
    const oldest = scopeOrder[0];
    if (!oldest) break;
    scopeOrder = scopeOrder.slice(1);
    delete scopes[oldest];
  }
  return { scopes, scopeOrder };
}

function cloneTabMeta(
  tab: Omit<OpenFileTab, "lastOpenedAt"> & { lastOpenedAt?: number },
  lastOpenedAt: number,
): OpenFileTab {
  return {
    path: tab.path,
    title: tab.title,
    ...(tab.gitStatus !== undefined ? { gitStatus: tab.gitStatus } : {}),
    ...(tab.gitPath !== undefined ? { gitPath: tab.gitPath } : {}),
    ...(tab.gitStaged !== undefined ? { gitStaged: tab.gitStaged } : {}),
    lastOpenedAt,
  };
}

function evictLeastRecentlyUsedTab(tabs: OpenFileTab[], keepPath: string): OpenFileTab[] {
  if (tabs.length <= MAX_OPEN_TABS) return tabs;
  const result = tabs.slice();
  while (result.length > MAX_OPEN_TABS) {
    let victimIdx = -1;
    let oldestAt = Number.POSITIVE_INFINITY;
    for (let i = 0; i < result.length; i += 1) {
      const item = result[i]!;
      if (item.path === keepPath) continue;
      if (item.lastOpenedAt < oldestAt) {
        oldestAt = item.lastOpenedAt;
        victimIdx = i;
      }
    }
    if (victimIdx < 0) break;
    result.splice(victimIdx, 1);
  }
  return result;
}

export const useCodeReader = create<CodeReaderState>()(() => ({
  scopes: nullRecord<CodeReaderScope>(),
  scopeOrder: [],
}));

/** 打开或激活文件标签页（已存在则更新元信息不重复；超上限淘汰最久未用标签）。 */
export function openCodeTab(
  scopeKey: string,
  tab: Omit<OpenFileTab, "lastOpenedAt"> & { lastOpenedAt?: number },
): void {
  if (!isSafeKey(scopeKey) || !tab.path) return;
  const now =
    typeof tab.lastOpenedAt === "number" && Number.isFinite(tab.lastOpenedAt)
      ? tab.lastOpenedAt
      : Date.now();
  useCodeReader.setState((state) => {
    const prev = hasOwn(state.scopes, scopeKey) ? state.scopes[scopeKey]! : emptyScope(now);
    const existingIdx = prev.tabs.findIndex((item) => item.path === tab.path);
    const nextTab = cloneTabMeta(tab, now);
    let nextTabs: OpenFileTab[];
    if (existingIdx >= 0) {
      nextTabs = prev.tabs.slice();
      nextTabs[existingIdx] = nextTab;
    } else {
      nextTabs = evictLeastRecentlyUsedTab([...prev.tabs, nextTab], tab.path);
    }
    const nextScope: CodeReaderScope = {
      ...prev,
      tabs: nextTabs,
      activePath: tab.path,
      lastUsedAt: now,
    };
    return commitScope(state, scopeKey, nextScope);
  });
}

/** 关闭指定标签页；若关闭的是当前激活项则自动切换到相邻标签或 null。 */
export function closeCodeTab(scopeKey: string, path: string): void {
  if (!isSafeKey(scopeKey)) return;
  useCodeReader.setState((state) => {
    if (!hasOwn(state.scopes, scopeKey)) return state;
    const prev = state.scopes[scopeKey]!;
    const idx = prev.tabs.findIndex((item) => item.path === path);
    if (idx < 0) return state;
    const nextTabs = prev.tabs.filter((item) => item.path !== path);
    let activePath = prev.activePath;
    if (prev.activePath === path) {
      if (nextTabs.length === 0) activePath = null;
      else if (idx < nextTabs.length) activePath = nextTabs[idx]!.path;
      else activePath = nextTabs[nextTabs.length - 1]!.path;
    }
    const nextScope: CodeReaderScope = {
      ...prev,
      tabs: nextTabs,
      activePath,
      lastUsedAt: Date.now(),
    };
    return commitScope(state, scopeKey, nextScope);
  });
}

/** 仅保留指定路径的标签页并激活它（若目标不存在则忽略）。 */
export function closeOtherCodeTabs(scopeKey: string, keepPath: string): void {
  if (!isSafeKey(scopeKey)) return;
  useCodeReader.setState((state) => {
    if (!hasOwn(state.scopes, scopeKey)) return state;
    const prev = state.scopes[scopeKey]!;
    const target = prev.tabs.find((item) => item.path === keepPath);
    if (!target) return state;
    if (prev.tabs.length === 1 && prev.activePath === keepPath) return state;
    const nextScope: CodeReaderScope = {
      ...prev,
      tabs: [target],
      activePath: keepPath,
      lastUsedAt: Date.now(),
    };
    return commitScope(state, scopeKey, nextScope);
  });
}

/** 关闭指定作用域下的全部标签页（保留滚动位置记忆供重开复用）。 */
export function closeAllCodeTabs(scopeKey: string): void {
  if (!isSafeKey(scopeKey)) return;
  useCodeReader.setState((state) => {
    if (!hasOwn(state.scopes, scopeKey)) return state;
    const prev = state.scopes[scopeKey]!;
    if (prev.tabs.length === 0 && prev.activePath === null) return state;
    const nextScope: CodeReaderScope = {
      ...prev,
      tabs: [],
      activePath: null,
      lastUsedAt: Date.now(),
    };
    return commitScope(state, scopeKey, nextScope);
  });
}

/** 切换当前激活标签页（传 null 清空激活态；仅允许激活已打开的标签页）。 */
export function setActiveCodeTab(scopeKey: string, path: string | null): void {
  if (!isSafeKey(scopeKey)) return;
  useCodeReader.setState((state) => {
    if (!hasOwn(state.scopes, scopeKey)) return state;
    const prev = state.scopes[scopeKey]!;
    if (path === null) {
      if (prev.activePath === null) return state;
      return commitScope(state, scopeKey, {
        ...prev,
        activePath: null,
        lastUsedAt: Date.now(),
      });
    }
    const idx = prev.tabs.findIndex((item) => item.path === path);
    if (idx < 0) return state;
    const now = Date.now();
    const nextTabs = prev.tabs.slice();
    nextTabs[idx] = { ...prev.tabs[idx]!, lastOpenedAt: now };
    return commitScope(state, scopeKey, {
      ...prev,
      tabs: nextTabs,
      activePath: path,
      lastUsedAt: now,
    });
  });
}

/** 记录指定文件在当前会话下的滚动位置（LRU 上限 64 条，忽略非有限值与原型污染键）。 */
export function saveFileScroll(scopeKey: string, path: string, scrollTop: number): void {
  if (!isSafeKey(scopeKey) || !isSafeKey(path)) return;
  const safeTop = Number.isFinite(scrollTop) && scrollTop > 0 ? scrollTop : 0;
  useCodeReader.setState((state) => {
    const now = Date.now();
    const prev = hasOwn(state.scopes, scopeKey) ? state.scopes[scopeKey]! : emptyScope(now);
    const prevVal = hasOwn(prev.scrolls, path) ? prev.scrolls[path] : undefined;
    if (
      prevVal === safeTop &&
      prev.scrollOrder[prev.scrollOrder.length - 1] === path &&
      state.scopeOrder[state.scopeOrder.length - 1] === scopeKey
    ) {
      return state;
    }
    const scrolls = Object.assign(nullRecord<number>(), prev.scrolls);
    scrolls[path] = safeTop;
    let scrollOrder = touchOrder(prev.scrollOrder, path);
    while (scrollOrder.length > MAX_SCROLL_ENTRIES) {
      const oldest = scrollOrder[0];
      if (!oldest) break;
      scrollOrder = scrollOrder.slice(1);
      delete scrolls[oldest];
    }
    return commitScope(state, scopeKey, {
      ...prev,
      scrolls,
      scrollOrder,
      lastUsedAt: now,
    });
  });
}

/** 读取指定文件在当前会话下记录的滚动位置（未记录时返回 0）。 */
export function getFileScroll(scopeKey: string, path: string): number {
  if (!isSafeKey(scopeKey) || !isSafeKey(path)) return 0;
  const state = useCodeReader.getState();
  if (!hasOwn(state.scopes, scopeKey)) return 0;
  const scope = state.scopes[scopeKey]!;
  return hasOwn(scope.scrolls, path) ? scope.scrolls[path]! : 0;
}

/** 清理非当前 Hub 的全部标签页与滚动记忆（切 Hub 时防内存泄漏与串台）。 */
export function pruneCodeReaderHubs(activeHubId: string | null): void {
  const keepHub = activeHubId ?? "";
  useCodeReader.setState((state) => {
    const nextScopes = nullRecord<CodeReaderScope>();
    const nextOrder: string[] = [];
    let removed = false;
    for (const key of state.scopeOrder) {
      const sep = key.indexOf("\0");
      const hubPart = sep >= 0 ? key.slice(0, sep) : "";
      if (hubPart === keepHub && hasOwn(state.scopes, key)) {
        nextScopes[key] = state.scopes[key]!;
        nextOrder.push(key);
      } else {
        removed = true;
      }
    }
    for (const key of Object.keys(state.scopes)) {
      if (!hasOwn(nextScopes, key)) removed = true;
    }
    if (!removed) return state;
    return { scopes: nextScopes, scopeOrder: nextOrder };
  });
}

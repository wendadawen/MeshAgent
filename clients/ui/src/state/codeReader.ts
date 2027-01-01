// 按 Hub + 会话隔离的多文件标签页（响应式）与滚动位置记忆（非响应式模块级 LRU Map，滚动零触发组件重渲染）。

import { create } from "zustand";
import { isSafeKey, nullRecord } from "../lib/utils";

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
  lastUsedAt: number;
}

export interface CodeReaderState {
  scopes: Record<string, CodeReaderScope>;
  scopeOrder: string[];
}

export const MAX_READER_SCOPES = 20;
export const MAX_OPEN_TABS = 24;
export const MAX_SCROLL_ENTRIES = 64;

const isNonEmptySafeKey = (key: string): boolean => key.length > 0 && isSafeKey(key);
const hasOwn = (obj: object, key: string): boolean =>
  Object.prototype.hasOwnProperty.call(obj, key);

/** 非响应式滚动位置记忆（Map 插入顺序即 LRU 顺序），彻底消除滚动触发 Zustand 订阅风暴。 */
const scrollMemory = new Map<string, Map<string, number>>();

/** 构造按 Hub 与会话严格隔离的作用域键。 */
export function makeCodeReaderScopeKey(hubId: string | null, sessionId: string): string {
  return `${hubId ?? ""}\0${sessionId}`;
}

function emptyScope(now: number): CodeReaderScope {
  return { tabs: [], activePath: null, lastUsedAt: now };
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
    scrollMemory.delete(oldest);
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

// 测试或其他复位路径将 scopes 整体清空时同步清掉非响应式滚动记忆，防止跨用例串台。
useCodeReader.subscribe((next, prev) => {
  if (next.scopes !== prev.scopes && Object.keys(next.scopes).length === 0) {
    scrollMemory.clear();
  }
});

/** 打开或激活文件标签页（已存在则更新元信息不重复；超上限淘汰最久未用标签）。 */
export function openCodeTab(
  scopeKey: string,
  tab: Omit<OpenFileTab, "lastOpenedAt"> & { lastOpenedAt?: number },
): void {
  if (!isNonEmptySafeKey(scopeKey) || !tab.path) return;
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
    return commitScope(state, scopeKey, {
      ...prev,
      tabs: nextTabs,
      activePath: tab.path,
      lastUsedAt: now,
    });
  });
}

/** 关闭指定标签页；若关闭的是当前激活项则自动切换到相邻标签或 null。 */
export function closeCodeTab(scopeKey: string, path: string): void {
  if (!isNonEmptySafeKey(scopeKey)) return;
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
    return commitScope(state, scopeKey, {
      ...prev,
      tabs: nextTabs,
      activePath,
      lastUsedAt: Date.now(),
    });
  });
}

/** 切换当前激活标签页（传 null 清空激活态；仅允许激活已打开的标签页）。 */
export function setActiveCodeTab(scopeKey: string, path: string | null): void {
  if (!isNonEmptySafeKey(scopeKey)) return;
  useCodeReader.setState((state) => {
    if (!hasOwn(state.scopes, scopeKey)) return state;
    const prev = state.scopes[scopeKey]!;
    if (path === null) {
      if (prev.activePath === null) return state;
      return commitScope(state, scopeKey, { ...prev, activePath: null, lastUsedAt: Date.now() });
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

/** 非响应式记录指定文件在当前会话下的滚动位置（LRU 上限 64 条，忽略非有限值与原型污染键）。 */
export function saveFileScroll(scopeKey: string, path: string, scrollTop: number): void {
  if (!isNonEmptySafeKey(scopeKey) || !isNonEmptySafeKey(path)) return;
  const safeTop = Number.isFinite(scrollTop) && scrollTop > 0 ? scrollTop : 0;
  let map = scrollMemory.get(scopeKey);
  if (!map) {
    map = new Map<string, number>();
  } else {
    scrollMemory.delete(scopeKey);
  }
  scrollMemory.set(scopeKey, map);
  while (scrollMemory.size > MAX_READER_SCOPES) {
    const oldestScope = scrollMemory.keys().next().value;
    if (oldestScope === undefined) break;
    scrollMemory.delete(oldestScope);
  }
  map.delete(path);
  map.set(path, safeTop);
  while (map.size > MAX_SCROLL_ENTRIES) {
    const oldestPath = map.keys().next().value;
    if (oldestPath === undefined) break;
    map.delete(oldestPath);
  }
}

/** 读取指定文件在当前会话下记录的滚动位置（未记录时返回 0）。 */
export function getFileScroll(scopeKey: string, path: string): number {
  if (!isNonEmptySafeKey(scopeKey) || !isNonEmptySafeKey(path)) return 0;
  return scrollMemory.get(scopeKey)?.get(path) ?? 0;
}

/** 仅供测试读取指定作用域下已缓存的滚动位置条目数。 */
export function getFileScrollCount(scopeKey: string): number {
  if (!isNonEmptySafeKey(scopeKey)) return 0;
  return scrollMemory.get(scopeKey)?.size ?? 0;
}

/** 清理非当前 Hub 的全部标签页与滚动记忆（切 Hub 时防内存泄漏与串台）。 */
export function pruneCodeReaderHubs(activeHubId: string | null): void {
  const keepHub = activeHubId ?? "";
  for (const key of Array.from(scrollMemory.keys())) {
    const sep = key.indexOf("\0");
    const hubPart = sep >= 0 ? key.slice(0, sep) : "";
    if (hubPart !== keepHub) scrollMemory.delete(key);
  }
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

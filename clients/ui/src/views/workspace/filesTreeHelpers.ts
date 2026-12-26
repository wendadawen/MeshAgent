// 文件树纯辅助函数：隐藏点文件/仅看改动过滤、单子目录自动折叠链（Compact Folders）、Git 状态文案与路径引用格式。

import { useEffect, useState } from "react";
import type { FileEntry } from "../../state/types";

export interface FileTreeFilter {
  dirtyOnly: boolean;
  showHidden: boolean;
}

interface CompactFolderNode {
  chain: FileEntry[];
  tail: FileEntry;
  label: string;
  gitStatus?: string;
  gitIgnored: boolean;
}

const GIT_STATUS_LABEL: Record<string, string> = {
  M: "已修改",
  A: "新增",
  U: "未跟踪",
  "?": "未跟踪",
  R: "重命名",
  D: "已删除",
  C: "合并冲突",
};

const MAX_COMPACT_CHAIN = 8;

const BIDI_AND_ZERO_WIDTH_RE = /[\u061c\u200b-\u200f\u202a-\u202e\u2060\u2066-\u2069\ufeff]/g;

/** 将 BiDi 控制符与零宽不可见字符转为显式 [U+XXXX] 占位，防止文件名欺骗。 */
export function sanitizeBidiDisplay(text: string): string {
  return text.replace(
    BIDI_AND_ZERO_WIDTH_RE,
    (ch) => `[U+${(ch.codePointAt(0) ?? 0).toString(16).toUpperCase().padStart(4, "0")}]`,
  );
}

/** 解析 Git 重命名显示路径（兼容 `old => new` 与 `dir/{old => new}/file`），返回目标新路径。 */
export function resolveGitTargetPath(path: string): string {
  if (/{[^{}]* => [^{}]*}/.test(path)) {
    const resolved = path.replace(/{[^{}]* => ([^{}]*)}/g, "$1").replace(/\/{2,}/g, "/");
    return resolved.replace(/^\/+/, "");
  }
  const arrow = path.lastIndexOf(" => ");
  if (arrow >= 0) return path.slice(arrow + 4);
  return path;
}

export function gitStatusLabel(code: string, staged?: boolean): string {
  const base = GIT_STATUS_LABEL[code] ?? "已变更";
  return staged ? `${base}（已暂存）` : base;
}

export function gitStatusTitle(entry: FileEntry): string {
  if (!entry.git_status) return "";
  if (entry.is_dir) return `目录内含${GIT_STATUS_LABEL[entry.git_status] ?? "未提交改动"}`;
  return gitStatusLabel(entry.git_status, entry.git_staged);
}

export function filterVisibleEntries(
  entries: readonly FileEntry[],
  filter: FileTreeFilter,
): FileEntry[] {
  return entries.filter((entry) => {
    if (!filter.showHidden && entry.name.startsWith(".")) return false;
    if (filter.dirtyOnly && !entry.git_status) return false;
    return true;
  });
}

/** 合并连续单子目录链（类似 VS Code Compact Folders），仅在已展开且目录子项已加载时压缩显示；遇环立即止步。 */
export function resolveCompactFolderChain(
  entry: FileEntry,
  tree: Record<string, FileEntry[]>,
  expanded: Record<string, boolean>,
  filter: FileTreeFilter,
  ancestors: ReadonlySet<string> = new Set(),
): CompactFolderNode {
  const seen = new Set<string>(ancestors);
  const chain: FileEntry[] = [entry];
  let cur = entry;
  if (!seen.has(entry.path)) {
    seen.add(entry.path);
    while (chain.length < MAX_COMPACT_CHAIN && expanded[cur.path]) {
      const rawChildren = tree[cur.path];
      if (!rawChildren) break;
      const visible = filterVisibleEntries(rawChildren, filter);
      const only = visible.length === 1 ? visible[0] : undefined;
      if (!only || !only.is_dir || !expanded[only.path] || seen.has(only.path)) break;
      seen.add(only.path);
      chain.push(only);
      cur = only;
    }
  }
  return {
    chain,
    tail: cur,
    label: chain.map((item) => item.name).join(" / "),
    gitStatus: cur.git_status ?? entry.git_status,
    gitIgnored: Boolean(cur.git_ignored || entry.git_ignored),
  };
}

/** 按父目录直接从目录缓存查找文件条目，避免整树重建索引 Map。 */
export function findTreeEntry(
  tree: Record<string, FileEntry[]>,
  filePath: string,
): FileEntry | undefined {
  const slash = filePath.lastIndexOf("/");
  const parent = slash >= 0 ? filePath.slice(0, slash) : "";
  return tree[parent]?.find((item) => item.path === filePath);
}

/** 移除指定目录及其所有子路径键，未命中时返回原引用避免冗余重绘。 */
export function pruneRecordByPrefix<T>(record: Record<string, T>, rel: string): Record<string, T> {
  const prefix = `${rel}/`;
  let changed = false;
  const next: Record<string, T> = {};
  for (const [k, v] of Object.entries(record)) {
    if (k === rel || k.startsWith(prefix)) changed = true;
    else next[k] = v;
  }
  return changed ? next : record;
}

/** 仅保留指定目录键的缓存，清理已折叠目录的陈旧子项。 */
export function pruneTreeToKeys(
  tree: Record<string, FileEntry[]>,
  keep: ReadonlySet<string>,
): Record<string, FileEntry[]> {
  let pruned = false;
  const next: Record<string, FileEntry[]> = {};
  for (const [dir, entries] of Object.entries(tree)) {
    if (keep.has(dir)) next[dir] = entries;
    else pruned = true;
  }
  return pruned ? next : tree;
}

/** 将工作区相对目录路径拆为从顶层到目标目录的各级祖先路径链。 */
export function ancestorDirPaths(dirPath: string): string[] {
  const parts = dirPath
    .trim()
    .replace(/^\/+|\/+$/g, "")
    .split("/")
    .filter(Boolean);
  return parts.map((_, idx) => parts.slice(0, idx + 1).join("/"));
}

/** 将目标目录集合标记为展开；全部已展开时返回原引用避免冗余重绘。 */
export function markDirsExpanded(
  prev: Record<string, boolean>,
  dirs: readonly string[],
): Record<string, boolean> {
  const missing = dirs.filter((dir) => !prev[dir]);
  if (missing.length === 0) return prev;
  const next = { ...prev };
  for (const dir of missing) next[dir] = true;
  return next;
}

/** 定位到目标目录：展开其全部祖先与自身，并收起目标目录之下的已展开子目录以便一眼看清当前层内容。 */
export function expandToTargetDir(
  prev: Record<string, boolean>,
  chainDirs: readonly string[],
): Record<string, boolean> {
  const target = chainDirs[chainDirs.length - 1];
  if (!target) return prev;
  const prefix = `${target}/`;
  let changed = false;
  const next: Record<string, boolean> = {};
  for (const [dir, open] of Object.entries(prev)) {
    if (open && dir.startsWith(prefix)) {
      changed = true;
    } else {
      next[dir] = open;
    }
  }
  for (const dir of chainDirs) {
    if (!next[dir]) {
      next[dir] = true;
      changed = true;
    }
  }
  return changed ? next : prev;
}

type SymbolIconsMod = typeof import("@react-symbols/icons/utils");

let cachedSymbolIcons: SymbolIconsMod | null = null;
let loadingSymbolIcons: Promise<SymbolIconsMod> | null = null;

/** @react-symbols/icons 按需动态加载共享 Hook，避免工作区主分包静态内嵌整套文件图标库。 */
export function useSymbolIcons(): SymbolIconsMod | null {
  const [mod, setMod] = useState<SymbolIconsMod | null>(cachedSymbolIcons);
  useEffect(() => {
    if (cachedSymbolIcons) {
      if (mod !== cachedSymbolIcons) setMod(cachedSymbolIcons);
      return;
    }
    let alive = true;
    loadingSymbolIcons ??= import("@react-symbols/icons/utils").then((m) => {
      cachedSymbolIcons = m;
      return m;
    });
    void loadingSymbolIcons.then(
      (m) => {
        if (alive) setMod(m);
      },
      () => {
        loadingSymbolIcons = null;
      },
    );
    return () => {
      alive = false;
    };
  }, [mod]);
  return mod;
}

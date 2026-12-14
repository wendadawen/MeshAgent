// 文件树纯辅助函数：隐藏点文件/仅看改动过滤、单子目录自动折叠链（Compact Folders）、Git 状态文案与路径引用格式。

import type { FileEntry } from "../../state/types";

export interface FileTreeFilter {
  dirtyOnly: boolean;
  showHidden: boolean;
}

export interface CompactFolderNode {
  chain: FileEntry[];
  tail: FileEntry;
  label: string;
  gitStatus?: string;
  gitIgnored: boolean;
}

const GIT_STATUS_LABEL: Record<string, string> = {
  M: "已修改",
  A: "已暂存新增",
  U: "未跟踪新文件",
  R: "已重命名",
  D: "已删除",
  C: "合并冲突",
};

const MAX_COMPACT_CHAIN = 8;

export function gitStatusTitle(entry: FileEntry): string {
  if (!entry.git_status) return "";
  if (entry.is_dir) return `目录内含${GIT_STATUS_LABEL[entry.git_status] ?? "未提交改动"}`;
  const base = GIT_STATUS_LABEL[entry.git_status] ?? "未提交改动";
  return entry.git_staged ? `${base}（已暂存）` : base;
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

/** 有界并发执行器：按最大并发度依次消费任务，单任务失败不打断其余任务，整体承诺始终结束。 */
export function runWithConcurrency<T>(
  items: readonly T[],
  limit: number,
  worker: (item: T) => Promise<void>,
  shouldContinue: () => boolean,
): Promise<void> {
  if (items.length === 0) return Promise.resolve();
  let cursor = 0;
  const count = Math.min(Math.max(1, limit), items.length);
  const loop = async () => {
    while (cursor < items.length && shouldContinue()) {
      const item = items[cursor++]!;
      try {
        await worker(item);
      } catch {
        // 调用方负责上报；这里只避免未处理拒绝打断其余目录。
      }
    }
  };
  return Promise.all(Array.from({ length: count }, () => loop())).then(() => undefined);
}

/** 构造插入聊天输入框的工作区文件引用（含可选行号范围）。 */
export function formatFileMention(path: string, line?: number, endLine?: number): string {
  if (!line || line <= 0) return `@${path}`;
  if (endLine && endLine > line) return `@${path}:L${line}-L${endLine}`;
  return `@${path}:L${line}`;
}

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

/** 合并连续单子目录链（类似 VS Code Compact Folders），仅在已展开且目录子项已加载时压缩显示。 */
export function resolveCompactFolderChain(
  entry: FileEntry,
  tree: Record<string, FileEntry[]>,
  expanded: Record<string, boolean>,
  filter: FileTreeFilter,
): CompactFolderNode {
  const chain: FileEntry[] = [entry];
  let cur = entry;
  while (chain.length < MAX_COMPACT_CHAIN && expanded[cur.path]) {
    const rawChildren = tree[cur.path];
    if (!rawChildren) break;
    const visible = filterVisibleEntries(rawChildren, filter);
    const only = visible.length === 1 ? visible[0] : undefined;
    if (!only || !only.is_dir || !expanded[only.path]) break;
    chain.push(only);
    cur = only;
  }
  return {
    chain,
    tail: cur,
    label: chain.map((item) => item.name).join(" / "),
    gitStatus: cur.git_status ?? entry.git_status,
    gitIgnored: Boolean(cur.git_ignored || entry.git_ignored),
  };
}

/** 构造插入聊天输入框的工作区文件引用（含可选行号范围）。 */
export function formatFileMention(path: string, line?: number, endLine?: number): string {
  if (!line || line <= 0) return `@${path}`;
  if (endLine && endLine > line) return `@${path}:L${line}-L${endLine}`;
  return `@${path}:L${line}`;
}

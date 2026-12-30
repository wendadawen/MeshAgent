// Git 变更文件目录树构建器：将扁平路径按目录分层并折叠单子目录链（仿 VS Code 紧凑目录树）。

import { resolveGitTargetPath } from "./filesTreeHelpers";

export interface GitFileTreeFolder<T> {
  kind: "dir";
  key: string;
  label: string;
  fileCount: number;
  children: GitFileTreeNode<T>[];
}

export interface GitFileTreeLeaf<T> {
  kind: "file";
  key: string;
  name: string;
  item: T;
}

export type GitFileTreeNode<T> = GitFileTreeFolder<T> | GitFileTreeLeaf<T>;

interface MutableFolder<T> {
  name: string;
  key: string;
  dirs: Map<string, MutableFolder<T>>;
  files: GitFileTreeLeaf<T>[];
}

function cmpName(a: string, b: string): number {
  return a.localeCompare(b, undefined, { numeric: true, sensitivity: "base" });
}

function splitLeafName(rawPath: string, targetPath: string): { dirs: string[]; name: string } {
  const cleanTarget = targetPath.replace(/^\/+|\/+$/g, "");
  const parts = cleanTarget ? cleanTarget.split("/").filter(Boolean) : [];
  if (parts.length <= 1) {
    return { dirs: [], name: rawPath.includes(" => ") ? rawPath : (parts[0] ?? rawPath) };
  }
  const dirs = parts.slice(0, -1);
  const leaf = parts[parts.length - 1]!;
  if (!rawPath.includes(" => ")) {
    return { dirs, name: leaf };
  }
  const [oldRaw] = rawPath.split(" => ", 2);
  const oldClean = (oldRaw ?? "").replace(/[{}]/g, "").trim();
  const oldLeaf = oldClean.split("/").pop() || oldClean;
  return {
    dirs,
    name: oldLeaf && oldLeaf !== leaf ? `${oldLeaf} → ${leaf}` : leaf,
  };
}

function finalizeFolder<T>(folder: MutableFolder<T>): GitFileTreeFolder<T> {
  let cur = folder;
  let label = folder.name;
  let key = folder.key;
  // 折叠仅有唯一子目录且无直属文件的链路（如 clients -> ui -> src 压为 clients/ui/src）。
  while (cur.files.length === 0 && cur.dirs.size === 1) {
    const only = cur.dirs.values().next().value as MutableFolder<T>;
    label = `${label}/${only.name}`;
    key = only.key;
    cur = only;
  }
  const subFolders = [...cur.dirs.values()]
    .map((child) => finalizeFolder(child))
    .sort((a, b) => cmpName(a.label, b.label));
  const files = [...cur.files].sort((a, b) => cmpName(a.name, b.name));
  const fileCount = files.length + subFolders.reduce((sum, sub) => sum + sub.fileCount, 0);
  return {
    kind: "dir",
    key,
    label,
    fileCount,
    children: [...subFolders, ...files],
  };
}

/** 将扁平变更文件列表构造成按目录分组且单链压缩的树节点列表（目录在前、文件在后）。 */
export function buildGitFileTree<T>(
  items: readonly T[],
  getPath: (item: T) => string,
  getKey: (item: T, index: number) => string,
): GitFileTreeNode<T>[] {
  const root: MutableFolder<T> = { name: "", key: "", dirs: new Map(), files: [] };

  items.forEach((item, index) => {
    const rawPath = getPath(item);
    const target = resolveGitTargetPath(rawPath);
    const { dirs, name } = splitLeafName(rawPath, target);
    let cur = root;
    let prefix = "";
    for (const seg of dirs) {
      prefix = prefix ? `${prefix}/${seg}` : seg;
      let next = cur.dirs.get(seg);
      if (!next) {
        next = { name: seg, key: prefix, dirs: new Map(), files: [] };
        cur.dirs.set(seg, next);
      }
      cur = next;
    }
    cur.files.push({ kind: "file", key: getKey(item, index), name, item });
  });

  const folders = [...root.dirs.values()]
    .map((child) => finalizeFolder(child))
    .sort((a, b) => cmpName(a.label, b.label));
  const rootFiles = [...root.files].sort((a, b) => cmpName(a.name, b.name));
  return [...folders, ...rootFiles];
}

/** 递归收集目录树中所有文件夹节点 key，供一键折叠/展开或大列表默认收起使用。 */
export function collectGitTreeDirKeys<T>(nodes: readonly GitFileTreeNode<T>[]): string[] {
  const out: string[] = [];
  const walk = (list: readonly GitFileTreeNode<T>[]) => {
    for (const node of list) {
      if (node.kind === "dir") {
        out.push(node.key);
        walk(node.children);
      }
    }
  };
  walk(nodes);
  return out;
}

// 工作区目录树状态 Hook：目录加载、刷新、脏目录自动展开、单子目录链展开、搜索防抖与目录定位高亮。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { SlotGuard } from "../../components/asyncHooks";
import { runWithConcurrency } from "../../lib/utils";
import { reportError, toError } from "../../state/errors";
import { isAbsoluteFilePath } from "../../state/linkRouter";
import { useMesh } from "../../state/store";
import type { FileEntry, FileSearchMatch, Session } from "../../state/types";
import { listWorkspaceFiles, loadGitGraph, searchWorkspaceFiles } from "../../state/workspace";
import { paneErrorText } from "./fileReviewHelpers";
import {
  ancestorDirPaths,
  expandToTargetDir,
  filterVisibleEntries,
  findTreeEntry,
  markDirsExpanded,
  pruneRecordByPrefix,
  pruneTreeToKeys,
} from "./filesTreeHelpers";

const MAX_DIRTY_AUTO_DEPTH = 4;
const MAX_DIRTY_AUTO_FETCH = 20;
const MAX_COMPACT_EXPAND_HOPS = 5;
const REFRESH_CONCURRENCY = 4;

const normalizeRelPath = (raw: string): string =>
  raw
    .trim()
    .replace(/\\/g, "/")
    .replace(/^(?:\.\/)+/, "")
    .replace(/\/+$/, "");

export function useFilesTree(opts: {
  session: Session;
  connected: boolean;
  active?: boolean;
  treeVisible?: boolean;
  guard: SlotGuard<string>;
}) {
  const { session, connected, active = true, treeVisible = true, guard } = opts;
  const visible = active && treeVisible;
  const [pages, setPages] = useState<Record<string, string | undefined>>({});
  const [tree, setTree] = useState<Record<string, FileEntry[]>>({});
  const [errors, setErrors] = useState<Record<string, { text: string; after?: string }>>({});
  const treeRef = useRef(tree);
  treeRef.current = tree;
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const expandedRef = useRef(expanded);
  expandedRef.current = expanded;
  const [dirtyOnly, setDirtyOnly] = useState(false);
  const [showHidden, setShowHidden] = useState(true);
  const [loadingDir, setLoadingDir] = useState<Record<string, boolean>>({});
  const [query, setQuery] = useState("");
  const [matches, setMatches] = useState<FileSearchMatch[] | null>(null);
  const [partial, setPartial] = useState(false);
  const [searching, setSearching] = useState(false);
  const [focusDir, setFocusDir] = useState<{ path: string; tick: number } | null>(null);
  const [revealTick, setRevealTick] = useState(0);
  const focusTickRef = useRef(0);
  const focusTimerRef = useRef<number | null>(null);
  const filterRef = useRef({ dirtyOnly, showHidden });
  filterRef.current = { dirtyOnly, showHidden };
  const dirtyRefreshRef = useRef(true);

  const clearFocusDir = useCallback(() => {
    if (focusTimerRef.current !== null) {
      window.clearTimeout(focusTimerRef.current);
      focusTimerRef.current = null;
    }
    setFocusDir(null);
  }, []);

  useEffect(() => clearFocusDir, [clearFocusDir]);

  const loadDir = useCallback(
    async (
      rel: string,
      loadOpts?: { silentMissing?: boolean; after?: string },
    ): Promise<FileEntry[] | null> => {
      const alive = guard.begin(`dir:${rel}`);
      setLoadingDir((prev) => ({ ...prev, [rel]: true }));
      setErrors((prev) => {
        if (!prev[rel]) return prev;
        const next = { ...prev };
        delete next[rel];
        return next;
      });
      try {
        const res = loadOpts?.after
          ? await listWorkspaceFiles(session.id, rel || null, loadOpts.after)
          : await listWorkspaceFiles(session.id, rel || null);
        if (!alive()) return null;
        const entries = loadOpts?.after
          ? [...(treeRef.current[rel] ?? []), ...res.entries]
          : res.entries;
        setPages((prev) => ({ ...prev, [rel]: res.next }));
        setTree((prev) => ({ ...prev, [rel]: entries }));
        return entries;
      } catch (err) {
        if (alive()) {
          if (loadOpts?.silentMissing && rel !== "" && toError(err).code === "path_not_found") {
            setExpanded((prev) => pruneRecordByPrefix(prev, rel));
            setTree((prev) => pruneRecordByPrefix(prev, rel));
          } else {
            const failed = { text: paneErrorText(err), after: loadOpts?.after };
            setErrors((prev) => ({ ...prev, [rel]: failed }));
          }
        }
        return null;
      } finally {
        if (alive()) setLoadingDir((prev) => ({ ...prev, [rel]: false }));
      }
    },
    [session.id, guard],
  );

  const refreshOpenDirs = useCallback(() => {
    dirtyRefreshRef.current = false;
    const alive = guard.begin("refresh");
    const openDirs = Object.entries(expandedRef.current)
      .filter(([dir, open]) => dir !== "" && open)
      .map(([dir]) => dir);
    // 同步清理非展开目录的旧缓存，避免后续再次展开时展示过期文件或 Git 状态。
    setTree((prev) => pruneTreeToKeys(prev, new Set(["", ...openDirs])));
    void runWithConcurrency(
      ["", ...openDirs],
      REFRESH_CONCURRENCY,
      async (dir) => {
        if (dir !== "" && !expandedRef.current[dir]) return;
        await loadDir(dir, { silentMissing: dir !== "" });
      },
      alive,
    );
  }, [guard, loadDir]);

  // 隐藏态（切走标签或打开文件预览）不扇出目录树 RPC；等切回可见文件树再补刷新。
  // StrictMode 首轮 cleanup 会清空 slot guard 使在途请求失效，若根目录尚未落盘则回置脏标记确保二轮补发。
  useEffect(() => {
    if (!connected) {
      dirtyRefreshRef.current = true;
      return;
    }
    if (!visible) {
      dirtyRefreshRef.current = true;
      return;
    }
    if (dirtyRefreshRef.current || !treeRef.current[""]) refreshOpenDirs();
    return () => {
      if (!treeRef.current[""]) dirtyRefreshRef.current = true;
    };
  }, [refreshOpenDirs, connected, visible]);

  // 订阅 store 实时状态（绕过 Workspace Panel memo 对 session.status 的隔离），回合结束时按标签可见性刷新或标记脏态。
  const liveStatus = useMesh(
    (s) => s.sessions.find((x) => x.id === session.id)?.status ?? session.status,
  );
  const isSessionBusy = liveStatus === "running" || liveStatus === "waiting_approval";
  const prevBusyRef = useRef(isSessionBusy);
  useEffect(() => {
    const wasBusy = prevBusyRef.current;
    prevBusyRef.current = isSessionBusy;
    if (wasBusy && !isSessionBusy && connected) {
      if (active) refreshOpenDirs();
      else dirtyRefreshRef.current = true;
    }
  }, [isSessionBusy, connected, active, refreshOpenDirs]);

  // 开启「仅看改动」时优先直接消费后端 dirty_dirs 一次性展开全部嵌套脏目录；非 Git 目录回落有界 BFS。
  const expandDirtyDirs = useCallback(async () => {
    const alive = guard.begin("dirty");
    try {
      const graph = await loadGitGraph(session.id, 1, null, null);
      if (!alive()) return;
      const rootEntries = treeRef.current[""];
      const topDirtySet = rootEntries
        ? new Set(rootEntries.filter((e) => e.is_dir && e.git_status).map((e) => e.path))
        : null;
      const dirtyDirs = (graph.dirty_dirs ?? []).filter((dir) => {
        if (!topDirtySet) return true;
        const top = dir.split("/")[0] ?? dir;
        return topDirtySet.has(top);
      });
      const coveredTops = new Set(dirtyDirs.map((dir) => dir.split("/")[0] ?? dir));
      const allTopCovered = !topDirtySet || [...topDirtySet].every((top) => coveredTops.has(top));
      if (dirtyDirs.length > 0 && allTopCovered) {
        const ordered = [...dirtyDirs].sort(
          (a, b) => a.split("/").length - b.split("/").length || a.localeCompare(b),
        );
        const validDirs = new Set<string>(Object.keys(treeRef.current));
        await runWithConcurrency(
          ordered,
          REFRESH_CONCURRENCY,
          async (dir) => {
            if (!treeRef.current[dir]) {
              const entries = await loadDir(dir, { silentMissing: true });
              if (entries !== null) validDirs.add(dir);
            }
          },
          alive,
        );
        // 仅展开实际存在且已加载成功的脏目录，避免把已剪除的失效目录重新标为展开。
        if (alive()) {
          const valid = ordered.filter((dir) => validDirs.has(dir));
          if (valid.length > 0) setExpanded((prev) => markDirsExpanded(prev, valid));
        }
        return;
      }
    } catch {
      // 非 Git 仓库时静默回退至有界 BFS
    }
    let fetched = 0;
    const queue: Array<{ dir: string; depth: number }> = [{ dir: "", depth: 0 }];
    const visited = new Set<string>([""]);
    const toExpand: string[] = [];

    while (queue.length > 0) {
      if (!alive()) return;
      const cur = queue.shift();
      if (!cur) break;
      let entries: FileEntry[] | undefined = treeRef.current[cur.dir];
      if (!entries) {
        if (fetched >= MAX_DIRTY_AUTO_FETCH) continue;
        fetched += 1;
        const loaded = await loadDir(cur.dir);
        if (!alive()) return;
        if (!loaded) continue;
        entries = loaded;
      }
      if (cur.dir !== "") toExpand.push(cur.dir);
      if (cur.depth >= MAX_DIRTY_AUTO_DEPTH) continue;
      for (const entry of entries) {
        if (entry.is_dir && entry.git_status && !visited.has(entry.path)) {
          visited.add(entry.path);
          queue.push({ dir: entry.path, depth: cur.depth + 1 });
        }
      }
    }

    if (toExpand.length > 0 && alive()) setExpanded((prev) => markDirsExpanded(prev, toExpand));
  }, [guard, loadDir, session.id]);

  useEffect(() => {
    const q = query.trim();
    if (!q || !connected) {
      guard.invalidate("search");
      if (!q) setMatches(null);
      setSearching(false);
      return;
    }
    const alive = guard.begin("search");
    const timer = window.setTimeout(() => {
      if (!alive()) return;
      setSearching(true);
      void searchWorkspaceFiles(session.id, q)
        .then((res) => {
          if (alive()) {
            setMatches(res.matches);
            setPartial(res.truncated);
          }
        })
        .catch((err) => {
          if (alive()) {
            setMatches(null);
            reportError(err);
          }
        })
        .finally(() => {
          if (alive()) setSearching(false);
        });
    }, 220);
    return () => {
      window.clearTimeout(timer);
      guard.invalidate("search");
    };
  }, [query, connected, session.id, guard]);

  const expandSingleChain = useCallback(
    async (startPath: string, alive: () => boolean, ancestors: Set<string>) => {
      const visited = new Set<string>(ancestors);
      if (visited.has(startPath)) return;
      visited.add(startPath);
      let curPath = startPath;
      for (let hop = 0; hop < MAX_COMPACT_EXPAND_HOPS; hop += 1) {
        const entries = treeRef.current[curPath] ?? (await loadDir(curPath));
        if (!entries || !alive()) return;
        const visible = filterVisibleEntries(entries, filterRef.current);
        const only = visible.length === 1 ? visible[0] : undefined;
        if (!only || !only.is_dir || only.git_ignored || visited.has(only.path)) return;
        visited.add(only.path);
        setExpanded((prev) => (prev[only.path] ? prev : { ...prev, [only.path]: true }));
        curPath = only.path;
      }
      if (!treeRef.current[curPath] && alive()) await loadDir(curPath);
    },
    [loadDir],
  );

  const toggleDirChain = useCallback(
    (chain: FileEntry[], ancestors: Set<string>) => {
      const head = chain[0];
      if (!head) return;
      clearFocusDir();
      guard.invalidate("revealFile");
      const alive = guard.begin("chain");
      if (expandedRef.current[head.path]) {
        // 收起时同步作废在途目录加载槽位并清理 loadingDir，避免过期回包污染缓存。
        for (const item of chain) guard.invalidate(`dir:${item.path}`);
        setLoadingDir((prev) => {
          const next = { ...prev };
          for (const item of chain) next[item.path] = false;
          return next;
        });
        setExpanded((prev) => {
          const next = { ...prev };
          for (const item of chain) next[item.path] = false;
          expandedRef.current = next;
          return next;
        });
        return;
      }
      setExpanded((prev) => {
        const next = { ...prev, [head.path]: true };
        expandedRef.current = next;
        return next;
      });
      void expandSingleChain(head.path, alive, ancestors);
    },
    [clearFocusDir, expandSingleChain, guard],
  );

  const revealDir = useCallback(
    async (dirPath: string) => {
      const chainDirs = ancestorDirPaths(dirPath);
      const target = chainDirs[chainDirs.length - 1];
      if (!target) return;
      const alive = guard.begin("reveal");
      guard.invalidate("revealFile");
      guard.invalidate("search");
      guard.invalidate("dirty");
      guard.invalidate("chain");
      clearFocusDir();
      setQuery("");
      setMatches(null);
      setSearching(false);
      setDirtyOnly(false);
      if (target.split("/").some((part) => part.startsWith("."))) setShowHidden(true);
      const tick = (focusTickRef.current += 1);
      setExpanded((prev) => {
        const next = expandToTargetDir(prev, chainDirs);
        expandedRef.current = next;
        return next;
      });
      setFocusDir({ path: target, tick });

      const missing = ["", ...chainDirs].filter((dir) => !treeRef.current[dir]);
      if (missing.length > 0) {
        await runWithConcurrency(
          missing,
          REFRESH_CONCURRENCY,
          async (dir) => {
            await loadDir(dir);
          },
          alive,
        );
      }
      if (!alive()) return;
      focusTimerRef.current = window.setTimeout(() => {
        focusTimerRef.current = null;
        setFocusDir((prev) => (prev?.tick === tick ? null : prev));
      }, 2400);
    },
    [guard, loadDir, clearFocusDir],
  );

  /** 打开或切换工作区文件时，静默展开其所有祖先目录并补齐缺失目录缓存，使左侧目录树与当前文件保持同步。 */
  const revealFile = useCallback(
    async (filePath: string, revealOpts?: { deleted?: boolean }) => {
      if (!filePath || isAbsoluteFilePath(filePath)) return;
      const normalized = normalizeRelPath(filePath);
      if (!normalized) return;
      const alive = guard.begin("revealFile");
      if (normalized.split("/").some((part) => part.startsWith("."))) setShowHidden(true);
      // 若文件已直接出现在根列表（如单测扁平目录），无需展开虚拟祖先目录，直接触发定位即可。
      if (treeRef.current[""]?.some((item) => !item.is_dir && item.path === normalized)) {
        setRevealTick((t) => t + 1);
        return;
      }
      const slash = normalized.lastIndexOf("/");
      const parentDir = slash > 0 ? normalized.slice(0, slash) : "";
      const chainDirs = parentDir ? ancestorDirPaths(parentDir) : [];
      if (chainDirs.length > 0) {
        setExpanded((prev) => {
          const next = markDirsExpanded(prev, chainDirs);
          expandedRef.current = next;
          return next;
        });
      }
      const dirsToFetch: string[] = [];
      for (const dir of ["", ...chainDirs]) {
        if (!treeRef.current[dir]) dirsToFetch.push(dir);
      }
      if (
        !revealOpts?.deleted &&
        !dirsToFetch.includes(parentDir) &&
        treeRef.current[parentDir] &&
        !findTreeEntry(treeRef.current, normalized)
      ) {
        dirsToFetch.push(parentDir);
      }
      if (dirsToFetch.length > 0) {
        await runWithConcurrency(
          dirsToFetch,
          REFRESH_CONCURRENCY,
          async (dir) => {
            await loadDir(dir, { silentMissing: true });
          },
          alive,
        );
      }
      if (!alive()) return;
      setRevealTick((t) => t + 1);
    },
    [guard, loadDir],
  );

  const collapseAllDirs = useCallback(() => {
    clearFocusDir();
    guard.invalidate("revealFile");
    guard.invalidate("dirty");
    guard.invalidate("chain");
    expandedRef.current = {};
    setExpanded({});
  }, [clearFocusDir, guard]);

  const toggleDirtyOnly = useCallback(() => {
    const next = !filterRef.current.dirtyOnly;
    setDirtyOnly(next);
    if (next) void expandDirtyDirs();
    else guard.invalidate("dirty");
  }, [expandDirtyDirs, guard]);

  const hasExpanded = useMemo(() => Object.values(expanded).some(Boolean), [expanded]);
  const filter = useMemo(() => ({ dirtyOnly, showHidden }), [dirtyOnly, showHidden]);

  return {
    tree,
    treeRef,
    pages,
    errors,
    // 「加载更多」和失败后的「重试」是同一个动作：失败时按失败那次的位置重读。
    loadMore: (rel: string) =>
      void loadDir(rel, { after: errors[rel] ? errors[rel].after : pages[rel] }),
    expanded,
    loadingDir,
    dirtyOnly,
    showHidden,
    setShowHidden,
    query,
    setQuery,
    matches,
    partial,
    searching,
    focusDir,
    clearFocusDir,
    revealTick,
    hasExpanded,
    filter,
    refreshOpenDirs,
    toggleDirChain,
    revealDir,
    revealFile,
    collapseAllDirs,
    toggleDirtyOnly,
  };
}

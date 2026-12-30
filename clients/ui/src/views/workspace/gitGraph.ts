// 提交已按拓扑排序。每条轨道记住要连到哪个父提交，颜色随分支走，而不是随行号走。
import type { GitBranchInfo, GitCommitInfo } from "../../state/types";

type Track = { target: string; color: number };
type Edge = { from: number; to: number; color: number; part: "in" | "out" | "through" };

export interface GraphRow {
  commit: GitCommitInfo;
  lane: number;
  color: number;
  columns: number;
  edges: Edge[];
}

export function layoutGitGraph(commits: GitCommitInfo[]): GraphRow[] {
  const visible = new Set(commits.map((c) => c.sha));
  const tracks: (Track | null)[] = [];
  let nextColor = 0;
  const freeLane = (reserved = -1) => {
    let lane = 0;
    while (lane === reserved || tracks[lane]) lane++;
    return lane;
  };
  const newColor = (lane: number) => (lane === 0 ? 0 : 1 + (nextColor++ % 5));

  return commits.map((commit) => {
    const incoming = tracks.findIndex((t) => t?.target === commit.sha);
    const lane = incoming < 0 ? freeLane() : incoming;
    const color = tracks[lane]?.color ?? newColor(lane);
    const edges: Edge[] = [];
    const before = tracks.length;

    // 每条跨过本行的线都要画；多个子提交在真正共同的父节点处汇合。
    tracks.forEach((track, from) => {
      if (!track) return;
      if (track.target === commit.sha) {
        edges.push({ from, to: lane, color: track.color, part: "in" });
        tracks[from] = null;
      } else {
        edges.push({ from, to: from, color: track.color, part: "through" });
      }
    });

    // 第一父提交沿用当前轨道。搜索结果没有给出的父节点不接到下一条无关记录。
    const [first, ...others] = commit.parents;
    if (first && visible.has(first)) {
      const shared = tracks.findIndex((t) => t?.target === first);
      // 多个独立分支尖端指向同一个父节点时，复用已有的线，不为每个尖端永久占一列。
      const to = incoming < 0 && shared >= 0 ? shared : lane;
      if (to === lane) tracks[lane] = { target: first, color };
      edges.push({ from: lane, to, color, part: "out" });
    }
    for (const parent of others) {
      if (!visible.has(parent)) continue;
      let to = tracks.findIndex((t) => t?.target === parent);
      if (to < 0) {
        // 过滤掉第一父提交时，也不要把旁支误画成主线的延续。
        to = freeLane(lane);
        tracks[to] = { target: parent, color: newColor(to) };
      }
      edges.push({ from: lane, to, color: tracks[to]!.color, part: "out" });
    }
    while (tracks.length && !tracks.at(-1)) tracks.pop();
    return { commit, lane, color, edges, columns: Math.max(before, lane + 1, tracks.length) };
  });
}

function branchTrackMeta(b: { ahead: number; behind: number }): string | undefined {
  const track = [b.ahead > 0 ? `↑${b.ahead}` : "", b.behind > 0 ? `↓${b.behind}` : ""]
    .filter(Boolean)
    .join(" ");
  return track || undefined;
}

function branchOptionMeta(b: {
  current?: boolean;
  ahead: number;
  behind: number;
}): string | undefined {
  const parts = [b.current ? "当前" : "", branchTrackMeta(b)].filter(Boolean);
  return parts.length > 0 ? parts.join(" · ") : undefined;
}

/** 默认分支哨兵值：由后端按当前检出 HEAD 解析默认分支，无需二次往返即可直接加载当前分支提交。 */
export const CURRENT_BRANCH_VALUE = "HEAD";

/** 构造 Git 分支下拉分组（当前分支 / 本地分支 / 远程分支 / 全部分支）；当前状态放入次级 meta，避免顶栏出现误导星号。 */
export function buildBranchGroups(branches: readonly GitBranchInfo[], currentBranch?: string) {
  const local = [...branches.filter((b) => !b.remote)].sort((a, b) =>
    a.current === b.current ? 0 : a.current ? -1 : 1,
  );
  const remote = branches.filter((b) => b.remote);
  const hasCurrentInLocal = Boolean(currentBranch && local.some((b) => b.name === currentBranch));
  const scopeOptions: { value: string; label: string; meta?: string }[] = [];
  if (!hasCurrentInLocal) {
    scopeOptions.push({
      value: CURRENT_BRANCH_VALUE,
      label: currentBranch || "当前分支",
      meta: currentBranch ? "当前" : undefined,
    });
  }
  scopeOptions.push({ value: "", label: "全部分支" });

  const groups: {
    label: string;
    options: { value: string; label: string; meta?: string }[];
  }[] = [{ label: "范围", options: scopeOptions }];
  if (local.length > 0) {
    groups.push({
      label: `本地分支 (${local.length})`,
      options: local.map((b) => ({
        value: b.name,
        label: b.name,
        meta: branchOptionMeta(b),
      })),
    });
  }
  if (remote.length > 0) {
    groups.push({
      label: `远程分支 (${remote.length})`,
      options: remote.map((b) => ({ value: b.name, label: b.name })),
    });
  }
  return groups;
}

export interface CompactCommitRef {
  key: string;
  label: string;
  remote?: string;
  title: string;
}

const KNOWN_REMOTES = ["origin", "upstream"] as const;

function bareRefName(ref: string): string {
  return ref.startsWith("HEAD -> ") ? ref.slice("HEAD -> ".length) : ref;
}

/** 合并同提交上已同步的本地与远程同名引用（如 `feat` 与 `origin/feat`），避免长分支名重复占满多行。 */
export function compactCommitRefs(refs: readonly string[]): CompactCommitRef[] {
  if (refs.length === 0) return [];
  const consumed = new Set<number>();
  const out: CompactCommitRef[] = [];

  for (let i = 0; i < refs.length; i += 1) {
    if (consumed.has(i)) continue;
    const ref = refs[i]!;
    const bare = bareRefName(ref);
    const isTag = ref.startsWith("tag: ");
    const matchedRemotes: string[] = [];
    if (!isTag) {
      for (const remote of KNOWN_REMOTES) {
        const remoteFull = `${remote}/${bare}`;
        const matchIdx = refs.findIndex(
          (r, idx) => idx !== i && !consumed.has(idx) && r === remoteFull,
        );
        if (matchIdx >= 0) {
          consumed.add(matchIdx);
          matchedRemotes.push(remote);
        }
      }
    }
    const remoteText = matchedRemotes.length > 0 ? matchedRemotes.join(",") : undefined;
    const title =
      matchedRemotes.length > 0
        ? [ref, ...matchedRemotes.map((r) => `${r}/${bare}`)].join(" · ")
        : ref;
    out.push({ key: ref, label: ref, remote: remoteText, title });
  }
  return out;
}

/** 构造分支总改动「对比基线」下拉分组（排除当前分支自身，本地优先、远程其次）。 */
export function buildCompareBaseGroups(
  branches: readonly GitBranchInfo[],
  currentBranch?: string | null,
) {
  const local = branches.filter((b) => !b.remote && b.name !== currentBranch);
  const remote = branches.filter((b) => b.remote && b.name !== currentBranch);
  const groups: {
    label: string;
    options: { value: string; label: string; meta?: string }[];
  }[] = [];
  if (local.length > 0) {
    groups.push({
      label: `本地分支 (${local.length})`,
      options: local.map((b) => ({ value: b.name, label: b.name, meta: branchTrackMeta(b) })),
    });
  }
  if (remote.length > 0) {
    groups.push({
      label: `远程分支 (${remote.length})`,
      options: remote.map((b) => ({ value: b.name, label: b.name })),
    });
  }
  return groups;
}

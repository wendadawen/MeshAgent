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

/** 默认分支哨兵值：由后端按当前检出 HEAD 解析默认分支，无需二次往返即可直接加载当前分支提交。 */
export const CURRENT_BRANCH_VALUE = "HEAD";

/** 构造 Git 分支下拉分组（当前分支 / 本地分支 / 远程分支 / 全部分支）。 */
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
      label: currentBranch ? `* ${currentBranch}` : "当前分支",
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
        label: b.current ? `* ${b.name}` : b.name,
        meta: branchTrackMeta(b),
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

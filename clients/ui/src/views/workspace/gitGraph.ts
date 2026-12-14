// 提交已按拓扑排序。每条轨道记住要连到哪个父提交，颜色随分支走，而不是随行号走。
import type { GitCommitInfo } from "../../state/types";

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

function normalizeDiffPath(raw: string): string {
  return raw
    .trim()
    .replace(/^"(.*)"$/, "$1")
    .replace(/\/{2,}/g, "/")
    .replace(/^\/+/, "");
}

function expandGitPathCandidates(filePath: string): string[] {
  const trimmed = filePath.trim();
  if (!trimmed) return [];
  const brace = /^(.*)\{(.*)\s+=>\s+(.*)\}(.*)$/.exec(trimmed);
  if (brace) {
    const [, prefix = "", from = "", to = "", suffix = ""] = brace;
    return [
      ...new Set(
        [
          normalizeDiffPath(`${prefix}${to}${suffix}`),
          normalizeDiffPath(`${prefix}${from}${suffix}`),
        ].filter(Boolean),
      ),
    ];
  }
  const arrow = trimmed.indexOf(" => ");
  if (arrow >= 0) {
    return [
      ...new Set(
        [
          normalizeDiffPath(trimmed.slice(arrow + 4)),
          normalizeDiffPath(trimmed.slice(0, arrow)),
        ].filter(Boolean),
      ),
    ];
  }
  return [normalizeDiffPath(trimmed)];
}

function sectionMatchesCandidates(sec: string, candidates: readonly string[]): boolean {
  const headLines = sec.split("\n", 8);
  const first = headLines[0] ?? "";
  if (first.startsWith("diff --cc ")) {
    return candidates.includes(normalizeDiffPath(first.slice("diff --cc ".length)));
  }
  if (first.startsWith("diff --combined ")) {
    return candidates.includes(normalizeDiffPath(first.slice("diff --combined ".length)));
  }
  if (!first.startsWith("diff --git ")) return false;
  for (const c of candidates) {
    if (
      first.endsWith(` b/${c}`) ||
      first.endsWith(` "b/${c}"`) ||
      first.startsWith(`diff --git a/${c} b/`) ||
      first.startsWith(`diff --git "a/${c}" `)
    ) {
      return true;
    }
  }
  for (let i = 1; i < headLines.length; i += 1) {
    const line = headLines[i] ?? "";
    if (line.startsWith("@@")) break;
    for (const prefix of [
      "rename from ",
      "rename to ",
      "copy from ",
      "copy to ",
      "--- a/",
      "+++ b/",
    ]) {
      if (
        line.startsWith(prefix) &&
        candidates.includes(normalizeDiffPath(line.slice(prefix.length)))
      ) {
        return true;
      }
    }
  }
  return false;
}

/** 按文件路径从完整 patch 中抽取单个文件的 diff 段落（支持重命名与合并提交头）；未命中返回 null。 */
export function filterDiffByFile(diff: string, filePath: string | null): string | null {
  if (!filePath) return diff;
  const candidates = expandGitPathCandidates(filePath);
  if (candidates.length === 0) return null;
  const sections = diff.split(/(?=^diff --(?:git|cc|combined) )/m);
  const matched = sections.filter((sec) => sectionMatchesCandidates(sec, candidates));
  return matched.length > 0 ? matched.join("") : null;
}

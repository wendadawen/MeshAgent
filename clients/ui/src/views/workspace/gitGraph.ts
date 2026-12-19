// 提交已按拓扑排序。每条轨道记住要连到哪个父提交，颜色随分支走，而不是随行号走。
import type { GitBranchInfo, GitCommitInfo, Session } from "../../state/types";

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

/** 解码 Git C-style 引号路径中的 `\ooo` 八进制字节（中文路径常被这样转义）。 */
function decodeGitQuoted(body: string): string {
  // 普通片段已经是 Unicode 字符串，只有连续的八进制字节需要 UTF-8 解码。
  return body.replace(/(?:\\[0-7]{3})+|\\[\\"nt]/g, (part) => {
    if (part.length === 2) return part === "\\n" ? "\n" : part === "\\t" ? "\t" : part.slice(1);
    const bytes = part
      .slice(1)
      .split("\\")
      .map((oct) => Number.parseInt(oct, 8));
    return new TextDecoder().decode(Uint8Array.from(bytes));
  });
}

function normalizeDiffPath(raw: string): string {
  const trimmed = raw.trim();
  const text =
    trimmed.length >= 2 && trimmed.startsWith('"') && trimmed.endsWith('"')
      ? decodeGitQuoted(trimmed.slice(1, -1))
      : trimmed;
  return text.replace(/\/{2,}/g, "/").replace(/^\/+/, "");
}

function stripDiffSide(path: string): string {
  const norm = normalizeDiffPath(path);
  if (norm.startsWith("a/") || norm.startsWith("b/")) return norm.slice(2);
  return norm;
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
  const combined = /^diff --(?:cc|combined) (.+)$/.exec(first);
  if (combined?.[1]) return candidates.includes(normalizeDiffPath(combined[1]));
  if (!first.startsWith("diff --git ")) return false;
  const paths: string[] = [];
  for (const line of headLines.slice(1)) {
    if (line.startsWith("@@")) break;
    const rename = /^(?:rename|copy) (?:from|to) (.*)$/.exec(line);
    if (rename?.[1]) paths.push(normalizeDiffPath(rename[1]));
    else if (line.startsWith("--- ") || line.startsWith("+++ ")) {
      if (line.slice(4) !== "/dev/null") paths.push(stripDiffSide(line.slice(4)));
    }
  }
  if (paths.length) return paths.some((path) => candidates.includes(path));
  // 无路径元数据（如仅模式变化）时，普通空格不是 Git 路径分隔符。
  const header = first.slice("diff --git ".length);
  const quoted = /^("(?:[^"\\]|\\.)*") ("(?:[^"\\]|\\.)*")$/.exec(header);
  if (quoted) return quoted.slice(1).some((path) => candidates.includes(stripDiffSide(path)));
  return candidates.some((path) => header === `a/${path} b/${path}`);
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

function branchTrackMeta(b: { ahead: number; behind: number }): string | undefined {
  const track = [b.ahead > 0 ? `↑${b.ahead}` : "", b.behind > 0 ? `↓${b.behind}` : ""]
    .filter(Boolean)
    .join(" ");
  return track || undefined;
}

/** 构造 Git 分支下拉分组（全部分支 / 本地分支 / 远程分支）。 */
export function buildBranchGroups(branches: readonly GitBranchInfo[]) {
  const local = [...branches.filter((b) => !b.remote)].sort((a, b) =>
    a.current === b.current ? 0 : a.current ? -1 : 1,
  );
  const remote = branches.filter((b) => b.remote);
  const groups: {
    label: string;
    options: { value: string; label: string; meta?: string }[];
  }[] = [{ label: "范围", options: [{ value: "", label: "全部分支" }] }];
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

/** 统计除当前会话外正在同一仓库工作的未归档会话数。 */
export function countConcurrentRepoSessions(
  allSessions: readonly Session[],
  sessionId: string,
  cwd: string | null | undefined,
  repoRoot: string | null | undefined,
): number {
  const myCwd = cwd?.trim();
  const root = repoRoot?.trim();
  if (!myCwd && !root) return 0;
  return allSessions.filter((s) => {
    if (s.id === sessionId || s.archived) return false;
    const other = s.cwd?.trim();
    if (!other) return false;
    if (myCwd && other === myCwd) return true;
    if (root && (other === root || other.startsWith(`${root}/`))) return true;
    return false;
  }).length;
}

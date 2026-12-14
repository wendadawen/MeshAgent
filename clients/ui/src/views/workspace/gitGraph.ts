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

/** 解码 Git C-style 引号路径中的 `\ooo` 八进制字节（中文路径常被这样转义）。 */
function decodeGitQuoted(body: string): string {
  const bytes: number[] = [];
  for (let i = 0; i < body.length; i += 1) {
    if (body[i] === "\\" && i + 1 < body.length) {
      const next = body[i + 1] ?? "";
      if (next === "\\" || next === '"') {
        bytes.push(next.charCodeAt(0));
        i += 1;
        continue;
      }
      if (next === "n") {
        bytes.push(10);
        i += 1;
        continue;
      }
      if (next === "t") {
        bytes.push(9);
        i += 1;
        continue;
      }
      const oct = /^[0-7]{3}/.exec(body.slice(i + 1));
      if (oct) {
        bytes.push(Number.parseInt(oct[0], 8));
        i += oct[0].length;
        continue;
      }
    }
    const code = body.charCodeAt(i);
    if (code <= 0xff) bytes.push(code);
    else for (const b of new TextEncoder().encode(body[i] ?? "")) bytes.push(b);
  }
  return new TextDecoder().decode(Uint8Array.from(bytes));
}

function normalizeDiffPath(raw: string): string {
  const trimmed = raw.trim();
  const text =
    trimmed.length >= 2 && trimmed.startsWith('"') && trimmed.endsWith('"')
      ? decodeGitQuoted(trimmed.slice(1, -1))
      : trimmed;
  return text.replace(/\/{2,}/g, "/").replace(/^\/+/, "");
}

function takeGitToken(input: string): { token: string; rest: string } | null {
  const s = input.trimStart();
  if (!s) return null;
  if (s.startsWith('"')) {
    let i = 1;
    while (i < s.length) {
      if (s[i] === "\\") {
        i += 2;
        continue;
      }
      if (s[i] === '"') return { token: s.slice(0, i + 1), rest: s.slice(i + 1) };
      i += 1;
    }
    return null;
  }
  const cut = s.search(/\s/);
  if (cut < 0) return { token: s, rest: "" };
  return { token: s.slice(0, cut), rest: s.slice(cut) };
}

function stripDiffSide(path: string): string {
  const norm = normalizeDiffPath(path);
  if (norm.startsWith("a/") || norm.startsWith("b/")) return norm.slice(2);
  return norm;
}

function diffHeaderPaths(first: string): string[] | null {
  if (first.startsWith("diff --git ")) {
    const a = takeGitToken(first.slice("diff --git ".length));
    if (!a) return [];
    const b = takeGitToken(a.rest);
    const paths = [stripDiffSide(a.token)];
    if (b?.token) paths.push(stripDiffSide(b.token));
    return paths;
  }
  if (first.startsWith("diff --cc ")) {
    return [stripDiffSide(first.slice("diff --cc ".length))];
  }
  if (first.startsWith("diff --combined ")) {
    return [stripDiffSide(first.slice("diff --combined ".length))];
  }
  return null;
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
  const headerPaths = diffHeaderPaths(first);
  if (!headerPaths) return false;
  if (headerPaths.some((path) => candidates.includes(path))) return true;
  for (let i = 1; i < headLines.length; i += 1) {
    const line = headLines[i] ?? "";
    if (line.startsWith("@@")) break;
    for (const prefix of ["rename from ", "rename to ", "copy from ", "copy to ", "--- ", "+++ "]) {
      if (!line.startsWith(prefix)) continue;
      if (candidates.includes(stripDiffSide(line.slice(prefix.length)))) return true;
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

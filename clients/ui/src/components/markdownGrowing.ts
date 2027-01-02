// 流式长列表与长表格：按组拆开各自解析，渲染时仍放进同一个列表或表格，写完的组不再重复解析。

/** 每组的列表项或表格行数。 */
const GROUP = 16;

const ITEM_RE = /^( *)([-*+]|\d{1,9}[.)])( +|$)(.*)$/;
const RULE_RE = /^ {0,3}(?:(?:- *){3,}|(?:\* *){3,}|(?:_ *){3,})$/;
/** 待办项的内容；下一行若是标题下划线，它就成了标题而不是待办。 */
const TASK_RE = /^\[[ xX]\] +\S/;
const UNDERLINE_RE = /^ +(?:-+|=+) *$/;
/** 列表或表格前紧贴的引导行；带这些记号的行可能跨块，不拆。 */
const UNSAFE_LEAD_RE = /[<|]|```|~~~|\$\$|\\\[|^ *>|^ {4}|^\t/m;
/** 明确是段落文字的行首。 */
const PLAIN_RE = /^(?:[\p{L}\p{N}]|\*\*|`[^`])/u;
const DELIMITER_RE = /^ {0,3}\|(?: *:?-+:? *\|)+ *$/;

export interface GrowingList {
  kind: "list";
  lead: string;
  ordered: boolean;
  start: number;
  task: boolean;
  groups: string[];
}

export interface GrowingTable {
  kind: "table";
  lead: string;
  head: string;
  groups: string[];
}

const indentOf = (line: string) => line.length - line.trimStart().length;

function splitLead(lines: readonly string[], at: number): string | null {
  const lead = lines.slice(0, at).join("\n").trimEnd();
  return UNSAFE_LEAD_RE.test(lead) ? null : lead;
}

/** 最后一组留 2 到 17 项，其余每 16 项一组。 */
function groupBounds(count: number): number[] {
  const bounds = [0];
  for (let i = GROUP; i <= count - 2; i += GROUP) bounds.push(i);
  return bounds;
}

function splitList(lines: readonly string[], at: number): GrowingList | null {
  const lead = splitLead(lines, at);
  const first = ITEM_RE.exec(lines[at]!)!;
  const marker = first[2]!;
  const ordered = marker.length > 1;
  // 紧贴段落的列表只有非空的无序项或 1. 才能另起，否则那一行仍是正文。
  const attached = at > 0 && lines[at - 1]!.trim() !== "";
  if (lead === null || (attached && (!first[4] || (ordered && Number.parseInt(marker, 10) !== 1))))
    return null;

  const items: number[] = [];
  let content = 0;
  let blanks = 0;
  let emptyItem = false;
  let task = false;
  let blanksBeforeItem = 0;
  for (let i = at; i < lines.length; i += 1) {
    const line = lines[i]!;
    if (line.trim() === "") {
      // 空列表项后面的空行会结束列表项，续行规则随之改变，不拆。
      if (emptyItem && i < lines.length - 1) return null;
      blanks += 1;
      continue;
    }
    const indent = indentOf(line);
    if (items.length > 0 && indent >= content) {
      emptyItem = false;
      continue;
    }
    const item = RULE_RE.test(line) ? null : ITEM_RE.exec(line);
    if (
      !item ||
      item[2]!.at(-1) !== marker.at(-1) ||
      item[2]!.length > 1 !== ordered ||
      indent > 3
    ) {
      // 正在输入下一个序号、点号还没到时，它暂时是上一项的续行，跟着最后一组。
      const prev = lines[i - 1] ?? "";
      const text = prev.slice(indentOf(prev)).replace(ITEM_RE, "$4");
      const typing = i === lines.length - 1 && /^\d{1,9}$/.test(line);
      if (typing && indentOf(prev) < content + 4 && PLAIN_RE.test(text) && !ITEM_RE.test(text))
        continue;
      return null;
    }
    const gap = item[3]!.length;
    content = indent + item[2]!.length + (gap >= 1 && gap <= 4 && item[4] ? gap : 1);
    if (items.length > 0 && lines[i - 1]!.trim() === "") blanksBeforeItem += 1;
    items.push(i);
    emptyItem = !item[4]!.trim();
    task ||= TASK_RE.test(item[4]!) && !UNDERLINE_RE.test(lines[i + 1] ?? "");
  }

  // 松散与否由整个列表决定：项之间有空行就全都松散；只有项内有空行时看不准，不分组。
  const loose = blanksBeforeItem > 0;
  const bounds = blanks > 0 && !loose ? [0] : groupBounds(items.length);
  const groups = bounds.map((from, g) => {
    const to = bounds[g + 1];
    const end = to === undefined ? lines.length : items[to]!;
    const second = items[from + 1];
    if (bounds.length === 1 || !loose || second === undefined || second >= end)
      return lines.slice(items[from], end).join("\n");
    return [...lines.slice(items[from], second), "", ...lines.slice(second, end)].join("\n");
  });
  return {
    kind: "list",
    lead,
    ordered,
    start: ordered ? Number.parseInt(marker, 10) : 1,
    task,
    groups,
  };
}

const cellCount = (row: string) => row.replace(/\\\|/g, "").split("|").length;

function splitTable(lines: readonly string[], at: number): GrowingTable | null {
  const lead = splitLead(lines, at);
  const header = lines[at]!;
  const delimiter = lines[at + 1]!;
  const rows = lines.slice(at + 2);
  if (lead === null || !rows[0] || cellCount(header.trimEnd()) !== cellCount(delimiter.trimEnd()))
    return null;
  // 刚换行时末尾是空串，其余每行都必须明确是表格行。
  if (rows.some((row, i) => !/^ {0,3}\|/.test(row) && (row !== "" || i < rows.length - 1)))
    return null;
  const head = `${header}\n${delimiter}`;
  const bounds = groupBounds(rows.length);
  return {
    kind: "table",
    lead,
    head,
    groups: bounds.map((from, g) => `${head}\n${rows.slice(from, bounds[g + 1]).join("\n")}`),
  };
}

/** 整块就是一个列表或表格（前面可带一行引导语）时拆组；拿不准的返回 null，照旧整块解析。 */
export function splitGrowing(source: string): GrowingList | GrowingTable | null {
  if (source.includes("\t")) return null;
  const lines = source.split("\n");
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    if (/^ {0,3}\|/.test(line) && DELIMITER_RE.test(lines[i + 1] ?? ""))
      return splitTable(lines, i);
    if (indentOf(line) <= 3 && ITEM_RE.test(line) && !RULE_RE.test(line))
      return splitList(lines, i);
  }
  return null;
}

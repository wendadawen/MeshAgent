// 文件预览内搜索条：按关键词检索文本行号，复用共享查找条支持上下跳转、输入法守卫与快捷键。

import { InlineSearchBar } from "../../components/InlineSearchBar";

/** 返回包含关键词（不区分大小写）的 1-based 行号列表。 */
export function findMatchingLineNumbers(lines: readonly string[], query: string): number[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return [];
  const raw = query.toLowerCase();
  const hits: number[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    if ((lines[i] ?? "").toLowerCase().includes(raw)) {
      hits.push(i + 1);
    }
  }
  return hits;
}

export function FileSearchBar(props: {
  query: string;
  onQueryChange: (next: string) => void;
  total: number;
  activeIndex: number;
  onPrev: () => void;
  onNext: () => void;
  onClose: () => void;
}) {
  return (
    <InlineSearchBar
      query={props.query}
      total={props.total}
      activeIndex={props.activeIndex}
      placeholder="在文件内查找…"
      inputAriaLabel="在文件内查找"
      barAriaLabel="文件内搜索"
      variant="boxed"
      clearable
      prevTitle="上一处（Shift+Enter）"
      nextTitle="下一处（Enter）"
      closeTitle="关闭搜索（Esc）"
      onChange={props.onQueryChange}
      onPrev={props.onPrev}
      onNext={props.onNext}
      onClose={props.onClose}
    />
  );
}

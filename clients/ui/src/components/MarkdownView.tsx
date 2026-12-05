// 轻量 Markdown：段落、列表、粗体、行内代码与可横向滚动的代码块。

import type { ReactNode } from "react";
import styles from "./MarkdownView.module.css";

type Block =
  | { type: "code"; text: string }
  | { type: "list"; items: string[] }
  | { type: "p"; text: string };

export function MarkdownView(props: { text: string }) {
  if (!props.text) return null;
  const blocks = parseBlocks(props.text);
  return (
    <div className={styles.root}>
      {blocks.map((block, index) => {
        const key = `${block.type}-${index}`;
        if (block.type === "code") {
          return (
            <pre key={key} className={styles.pre}>
              <code>{block.text}</code>
            </pre>
          );
        }
        if (block.type === "list") {
          return (
            <ul key={key} className={styles.list}>
              {block.items.map((item, itemIndex) => (
                <li key={`${key}-${itemIndex}`}>{renderInline(item, `${key}-${itemIndex}`)}</li>
              ))}
            </ul>
          );
        }
        return (
          <p key={key} className={styles.p}>
            {renderInline(block.text, key)}
          </p>
        );
      })}
    </div>
  );
}

function parseBlocks(source: string): Block[] {
  const lines = source.replaceAll("\r\n", "\n").split("\n");
  const blocks: Block[] = [];
  let index = 0;
  while (index < lines.length) {
    const line = lines[index] ?? "";
    if (line.startsWith("```")) {
      const buf: string[] = [];
      index += 1;
      while (index < lines.length && !(lines[index] ?? "").startsWith("```")) {
        buf.push(lines[index] ?? "");
        index += 1;
      }
      if (index < lines.length) index += 1;
      blocks.push({ type: "code", text: buf.join("\n") });
      continue;
    }
    if (/^\s*[-*]\s+/.test(line)) {
      const items: string[] = [];
      while (index < lines.length && /^\s*[-*]\s+/.test(lines[index] ?? "")) {
        items.push((lines[index] ?? "").replace(/^\s*[-*]\s+/, ""));
        index += 1;
      }
      blocks.push({ type: "list", items });
      continue;
    }
    if (line.trim() === "") {
      index += 1;
      continue;
    }
    const buf: string[] = [];
    while (index < lines.length) {
      const current = lines[index] ?? "";
      if (current.trim() === "" || current.startsWith("```") || /^\s*[-*]\s+/.test(current)) break;
      buf.push(current);
      index += 1;
    }
    blocks.push({ type: "p", text: buf.join("\n") });
  }
  return blocks;
}

function renderInline(text: string, key: string): ReactNode[] {
  const nodes: ReactNode[] = [];
  const pattern = /(\*\*[^*]+\*\*|`[^`]+`)/g;
  let last = 0;
  let index = 0;
  for (const match of text.matchAll(pattern)) {
    const token = match[1];
    const start = match.index ?? 0;
    if (!token) continue;
    if (start > last) nodes.push(text.slice(last, start));
    if (token.startsWith("`")) nodes.push(<code key={`${key}-c${index}`} className={styles.code}>{token.slice(1, -1)}</code>);
    else nodes.push(<strong key={`${key}-b${index}`}>{token.slice(2, -2)}</strong>);
    last = start + token.length;
    index += 1;
  }
  if (last < text.length) nodes.push(text.slice(last));
  return nodes;
}

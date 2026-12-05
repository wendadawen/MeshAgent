// 编辑级 Markdown 渲染：标题、有序/无序列表、引用块、粗体、行内代码与带一键复制的代码块。

import { useState, type ReactNode } from "react";
import { Icon } from "./Icon";
import styles from "./MarkdownView.module.css";

type Block =
  | { type: "code"; lang: string; text: string }
  | { type: "heading"; level: 1 | 2 | 3; text: string }
  | { type: "quote"; text: string }
  | { type: "ul"; items: string[] }
  | { type: "ol"; items: string[] }
  | { type: "p"; text: string };

export function MarkdownView(props: { text: string; streaming?: boolean }) {
  if (!props.text) return null;
  const blocks = parseBlocks(props.text);
  const rootClass = props.streaming ? `${styles.root} ${styles.streaming}` : styles.root;

  return (
    <div className={rootClass}>
      {blocks.map((block, index) => {
        const key = `${block.type}-${index}`;
        if (block.type === "code") {
          return <CodeBlock key={key} lang={block.lang} text={block.text} />;
        }
        if (block.type === "heading") {
          const Tag = block.level === 1 ? "h1" : block.level === 2 ? "h2" : "h3";
          return (
            <Tag key={key} className={styles[`h${block.level}`]}>
              {renderInline(block.text, key)}
            </Tag>
          );
        }
        if (block.type === "quote") {
          return (
            <blockquote key={key} className={styles.quote}>
              {renderInline(block.text, key)}
            </blockquote>
          );
        }
        if (block.type === "ul") {
          return (
            <ul key={key} className={styles.list}>
              {block.items.map((item, i) => (
                <li key={`${key}-${i}`}>{renderInline(item, `${key}-${i}`)}</li>
              ))}
            </ul>
          );
        }
        if (block.type === "ol") {
          return (
            <ol key={key} className={styles.list}>
              {block.items.map((item, i) => (
                <li key={`${key}-${i}`}>{renderInline(item, `${key}-${i}`)}</li>
              ))}
            </ol>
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

function CodeBlock(props: { lang: string; text: string }) {
  const [copied, setCopied] = useState(false);

  const copy = () => {
    void navigator.clipboard?.writeText(props.text).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1600);
    });
  };

  return (
    <div className={styles.cb}>
      <div className={styles.cbHead}>
        <span>{props.lang || "text"}</span>
        <button type="button" className={copied ? `${styles.cbCopy} ${styles.copied}` : styles.cbCopy} onClick={copy}>
          <Icon name={copied ? "check" : "copy"} size={12} />
          <span>{copied ? "已复制" : "复制"}</span>
        </button>
      </div>
      <pre className={styles.pre}>
        <code>{props.text}</code>
      </pre>
    </div>
  );
}

function parseBlocks(source: string): Block[] {
  const lines = source.replaceAll("\r\n", "\n").split("\n");
  const blocks: Block[] = [];
  let index = 0;

  while (index < lines.length) {
    const line = lines[index] ?? "";
    const fence = line.match(/^(```|~~~)\s*([a-zA-Z0-9_+-]*)\s*$/);
    if (fence) {
      const marker = fence[1] ?? "```";
      const lang = fence[2] ?? "";
      const buf: string[] = [];
      index += 1;
      while (index < lines.length && !(lines[index] ?? "").startsWith(marker)) {
        buf.push(lines[index] ?? "");
        index += 1;
      }
      if (index < lines.length) index += 1;
      blocks.push({ type: "code", lang, text: buf.join("\n") });
      continue;
    }

    const heading = line.match(/^(#{1,3})\s+(.+)$/);
    if (heading) {
      const hashes = heading[1] ?? "#";
      const level = Math.min(3, Math.max(1, hashes.length)) as 1 | 2 | 3;
      blocks.push({ type: "heading", level, text: (heading[2] ?? "").trim() });
      index += 1;
      continue;
    }

    if (line.startsWith("> ")) {
      const buf: string[] = [];
      while (index < lines.length && (lines[index] ?? "").startsWith("> ")) {
        buf.push((lines[index] ?? "").slice(2));
        index += 1;
      }
      blocks.push({ type: "quote", text: buf.join("\n") });
      continue;
    }

    if (/^\s*[-*]\s+/.test(line)) {
      const items: string[] = [];
      while (index < lines.length && /^\s*[-*]\s+/.test(lines[index] ?? "")) {
        items.push((lines[index] ?? "").replace(/^\s*[-*]\s+/, ""));
        index += 1;
      }
      blocks.push({ type: "ul", items });
      continue;
    }

    if (/^\s*\d+\.\s+/.test(line)) {
      const items: string[] = [];
      while (index < lines.length && /^\s*\d+\.\s+/.test(lines[index] ?? "")) {
        items.push((lines[index] ?? "").replace(/^\s*\d+\.\s+/, ""));
        index += 1;
      }
      blocks.push({ type: "ol", items });
      continue;
    }

    if (line.trim() === "") {
      index += 1;
      continue;
    }

    const buf: string[] = [];
    while (index < lines.length) {
      const cur = lines[index] ?? "";
      if (
        cur.trim() === "" ||
        /^(```|~~~)/.test(cur) ||
        /^#{1,3}\s+/.test(cur) ||
        cur.startsWith("> ") ||
        /^\s*[-*]\s+/.test(cur) ||
        /^\s*\d+\.\s+/.test(cur)
      ) {
        break;
      }
      buf.push(cur);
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
    if (token.startsWith("`")) {
      nodes.push(
        <code key={`${key}-c${index}`} className={styles.inlineCode}>
          {token.slice(1, -1)}
        </code>,
      );
    } else {
      nodes.push(
        <strong key={`${key}-b${index}`} className={styles.bold}>
          {token.slice(2, -2)}
        </strong>,
      );
    }
    last = start + token.length;
    index += 1;
  }
  if (last < text.length) nodes.push(text.slice(last));
  return nodes;
}

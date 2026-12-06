// Markdown 正文：react-markdown + GFM 渲染，代码块带语言名、复制按钮与语法高亮。

import { memo, useMemo, useState, type ReactNode } from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import rehypeHighlight from "rehype-highlight";
import remarkGfm from "remark-gfm";
import { Icon } from "./Icon";
import styles from "./Markdown.module.css";

interface HastNode {
  type: string;
  value?: string;
  tagName?: string;
  properties?: { className?: unknown };
  children?: HastNode[];
}

function textOf(node: HastNode | undefined): string {
  if (!node) return "";
  if (node.type === "text") return node.value ?? "";
  return (node.children ?? []).map(textOf).join("");
}

function langOf(node: HastNode | undefined): string {
  const code = node?.children?.find((c) => c.tagName === "code");
  const classes = Array.isArray(code?.properties?.className) ? code.properties.className : [];
  const lang = classes.find((c): c is string => typeof c === "string" && c.startsWith("language-"));
  return lang ? lang.slice("language-".length) : "text";
}

function CodeBlock(props: {
  node?: HastNode;
  children?: ReactNode;
  onCopy?: (text: string) => Promise<boolean>;
}) {
  const [copied, setCopied] = useState(false);
  const copy = () => {
    const raw = textOf(props.node).replace(/\n$/, "");
    const task = props.onCopy
      ? props.onCopy(raw)
      : navigator.clipboard?.writeText(raw).then(
          () => true,
          () => false,
        );
    void task?.then((ok) => {
      if (!ok) return;
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1600);
    });
  };
  return (
    <div className={styles.cb}>
      <div className={styles.cbHead}>
        <span className={styles.cbLang}>{langOf(props.node)}</span>
        <button
          type="button"
          className={copied ? `${styles.cbCopy} ${styles.cbDone}` : styles.cbCopy}
          onClick={copy}
        >
          <Icon name={copied ? "check" : "copy"} size={13} />
          {copied ? "已复制" : "复制"}
        </button>
      </div>
      <pre className={styles.pre}>{props.children}</pre>
    </div>
  );
}

const REMARK = [remarkGfm];
const REHYPE = [rehypeHighlight];

export const Markdown = memo(function Markdown(props: {
  text: string;
  streaming?: boolean;
  onOpenLink?: (url: string) => void;
  onCopy?: (text: string) => Promise<boolean>;
}) {
  const { onOpenLink, onCopy } = props;
  const components = useMemo<Components>(
    () => ({
      pre: ({ node, children }) => (
        <CodeBlock node={node as HastNode | undefined} onCopy={onCopy}>
          {children}
        </CodeBlock>
      ),
      table: ({ children }) => (
        <div className={styles.tableWrap}>
          <table>{children}</table>
        </div>
      ),
      a: ({ href, children }) => (
        <a
          href={href}
          target="_blank"
          rel="noreferrer"
          onClick={(e) => {
            if (!href || !onOpenLink || !/^https?:\/\//i.test(href)) return;
            e.preventDefault();
            onOpenLink(href);
          }}
        >
          {children}
        </a>
      ),
    }),
    [onOpenLink, onCopy],
  );

  return (
    <div className={props.streaming ? `${styles.md} ${styles.streaming}` : styles.md}>
      <ReactMarkdown remarkPlugins={REMARK} rehypePlugins={REHYPE} components={components}>
        {props.text}
      </ReactMarkdown>
    </div>
  );
});

// Markdown 正文：面向 AI 工程输出的完整富文本管线（GFM 宽表、LaTeX 公式、Mermaid 图表、受控折叠块与代码高亮）。

import "katex/dist/katex.min.css";
import {
  createContext,
  memo,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import ReactMarkdown, { type Components, type Options } from "react-markdown";
import rehypeHighlight from "rehype-highlight";
import rehypeKatex from "rehype-katex";
import rehypeRaw from "rehype-raw";
import rehypeSanitize, { defaultSchema } from "rehype-sanitize";
import remarkGfm from "remark-gfm";
import remarkMath from "remark-math";
import { Icon } from "./Icon";
import { MermaidBlock } from "./MermaidBlock";
import { remarkCjkEmphasis } from "./remarkCjkEmphasis";
import styles from "./Markdown.module.css";

interface HastNode {
  type: string;
  value?: string;
  tagName?: string;
  properties?: { className?: unknown };
  children?: HastNode[];
}

interface MarkdownRuntime {
  streaming: boolean;
  onOpenLink?: (url: string) => void;
  onCopy?: (text: string) => Promise<boolean>;
}

const MarkdownCtx = createContext<MarkdownRuntime>({ streaming: false });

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

/** 将非代码块内的 `\[...\]` 与 `\(...\)` 规范化为 remark-math 识别的 `$$...$$` / `$...$`（兼容流式未闭合围栏）。 */
function normalizeMathDelimiters(markdown: string): string {
  if (!markdown.includes("\\(") && !markdown.includes("\\[")) return markdown;
  const segments = markdown.split(/(```[\s\S]*?(?:```|$)|~~~[\s\S]*?(?:~~~|$)|`[^`\n]+`)/g);
  return segments
    .map((segment, index) => {
      if (index % 2 === 1) return segment;
      return segment
        .replace(/\\\[([\s\S]*?)\\\]/g, (_match, expr: string) => `\n$$\n${expr.trim()}\n$$\n`)
        .replace(/\\\((.+?)\\\)/g, (_match, expr: string) => `$${expr.trim()}$`);
    })
    .join("");
}

function CodeBlock(props: { node?: HastNode; children?: ReactNode }) {
  const { streaming, onCopy } = useContext(MarkdownCtx);
  const [copied, setCopied] = useState(false);
  const timerRef = useRef(0);
  useEffect(() => () => window.clearTimeout(timerRef.current), []);

  const lang = langOf(props.node);
  const raw = textOf(props.node).replace(/\n$/, "");

  if (lang.toLowerCase() === "mermaid") {
    return <MermaidBlock code={raw} streaming={streaming} onCopy={onCopy} />;
  }

  const copy = () => {
    const task = onCopy
      ? onCopy(raw)
      : navigator.clipboard?.writeText(raw).then(
          () => true,
          () => false,
        );
    void task?.then((ok) => {
      if (!ok) return;
      setCopied(true);
      window.clearTimeout(timerRef.current);
      timerRef.current = window.setTimeout(() => setCopied(false), 1600);
    });
  };
  return (
    <div className={styles.cb}>
      <div className={styles.cbHead}>
        <span className={styles.cbLang}>{lang}</span>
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

function SafeLink(props: { href?: string; children?: ReactNode }) {
  const { onOpenLink } = useContext(MarkdownCtx);
  const { href, children } = props;
  const isHttp = Boolean(href && /^https?:\/\//i.test(href));
  return (
    <a
      href={isHttp ? href : undefined}
      target={isHttp ? "_blank" : undefined}
      rel={isHttp ? "noreferrer" : undefined}
      onClick={(e) => {
        if (!isHttp || !href) {
          e.preventDefault();
          return;
        }
        if (onOpenLink) {
          e.preventDefault();
          onOpenLink(href);
        }
      }}
    >
      {children}
    </a>
  );
}

/** 保持静态稳定引用，杜绝流式输出结束时 React 整棵卸载重挂载代码块、表格与 Mermaid 图表。 */
const MARKDOWN_COMPONENTS: Components = {
  pre: ({ node, children }) => (
    <CodeBlock node={node as HastNode | undefined}>{children}</CodeBlock>
  ),
  table: ({ children }) => (
    <div className={styles.tableWrap}>
      <table>{children}</table>
    </div>
  ),
  a: ({ href, children }) => <SafeLink href={href}>{children}</SafeLink>,
};

/** 仅允许安全白名单 HTML（含 `<details>/<summary>` 折叠块）并保留数学与代码语言类名。 */
const SANITIZE_SCHEMA = {
  ...defaultSchema,
  tagNames: [...(defaultSchema.tagNames ?? []), "details", "summary"],
  attributes: {
    ...defaultSchema.attributes,
    details: ["open"],
    code: [
      ...(defaultSchema.attributes?.code ?? []),
      ["className", /^language-/, "math-inline", "math-display"],
    ],
    span: [...(defaultSchema.attributes?.span ?? []), ["className", "math-inline", "math-display"]],
    div: [...(defaultSchema.attributes?.div ?? []), ["className", "math-display"]],
  },
};

const REMARK: Options["remarkPlugins"] = [remarkCjkEmphasis, remarkGfm, remarkMath];
const REHYPE: Options["rehypePlugins"] = [
  rehypeRaw,
  [rehypeSanitize, SANITIZE_SCHEMA],
  [rehypeKatex, { throwOnError: false, strict: false }],
  [rehypeHighlight, { detect: false, ignoreMissing: true }],
];

export const Markdown = memo(function Markdown(props: {
  text: string;
  streaming?: boolean;
  onOpenLink?: (url: string) => void;
  onCopy?: (text: string) => Promise<boolean>;
}) {
  const { onOpenLink, onCopy, streaming = false } = props;
  const source = useMemo(() => normalizeMathDelimiters(props.text), [props.text]);
  const runtime = useMemo<MarkdownRuntime>(
    () => ({ streaming, onOpenLink, onCopy }),
    [streaming, onOpenLink, onCopy],
  );

  return (
    <MarkdownCtx.Provider value={runtime}>
      <div className={streaming ? `${styles.md} ${styles.streaming}` : styles.md}>
        <ReactMarkdown
          remarkPlugins={REMARK}
          rehypePlugins={REHYPE}
          components={MARKDOWN_COMPONENTS}
        >
          {source}
        </ReactMarkdown>
      </div>
    </MarkdownCtx.Provider>
  );
});

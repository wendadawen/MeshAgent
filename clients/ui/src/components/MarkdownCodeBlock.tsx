// Markdown 代码块与运行时上下文：支持语言展示、自动换行切换、一键复制与 Mermaid 图表分流。

import {
  createContext,
  memo,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { useCopyFeedback } from "./asyncHooks";
import { Icon } from "./Icon";
import { MermaidBlock } from "./MermaidBlock";
import layout from "./layout.module.css";
import styles from "./MarkdownCodeBlock.module.css";
import syntaxStyles from "./syntax.module.css";

export interface HastNode {
  type: string;
  value?: string;
  tagName?: string;
  properties?: { className?: unknown; href?: unknown; src?: unknown };
  children?: HastNode[];
}

export interface MarkdownRuntime {
  streaming: boolean;
  onOpenLink?: (url: string) => void;
  onResolveImage?: (src: string) => Promise<string | null>;
  onPreviewImage?: (src: string) => void;
  onCopy?: (text: string) => Promise<boolean>;
  renderSlide?: (markdown: string, idx: number) => ReactNode;
}

const SLIDE_SPLIT_RE = /^\s*<!--\s*slide\s*-->\s*$/im;
const MAX_CODE_HIGHLIGHT_CHARS = 40_000;
const MAX_CODE_HIGHLIGHT_LINE_CHARS = 4_000;

function exceedsHighlightBudget(node: HastNode): boolean {
  let total = 0;
  let lineLen = 0;
  const walk = (cur: HastNode): boolean => {
    if (cur.type === "text" && typeof cur.value === "string") {
      const val = cur.value;
      total += val.length;
      if (total > MAX_CODE_HIGHLIGHT_CHARS) return true;
      let pos = 0;
      while (pos < val.length) {
        const nl = val.indexOf("\n", pos);
        if (nl === -1) {
          lineLen += val.length - pos;
          if (lineLen > MAX_CODE_HIGHLIGHT_LINE_CHARS) return true;
          break;
        }
        lineLen += nl - pos;
        if (lineLen > MAX_CODE_HIGHLIGHT_LINE_CHARS) return true;
        lineLen = 0;
        pos = nl + 1;
      }
      return false;
    }
    if (Array.isArray(cur.children)) {
      for (const child of cur.children) {
        if (walk(child)) return true;
      }
    }
    return false;
  };
  return walk(node);
}

const P_BLOCK_TAGS = new Set(["table", "pre", "div", "blockquote", "ul", "ol", "details", "hr"]);

/** 将 `<math><mtext><table>` 等清洗后遗留在 `<p>` 内的块级子元素拆出，避免 React DOM 嵌套报错。 */
export function rehypeHoistParagraphBlocks() {
  const isBlock = (n: HastNode) =>
    n.type === "element" && Boolean(n.tagName && P_BLOCK_TAGS.has(n.tagName));
  const splitParent = (parent: HastNode) => {
    if (!Array.isArray(parent.children)) return;
    const next: HastNode[] = [];
    for (const child of parent.children) {
      if (child.type === "element" && child.tagName === "p" && child.children?.some(isBlock)) {
        let buf: HastNode[] = [];
        const flush = () => {
          if (buf.some((n) => n.type !== "text" || Boolean((n.value ?? "").trim()))) {
            next.push({ ...child, children: buf });
          }
          buf = [];
        };
        for (const c of child.children) {
          if (isBlock(c)) {
            flush();
            next.push(c);
          } else buf.push(c);
        }
        flush();
      } else {
        splitParent(child);
        next.push(child);
      }
    }
    parent.children = next;
  };
  return (tree: HastNode) => splitParent(tree);
}

/** 对超大代码块或巨型压缩单行（如压缩 JSON）打上 `no-highlight`，避免同步语法高亮阻塞主线程。 */
export function rehypeLimitCodeHighlight() {
  return (tree: HastNode) => {
    const visit = (node: HastNode, inPre: boolean) => {
      if (node.type === "element" && node.tagName === "code" && inPre) {
        if (exceedsHighlightBudget(node)) {
          const prev = Array.isArray(node.properties?.className) ? node.properties.className : [];
          if (!prev.includes("no-highlight")) {
            node.properties = { ...node.properties, className: [...prev, "no-highlight"] };
          }
        }
        return;
      }
      if (Array.isArray(node.children)) {
        const nextInPre = node.type === "element" && node.tagName === "pre";
        for (const child of node.children) visit(child, nextInPre);
      }
    };
    visit(tree, false);
  };
}

export const MarkdownCtx = createContext<MarkdownRuntime>({ streaming: false });
export const InPreCtx = createContext(false);

const ANSI_ESCAPE_RE = /\u001b\[[0-9;?]*[ -/]*[@-~]|\u001b\][^\u0007\u001b]*(?:\u0007|\u001b\\)/g;

function normalizeCodeText(raw: string): string {
  return raw.replace(/\r\n?/g, "\n").replace(ANSI_ESCAPE_RE, "");
}

/** 归一化代码块文本（CRLF -> LF 并剥离裸 ANSI ESC 控制序列），避免渲染与复制混入终端转义码。 */
export function rehypeCleanCodeText() {
  const clean = (node: HastNode) => {
    if (node.type === "text" && typeof node.value === "string") {
      if (node.value.includes("\r") || node.value.includes("\u001b")) {
        node.value = normalizeCodeText(node.value);
      }
      return;
    }
    if (Array.isArray(node.children)) {
      for (const child of node.children) clean(child);
    }
  };
  return (tree: HastNode) => {
    const visit = (node: HastNode) => {
      if (node.type === "element" && node.tagName === "pre") {
        clean(node);
        return;
      }
      if (Array.isArray(node.children)) {
        for (const child of node.children) visit(child);
      }
    };
    visit(tree);
  };
}

function textOf(node: HastNode | undefined): string {
  if (!node) return "";
  if (node.type === "text") return normalizeCodeText(node.value ?? "");
  return (node.children ?? []).map(textOf).join("");
}

function langOf(node: HastNode | undefined): string {
  const code = node?.children?.find((c) => c.tagName === "code");
  const classes = Array.isArray(code?.properties?.className) ? code.properties.className : [];
  const lang = classes.find((c): c is string => typeof c === "string" && c.startsWith("language-"));
  return lang ? lang.slice("language-".length) : "";
}

export function CodeBlock(props: { node?: HastNode; children?: ReactNode }) {
  const { streaming, onCopy, onPreviewImage, onOpenLink, renderSlide } = useContext(MarkdownCtx);
  const { copied, copy } = useCopyFeedback(onCopy);
  const [wrap, setWrap] = useState(false);

  const lang = langOf(props.node);

  if (lang.toLowerCase() === "mermaid") {
    const raw = textOf(props.node).replace(/\n$/, "");
    return (
      <MermaidBlock
        code={raw}
        streaming={streaming}
        onCopy={onCopy}
        onPreviewImage={onPreviewImage}
        onOpenLink={onOpenLink}
      />
    );
  }

  if (lang.toLowerCase() === "carousel" && renderSlide) {
    const slides = textOf(props.node)
      .split(SLIDE_SPLIT_RE)
      .map((s) => s.trim())
      .filter(Boolean);
    if (slides.length > 0) {
      return (
        <div className={styles.carousel} role="region" aria-label="幻灯片组">
          {slides.map((slide, idx) => (
            <div
              key={idx}
              className={
                slides.length > 1
                  ? styles.carouselSlide
                  : `${styles.carouselSlide} ${styles.carouselSingle}`
              }
            >
              {slides.length > 1 ? (
                <div className={styles.carouselMeta}>
                  {idx + 1} / {slides.length}
                </div>
              ) : null}
              <div className={styles.carouselBody}>{renderSlide(slide, idx)}</div>
            </div>
          ))}
        </div>
      );
    }
  }

  // 仅在点击复制时遍历 AST 提取代码原文，避免每次渲染重复遍历高亮节点。
  const onClickCopy = () => copy(textOf(props.node).replace(/\n$/, ""));
  const showLang = lang && lang.toLowerCase() !== "text";

  return (
    <div className={layout.codeSurface}>
      <div className={styles.cbHead} data-copy-ignore="">
        {showLang ? <span className={layout.truncate}>{lang}</span> : null}
        <div className={styles.cbActions}>
          <button
            type="button"
            data-copy-ignore=""
            className={wrap ? `${styles.cbAct} ${styles.cbActOn}` : styles.cbAct}
            aria-pressed={wrap}
            title={wrap ? "取消自动换行" : "自动换行"}
            onClick={() => setWrap((v) => !v)}
          >
            <Icon name="wrap" size={13} />
            <span>换行</span>
          </button>
          <button
            type="button"
            data-copy-ignore=""
            className={copied ? `${styles.cbAct} ${styles.cbDone}` : styles.cbAct}
            onClick={onClickCopy}
          >
            <Icon name={copied ? "check" : "copy"} size={13} />
            <span>{copied ? "已复制" : "复制"}</span>
          </button>
        </div>
      </div>
      <pre
        className={
          wrap
            ? `${styles.pre} ${styles.preWrap} ${syntaxStyles.syntax}`
            : `${styles.pre} ${syntaxStyles.syntax}`
        }
      >
        <InPreCtx.Provider value={true}>{props.children}</InPreCtx.Provider>
      </pre>
    </div>
  );
}

/** 带网格边框与左右滚动边缘提示的 Markdown 宽表容器，确保窄屏宽表一眼可辨且横滑顺手。 */
export const MarkdownTable = memo(function MarkdownTable(props: { children?: ReactNode }) {
  const scrollRef = useRef<HTMLDivElement>(null);
  const [edges, setEdges] = useState({ left: false, right: false });

  const syncEdges = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const maxScroll = el.scrollWidth - el.clientWidth;
    const left = el.scrollLeft > 1;
    const right = maxScroll > 1 && el.scrollLeft < maxScroll - 1;
    setEdges((prev) => (prev.left === left && prev.right === right ? prev : { left, right }));
  }, []);

  useEffect(() => {
    syncEdges();
    const el = scrollRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(syncEdges);
    ro.observe(el);
    const table = el.firstElementChild;
    if (table) ro.observe(table);
    return () => ro.disconnect();
  }, [syncEdges]);

  return (
    <div
      className={styles.tableFrame}
      data-scroll-left={edges.left || undefined}
      data-scroll-right={edges.right || undefined}
    >
      <div ref={scrollRef} className={styles.tableWrap} onScroll={syncEdges}>
        <table>{props.children}</table>
      </div>
    </div>
  );
});

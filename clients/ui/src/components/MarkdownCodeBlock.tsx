// Markdown 代码块与运行时上下文：支持语言展示、自动换行切换、一键复制与 Mermaid 图表分流。

import { createContext, useContext, useState, type ReactNode } from "react";
import { useCopyFeedback } from "./asyncHooks";
import { Icon } from "./Icon";
import { MermaidBlock } from "./MermaidBlock";
import layout from "./layout.module.css";
import styles from "./Markdown.module.css";
import syntaxStyles from "./syntax.module.css";

export interface HastNode {
  type: string;
  value?: string;
  tagName?: string;
  properties?: { className?: unknown; href?: unknown };
  children?: HastNode[];
}

export interface MarkdownRuntime {
  streaming: boolean;
  onOpenLink?: (url: string) => void;
  onResolveImage?: (src: string) => Promise<string | null>;
  onPreviewImage?: (src: string) => void;
  onCopy?: (text: string) => Promise<boolean>;
  renderSlide?: (markdown: string) => ReactNode;
}

const SLIDE_SPLIT_RE = /^\s*<!--\s*slide\s*-->\s*$/im;

export const MarkdownCtx = createContext<MarkdownRuntime>({ streaming: false });
export const InPreCtx = createContext(false);

function textOf(node: HastNode | undefined): string {
  if (!node) return "";
  if (node.type === "text") return node.value ?? "";
  return (node.children ?? []).map(textOf).join("");
}

function langOf(node: HastNode | undefined): string {
  const code = node?.children?.find((c) => c.tagName === "code");
  const classes = Array.isArray(code?.properties?.className) ? code.properties.className : [];
  const lang = classes.find((c): c is string => typeof c === "string" && c.startsWith("language-"));
  return lang ? lang.slice("language-".length) : "";
}

export function CodeBlock(props: { node?: HastNode; children?: ReactNode }) {
  const { streaming, onCopy, renderSlide } = useContext(MarkdownCtx);
  const { copied, copy } = useCopyFeedback(onCopy);
  const [wrap, setWrap] = useState(false);

  const lang = langOf(props.node);

  if (lang.toLowerCase() === "mermaid") {
    const raw = textOf(props.node).replace(/\n$/, "");
    return <MermaidBlock code={raw} streaming={streaming} onCopy={onCopy} />;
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
              <div className={styles.carouselBody}>{renderSlide(slide)}</div>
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
      <div className={styles.cbHead}>
        {showLang ? <span className={styles.cbLang}>{lang}</span> : null}
        <div className={styles.cbActions}>
          <button
            type="button"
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

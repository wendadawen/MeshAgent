// Mermaid 流程图与图表渲染块：按需懒加载 mermaid，流式输出期间平滑显示源码，完成后渲染 SVG 并支持源码切换。

import { memo, useEffect, useId, useRef, useState } from "react";
import { Icon } from "./Icon";
import styles from "./MermaidBlock.module.css";

interface MermaidApi {
  initialize(config: {
    startOnLoad: boolean;
    securityLevel: "strict";
    suppressErrorRendering: boolean;
    theme: "dark" | "neutral";
  }): void;
  render(id: string, text: string, container?: Element): Promise<{ svg: string }>;
}

let mermaidLoader: Promise<MermaidApi> | null = null;
let lastTheme: "dark" | "neutral" | null = null;
let renderSeq = 0;
let renderQueue: Promise<void> = Promise.resolve();

/** 串行化 Mermaid 全局初始化与渲染，防止多图并发污染全局状态或交错切主题。 */
function enqueueMermaidRender<T>(task: () => Promise<T>): Promise<T> {
  const run = renderQueue.then(task, task);
  renderQueue = run.then(
    () => undefined,
    () => undefined,
  );
  return run;
}

function loadMermaid(): Promise<MermaidApi> {
  if (!mermaidLoader) {
    mermaidLoader = import("mermaid")
      .then((mod) => mod.default as unknown as MermaidApi)
      .catch((err) => {
        mermaidLoader = null;
        throw err;
      });
  }
  return mermaidLoader;
}

function currentMermaidTheme(): "dark" | "neutral" {
  return document.documentElement.dataset.theme === "dark" ? "dark" : "neutral";
}

// 模块级单例 MutationObserver：N 张图表共享同一个全局 data-theme 监听，避免重复订阅。
let themeObserver: MutationObserver | null = null;
const themeListeners = new Set<(theme: "dark" | "neutral") => void>();

function subscribeMermaidTheme(listener: (theme: "dark" | "neutral") => void): () => void {
  themeListeners.add(listener);
  if (!themeObserver && typeof MutationObserver !== "undefined") {
    themeObserver = new MutationObserver(() => {
      const next = currentMermaidTheme();
      themeListeners.forEach((fn) => fn(next));
    });
    themeObserver.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme"],
    });
  }
  return () => {
    themeListeners.delete(listener);
    if (themeListeners.size === 0 && themeObserver) {
      themeObserver.disconnect();
      themeObserver = null;
    }
  };
}

const SVG_DROP_TAGS = new Set(["script", "foreignobject", "iframe", "object", "embed"]);

function sanitizeSvgTree(root: Element) {
  const doomed: Element[] = [];
  const nodes = [root, ...root.querySelectorAll("*")];
  for (const el of nodes) {
    if (SVG_DROP_TAGS.has(el.tagName.toLowerCase())) {
      doomed.push(el);
      continue;
    }
    for (const attr of [...el.attributes]) {
      const name = attr.name.toLowerCase();
      const compact = attr.value.replace(/[\u0000-\s]+/g, "");
      if (name.startsWith("on") || /^javascript:/i.test(compact)) el.removeAttribute(attr.name);
    }
  }
  for (const el of doomed) el.remove();
}

function mountSvg(container: HTMLDivElement, svgMarkup: string): boolean {
  const doc = new DOMParser().parseFromString(svgMarkup, "image/svg+xml");
  const svg = doc.documentElement;
  if (!svg || svg.nodeName.toLowerCase() !== "svg" || doc.querySelector("parsererror")) {
    return false;
  }
  sanitizeSvgTree(svg);
  const imported = document.importNode(svg, true);
  container.replaceChildren(imported);
  return true;
}

function withTimeout<T>(task: Promise<T>, ms: number): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = window.setTimeout(() => reject(new Error("图表渲染超时")), ms);
    task.then(
      (value) => {
        window.clearTimeout(timer);
        resolve(value);
      },
      (err: unknown) => {
        window.clearTimeout(timer);
        reject(err);
      },
    );
  });
}

/** 统一的复制 + 1600ms 成功回执 Hook（供代码块与 Mermaid 图表块共用）。 */
export function useCopyFeedback(onCopy?: (text: string) => Promise<boolean>) {
  const [copied, setCopied] = useState(false);
  const timerRef = useRef(0);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      window.clearTimeout(timerRef.current);
    };
  }, []);
  const copy = (text: string) => {
    const task = onCopy
      ? onCopy(text)
      : navigator.clipboard?.writeText(text).then(
          () => true,
          () => false,
        );
    void task?.then(
      (ok) => {
        if (!ok || !mountedRef.current) return;
        setCopied(true);
        window.clearTimeout(timerRef.current);
        timerRef.current = window.setTimeout(() => setCopied(false), 1600);
      },
      () => undefined,
    );
  };
  return { copied, copy };
}

export const MermaidBlock = memo(function MermaidBlock(props: {
  code: string;
  streaming?: boolean;
  onCopy?: (text: string) => Promise<boolean>;
}) {
  const { code, streaming = false, onCopy } = props;
  const rawId = useId();
  const renderId = `mmd-${rawId.replace(/[^a-zA-Z0-9_-]/g, "")}`;
  const hostRef = useRef<HTMLDivElement>(null);
  const [theme, setTheme] = useState<"dark" | "neutral">(currentMermaidTheme);
  const [showSource, setShowSource] = useState(false);
  const [status, setStatus] = useState<"idle" | "ready" | "error">("idle");
  const [svgMarkup, setSvgMarkup] = useState<string | null>(null);
  const { copied, copy } = useCopyFeedback(onCopy);

  // 跟随应用亮暗主题自动重绘图表（共享模块级单例 observer）。
  useEffect(() => subscribeMermaidTheme(setTheme), []);

  // 流式输出完成后懒加载 mermaid 并渲染 SVG；语法未闭合或非法时平滑回落源码。
  useEffect(() => {
    if (streaming || !code.trim()) {
      setStatus("idle");
      setSvgMarkup(null);
      return;
    }
    let cancelled = false;
    void enqueueMermaidRender(async () => {
      if (cancelled) return;
      const api = await loadMermaid();
      if (cancelled) return;
      if (lastTheme !== theme) {
        api.initialize({
          startOnLoad: false,
          securityLevel: "strict",
          suppressErrorRendering: true,
          theme,
        });
        lastTheme = theme;
      }
      const seq = (renderSeq += 1);
      const id = `${renderId}-${seq}`;
      const sandbox = document.createElement("div");
      sandbox.setAttribute("aria-hidden", "true");
      sandbox.hidden = true;
      document.body.appendChild(sandbox);
      try {
        const { svg } = await withTimeout(api.render(id, code, sandbox), 8_000);
        if (cancelled) return;
        setSvgMarkup(svg);
        setStatus("ready");
      } finally {
        sandbox.remove();
        document.getElementById(`d${id}`)?.remove();
        document.getElementById(id)?.remove();
      }
    }).catch(() => {
      if (!cancelled) {
        setSvgMarkup(null);
        setStatus("error");
      }
    });
    return () => {
      cancelled = true;
    };
  }, [code, streaming, theme, renderId]);

  useEffect(() => {
    if (showSource || status !== "ready" || !svgMarkup || !hostRef.current) return;
    if (!mountSvg(hostRef.current, svgMarkup)) setStatus("error");
  }, [showSource, status, svgMarkup]);

  const renderDiagram = !streaming && !showSource && status === "ready" && svgMarkup !== null;

  return (
    <div className={styles.wrap}>
      <div className={styles.head}>
        <span className={styles.lang}>mermaid</span>
        {streaming ? <span className={styles.note}>生成完成后渲染图表</span> : null}
        {status === "error" ? <span className={styles.note}>语法待完善 · 已显示源码</span> : null}
        <span className={styles.spacer} />
        {status === "ready" ? (
          <button
            type="button"
            className={styles.act}
            onClick={() => setShowSource((prev) => !prev)}
          >
            {showSource ? "查看图表" : "查看源码"}
          </button>
        ) : null}
        <button
          type="button"
          className={copied ? `${styles.act} ${styles.done}` : styles.act}
          onClick={() => copy(code)}
        >
          <Icon name={copied ? "check" : "copy"} size={13} />
          {copied ? "已复制" : "复制"}
        </button>
      </div>
      {renderDiagram ? (
        <div className={styles.canvas} ref={hostRef} />
      ) : (
        <pre className={styles.source}>
          <code>{code}</code>
        </pre>
      )}
    </div>
  );
});

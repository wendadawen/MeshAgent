// KaTeX 选区复制还原：复制包含数学公式的正文时自动提取 <annotation encoding="application/x-tex"> 还原 LaTeX 源码并保留块级换行。

const PARA_BLOCK_TAGS = new Set([
  "p",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "blockquote",
  "pre",
  "table",
]);
const LINE_BLOCK_TAGS = new Set(["li", "tr", "div", "section", "aside"]);
const TABLE_CELL_TAGS = new Set(["td", "th"]);

/** 序列化含块级结构的选区片段，保留 `<p>`/`<li>`/`<br>`/`<tr>` 换行、`<pre>` 首行缩进与单元格分隔，并跳过操作按钮 chrome 与 `.katex-mathml`。 */
function serializeFragmentWithBreaks(root: HTMLElement): string {
  let out = "";
  let pendingBreaks = 0;
  let preDepth = 0;

  const flushBreaks = () => {
    if (pendingBreaks === 0 || out.length === 0) {
      pendingBreaks = 0;
      return;
    }
    let trailing = 0;
    for (let i = out.length - 1; i >= 0 && out.charCodeAt(i) === 10; i -= 1) trailing += 1;
    const needed = pendingBreaks - trailing;
    if (needed > 0) out += "\n".repeat(needed);
    pendingBreaks = 0;
  };

  const walk = (node: Node) => {
    if (node.nodeType === Node.TEXT_NODE) {
      const value = node.nodeValue ?? "";
      if (!value) return;
      // 跳过块元素之间的纯空白缩进文本，但绝不丢弃 `<pre>` 内首行代码缩进。
      if (preDepth === 0 && pendingBreaks > 0 && /^[ \t\r\n]+$/.test(value)) return;
      flushBreaks();
      out += value;
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE) return;
    const el = node as Element;
    if (el.hasAttribute("data-copy-ignore") || el.classList.contains("katex-mathml")) return;
    const tag = el.tagName.toLowerCase();
    if (tag === "br") {
      flushBreaks();
      out += "\n";
      return;
    }
    const blockLevel = PARA_BLOCK_TAGS.has(tag) ? 2 : LINE_BLOCK_TAGS.has(tag) ? 1 : 0;
    if (blockLevel > 0 && out.length > 0) {
      pendingBreaks = Math.max(pendingBreaks, blockLevel);
    }
    if (tag === "pre") preDepth += 1;
    for (let child = el.firstChild; child; child = child.nextSibling) {
      walk(child);
    }
    if (tag === "pre") preDepth -= 1;
    if (TABLE_CELL_TAGS.has(tag)) {
      const next = el.nextElementSibling;
      if (next && TABLE_CELL_TAGS.has(next.tagName.toLowerCase())) {
        flushBreaks();
        out += "\t";
      }
    } else if (blockLevel > 0 && out.length > 0) {
      pendingBreaks = Math.max(pendingBreaks, blockLevel);
    }
  };

  for (let child = root.firstChild; child; child = child.nextSibling) {
    walk(child);
  }
  return out.replace(/\n{3,}/g, "\n\n");
}

function findEnclosingKatex(node: Node): Element | null {
  const el = node instanceof Element ? node : node.parentElement;
  if (!el) return null;
  return el.closest(".katex-display") ?? el.closest(".katex");
}

/** 从选区中还原 LaTeX 公式源码；若当前选区不含 KaTeX 节点则返回 null（交由浏览器原生复制）。 */
export function extractLatexSelectionText(root: HTMLElement): string | null {
  const sel = window.getSelection();
  if (!sel || sel.isCollapsed || sel.rangeCount === 0) return null;

  const range = sel.getRangeAt(0);
  if (!root.contains(range.commonAncestorContainer)) {
    const intersects =
      typeof range.intersectsNode === "function" ? range.intersectsNode(root) : false;
    if (!intersects) return null;
  }

  // 若选区起点或终点落在可见 `.katex-html` 内部，扩展克隆副本至整颗 `.katex-display`/`.katex` 以保留 `<annotation>`。
  const startKatex = findEnclosingKatex(range.startContainer);
  const endKatex = findEnclosingKatex(range.endContainer);
  const expandStart = Boolean(startKatex && root.contains(startKatex));
  const expandEnd = Boolean(endKatex && root.contains(endKatex));
  let copyRange = range;
  if (expandStart || expandEnd) {
    copyRange = range.cloneRange();
    if (expandStart && startKatex) copyRange.setStartBefore(startKatex);
    if (expandEnd && endKatex) copyRange.setEndAfter(endKatex);
  }

  const wrapper = document.createElement("div");
  wrapper.appendChild(copyRange.cloneContents());

  // 仅当选区内确实包含 KaTeX 公式节点时接管复制，纯文本选区完全不干预。
  const displayNodes = Array.from(wrapper.querySelectorAll(".katex-display"));
  const inlineNodes = Array.from(wrapper.querySelectorAll(".katex")).filter(
    (node) => !node.closest(".katex-display"),
  );
  if (displayNodes.length === 0 && inlineNodes.length === 0) {
    const enclosingKatex = findEnclosingKatex(range.commonAncestorContainer);
    if (!enclosingKatex) return null;
    const tex = enclosingKatex
      .querySelector('annotation[encoding="application/x-tex"]')
      ?.textContent?.trim();
    if (tex) return enclosingKatex.classList.contains("katex-display") ? `$$${tex}$$` : `$${tex}$`;
    const clone = enclosingKatex.cloneNode(true) as HTMLElement;
    return serializeFragmentWithBreaks(clone);
  }

  for (const node of displayNodes) {
    const tex = node.querySelector('annotation[encoding="application/x-tex"]')?.textContent?.trim();
    if (tex) {
      node.replaceWith(document.createTextNode(`\n$$${tex}$$\n`));
    } else {
      node.querySelectorAll(".katex-mathml").forEach((el) => el.remove());
    }
  }
  for (const node of inlineNodes) {
    const tex = node.querySelector('annotation[encoding="application/x-tex"]')?.textContent?.trim();
    if (tex) {
      node.replaceWith(document.createTextNode(`$${tex}$`));
    } else {
      node.querySelectorAll(".katex-mathml").forEach((el) => el.remove());
    }
  }

  return serializeFragmentWithBreaks(wrapper);
}

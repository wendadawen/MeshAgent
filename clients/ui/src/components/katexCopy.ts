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

/** 序列化含块级结构的选区片段，保留 `<p>`/`<li>`/`<br>`/`<tr>` 换行与单元格制表符分隔。 */
function serializeFragmentWithBreaks(root: HTMLElement): string {
  let out = "";
  let pendingBreaks = 0;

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
      // 跳过块元素之间的纯空白缩进文本，避免 `<p>A</p>\n<p>B</p>` 产生多余空行与空格。
      if (pendingBreaks > 0 && /^[ \t\r\n]+$/.test(value)) return;
      flushBreaks();
      out += value;
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE) return;
    const el = node as Element;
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
    for (let child = el.firstChild; child; child = child.nextSibling) {
      walk(child);
    }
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

  const wrapper = document.createElement("div");
  wrapper.appendChild(range.cloneContents());

  // 仅当选区内确实包含 KaTeX 公式节点时接管复制，纯文本选区完全不干预。
  const displayNodes = Array.from(wrapper.querySelectorAll(".katex-display"));
  const inlineNodes = Array.from(wrapper.querySelectorAll(".katex")).filter(
    (node) => !node.closest(".katex-display"),
  );
  if (displayNodes.length === 0 && inlineNodes.length === 0) {
    // 若用户拖选起点/终点正好落在单个 .katex 内部，cloneContents 可能只有子树，检查祖先是否位于 .katex 内。
    const ancestorEl =
      range.commonAncestorContainer instanceof Element
        ? range.commonAncestorContainer
        : range.commonAncestorContainer.parentElement;
    const enclosingKatex = ancestorEl?.closest(".katex-display, .katex");
    if (!enclosingKatex) return null;
    const tex = enclosingKatex
      .querySelector('annotation[encoding="application/x-tex"]')
      ?.textContent?.trim();
    if (!tex) return null;
    return enclosingKatex.classList.contains("katex-display") ? `$$${tex}$$` : `$${tex}$`;
  }

  let replaced = false;
  for (const node of displayNodes) {
    const tex = node.querySelector('annotation[encoding="application/x-tex"]')?.textContent?.trim();
    if (!tex) continue;
    node.replaceWith(document.createTextNode(`\n$$${tex}$$\n`));
    replaced = true;
  }
  for (const node of inlineNodes) {
    const tex = node.querySelector('annotation[encoding="application/x-tex"]')?.textContent?.trim();
    if (!tex) continue;
    node.replaceWith(document.createTextNode(`$${tex}$`));
    replaced = true;
  }

  if (!replaced) return null;
  return serializeFragmentWithBreaks(wrapper);
}

// KaTeX 选区复制还原：复制包含数学公式的正文时自动提取 <annotation encoding="application/x-tex"> 还原 LaTeX 源码。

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
  return (wrapper.textContent ?? "").replace(/\n{3,}/g, "\n\n");
}

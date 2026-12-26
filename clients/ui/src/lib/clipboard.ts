// 零状态跨端剪贴板写入工具：优先走可选原生桥回调，其余平台走 Clipboard API 并自动回退到隐藏 textarea。

type NativeClipboardWriter = (text: string) => Promise<boolean | null>;

/** 将纯文本写入剪贴板；支持注入原生桥实现（返回 null 或 false 时自动降级到 Web 链路）。 */
export async function writeClipboardText(
  text: string,
  nativeWrite?: NativeClipboardWriter,
): Promise<boolean> {
  if (nativeWrite) {
    try {
      const native = await nativeWrite(text);
      if (native === true) return true;
    } catch {
      // 原生桥异常时回退到 Web 剪贴板链路
    }
  }
  if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // 部分 WebView 在失焦或权限受限时拒绝 Clipboard API，走回退路径。
    }
  }
  if (typeof document === "undefined" || !document.body) return false;
  const prevActive = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  const selection = typeof window !== "undefined" ? window.getSelection?.() : null;
  const savedRanges: Range[] = [];
  if (selection) {
    for (let i = 0; i < selection.rangeCount; i += 1) {
      savedRanges.push(selection.getRangeAt(i).cloneRange());
    }
  }
  const box = document.createElement("textarea");
  box.value = text;
  box.setAttribute("readonly", "");
  box.style.position = "fixed";
  box.style.opacity = "0";
  box.style.pointerEvents = "none";
  // 通过 copy 事件直写原始文本，防止 <textarea> 规范化改写 CRLF/CR。
  const onCopy = (event: ClipboardEvent) => {
    if (!event.clipboardData) return;
    event.clipboardData.setData("text/plain", text);
    event.preventDefault();
  };
  document.addEventListener("copy", onCopy, true);
  document.body.appendChild(box);
  try {
    box.focus({ preventScroll: true });
    box.select();
    box.setSelectionRange(0, box.value.length);
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    document.removeEventListener("copy", onCopy, true);
    if (box.parentNode) box.parentNode.removeChild(box);
    if (selection) {
      try {
        selection.removeAllRanges();
        for (const range of savedRanges) selection.addRange(range);
      } catch {
        // 原选区节点已卸载时忽略
      }
    }
    try {
      prevActive?.focus({ preventScroll: true });
    } catch {
      // 原焦点元素已卸载时忽略
    }
  }
}

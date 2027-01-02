// 零状态基础运行时工具：严格 Base64 字节解码、有界并发扇出与跨端剪贴板写入。

const BASE64_RE = /^[A-Za-z0-9+/]*={0,2}$/;
const B64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const UNSAFE_KEYS = new Set(["__proto__", "constructor", "prototype"]);

/** 拦截原型污染键名。 */
export const isSafeKey = (key: string): boolean => !UNSAFE_KEYS.has(key);

/** 判断对象是否包含指定自有键（安全兼容 null 原型对象）。 */
export const hasOwn = (obj: object, key: string): boolean =>
  Object.prototype.hasOwnProperty.call(obj, key);

/** 创建无原型对象字典，避免键名与 Object.prototype 属性冲突。 */
export const nullRecord = <T>(): Record<string, T> => Object.create(null) as Record<string, T>;

/** 安全读取字典自有键，排除原型链与危险键。 */
export function ownGet<T>(
  record: Record<string, T> | undefined,
  key: string | null | undefined,
): T | undefined {
  return record && key && isSafeKey(key) && hasOwn(record, key) ? record[key] : undefined;
}

/** 安全转义 CSS 属性选择器标识符（兼容未提供 CSS.escape 的环境）。 */
export function escapeCssIdent(value: string): string {
  return typeof CSS !== "undefined" && typeof CSS.escape === "function"
    ? CSS.escape(value)
    : value.replace(/["\\]/g, "\\$&");
}

/** 标准规范 Base64（无空白、长度对齐、仅字母数字与 `+/=` 且遵循 RFC 4648 §3.5 填充低位归零）。 */
export function isCanonicalBase64(value: string): boolean {
  if (value.length % 4 !== 0 || !BASE64_RE.test(value)) return false;
  if (value.endsWith("==")) {
    const idx = B64_ALPHABET.indexOf(value[value.length - 3]!);
    return idx >= 0 && (idx & 0x0f) === 0;
  }
  if (value.endsWith("=")) {
    const idx = B64_ALPHABET.indexOf(value[value.length - 2]!);
    return idx >= 0 && (idx & 0x03) === 0;
  }
  return true;
}

/** 解码为字节；失败时抛出明确错误，不再静默返回空数组。 */
export function base64ToBytes(b64: string): Uint8Array<ArrayBuffer> {
  if (!isCanonicalBase64(b64)) throw new Error("Base64 内容无效");
  let binary: string;
  try {
    binary = atob(b64);
  } catch {
    throw new Error("Base64 解码失败");
  }
  const buf = new ArrayBuffer(binary.length);
  const bytes = new Uint8Array(buf);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

/** 批量只读/归档扇出 RPC 的默认最大并发数，远低于服务端单连接并发限额。 */
export const RPC_FANOUT_CONCURRENCY = 6;

/** 超过这么大的文件，查找时不再把没读到的部分读完，避免占满内存。 */
export const MAX_SEARCH_LOAD_BYTES = 32 * 1024 * 1024;

/** 按最大并发度依次消费任务，单任务失败不打断其余任务，整体承诺始终结束。 */
export function runWithConcurrency<T>(
  items: readonly T[],
  limit: number,
  worker: (item: T) => Promise<void>,
  shouldContinue: () => boolean = () => true,
): Promise<void> {
  if (items.length === 0) return Promise.resolve();
  let cursor = 0;
  // 非有限或非正并发度统一回退到 1，防止 NaN 使任务被静默丢弃。
  const safeLimit = Number.isFinite(limit) ? Math.max(1, Math.floor(limit)) : 1;
  const count = Math.min(safeLimit, items.length);
  const loop = async () => {
    while (cursor < items.length) {
      let keepGoing = false;
      try {
        keepGoing = shouldContinue();
      } catch {
        return;
      }
      if (!keepGoing) return;
      const item = items[cursor++]!;
      try {
        await worker(item);
      } catch {
        // 调用方负责记录或上报错误；此处仅防未捕获异常提前终止其余任务。
      }
    }
  };
  return Promise.all(Array.from({ length: count }, () => loop())).then(() => undefined);
}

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

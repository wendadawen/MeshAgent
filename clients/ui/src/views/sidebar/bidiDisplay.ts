// 侧栏 BiDi 控制字符可见转义：防止 Trojan Source / RLO 欺骗渲染（V50-272 / V50-720）。

const BIDI_DISPLAY_RE = /[\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;

/** 将 BiDi 方向控制字符转义为 `[U+XXXX]` 可见标记，配合 `<bdi>` 隔离渲染。 */
export function safeBidiText(text: string): string {
  return text.replace(
    BIDI_DISPLAY_RE,
    (ch) => `[U+${(ch.codePointAt(0) ?? 0).toString(16).toUpperCase().padStart(4, "0")}]`,
  );
}

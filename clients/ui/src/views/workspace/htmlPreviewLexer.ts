// HTML 预览词法底层原语：对齐 Rust `html_preview_sanitize_lexer.rs`，
// 提供 RAWTEXT/RCDATA、`<script>` 线性 escaped/double-escaped 状态机、外来内容集成点/breakout 判定与字符引用解码。

const RAWTEXT_RCDATA_TAGS = new Set([
  "style",
  "textarea",
  "title",
  "xmp",
  "iframe",
  "noembed",
  "noframes",
  "noscript",
]);

const SVG_INTEGRATION_TAGS = new Set(["foreignobject", "desc", "title"]);
const MATH_INTEGRATION_TAGS = new Set(["mi", "mo", "mn", "ms", "mtext"]);

const HTML_BREAKOUT_TAGS = new Set([
  "b",
  "big",
  "blockquote",
  "body",
  "br",
  "center",
  "code",
  "dd",
  "div",
  "dl",
  "dt",
  "em",
  "embed",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "head",
  "hr",
  "i",
  "img",
  "li",
  "listing",
  "menu",
  "meta",
  "nobr",
  "ol",
  "p",
  "pre",
  "ruby",
  "s",
  "small",
  "span",
  "strong",
  "sub",
  "sup",
  "table",
  "tt",
  "u",
  "ul",
  "var",
]);

const HTML_NON_VOID_SPECIAL_TAGS = new Set([
  "address",
  "article",
  "aside",
  "blockquote",
  "body",
  "button",
  "caption",
  "center",
  "colgroup",
  "dd",
  "details",
  "dialog",
  "dir",
  "div",
  "dl",
  "dt",
  "fieldset",
  "figcaption",
  "figure",
  "footer",
  "form",
  "frame",
  "frameset",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "head",
  "header",
  "hgroup",
  "html",
  "li",
  "listing",
  "main",
  "marquee",
  "menu",
  "nav",
  "object",
  "ol",
  "p",
  "pre",
  "search",
  "section",
  "select",
  "summary",
  "table",
  "tbody",
  "td",
  "tfoot",
  "th",
  "thead",
  "tr",
  "ul",
]);

const NAMED_HTML_ENTITIES: Readonly<Record<string, string>> = {
  Tab: "\t",
  NewLine: "\n",
  nbsp: "\u00a0",
  amp: "&",
  lt: "<",
  gt: ">",
  quot: '"',
  apos: "'",
  colon: ":",
  semi: ";",
  sol: "/",
  bsol: "\\",
  period: ".",
  comma: ",",
  hyphen: "-",
  dash: "-",
  minus: "-",
  equals: "=",
  lpar: "(",
  rpar: ")",
};

const HTML_CHAR_REF_RE = /&(?:#[xX]([0-9a-fA-F]+);?|#([0-9]+);?|([a-zA-Z]+);)/g;

export function isAsciiWs(ch: string | undefined): boolean {
  return ch === " " || ch === "\t" || ch === "\n" || ch === "\r" || ch === "\f";
}

export function isAsciiAlpha(code: number): boolean {
  return (code >= 65 && code <= 90) || (code >= 97 && code <= 122);
}

export function isTagBoundary(ch: string | undefined): boolean {
  return ch === ">" || ch === "/" || isAsciiWs(ch);
}

export function toAsciiLower(raw: string): string {
  let out = "";
  for (let i = 0; i < raw.length; i += 1) {
    const code = raw.charCodeAt(i);
    out += code >= 65 && code <= 90 ? String.fromCharCode(code + 32) : raw[i]!;
  }
  return out;
}

export function matchAsciiWord(html: string, pos: number, lowerWord: string): boolean {
  if (pos + lowerWord.length > html.length) return false;
  for (let i = 0; i < lowerWord.length; i += 1) {
    let code = html.charCodeAt(pos + i);
    if (code >= 65 && code <= 90) code += 32;
    if (code !== lowerWord.charCodeAt(i)) return false;
  }
  return true;
}

export function trimAsciiWs(raw: string): string {
  return raw.replace(/^[\t\n\f\r ]+|[\t\n\f\r ]+$/g, "");
}

export function decodeHtmlCharRefs(raw: string): string {
  if (!raw.includes("&")) return raw;
  return raw.replace(HTML_CHAR_REF_RE, (full, hex?: string, dec?: string, named?: string) => {
    if (hex !== undefined || dec !== undefined) {
      const cp = Number.parseInt(hex ?? dec ?? "", hex !== undefined ? 16 : 10);
      if (!Number.isFinite(cp) || cp < 0 || cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) {
        return "\uFFFD";
      }
      return cp === 0 ? "\uFFFD" : String.fromCodePoint(cp);
    }
    if (named !== undefined && Object.prototype.hasOwnProperty.call(NAMED_HTML_ENTITIES, named)) {
      return NAMED_HTML_ENTITIES[named]!;
    }
    return full;
  });
}

export function isRawtextOrRcdata(name: string): boolean {
  return RAWTEXT_RCDATA_TAGS.has(name);
}

export function svgIntegrationName(name: string): string | null {
  return SVG_INTEGRATION_TAGS.has(name) ? name : null;
}

export function mathIntegrationName(name: string, isHtmlEncoding: boolean): string | null {
  if (MATH_INTEGRATION_TAGS.has(name)) return name;
  return isHtmlEncoding && name === "annotation-xml" ? name : null;
}

export function isHtmlBreakoutTag(name: string, isFontBreakout: boolean): boolean {
  return name === "font" ? isFontBreakout : HTML_BREAKOUT_TAGS.has(name);
}

export function isHtmlNonVoidSpecialTag(name: string): boolean {
  return HTML_NON_VOID_SPECIAL_TAGS.has(name);
}

export function skipToGt(html: string, start: number): number {
  const gt = html.indexOf(">", start);
  return gt < 0 ? html.length : gt + 1;
}

export function skipCdata(html: string, start: number): number {
  const end = html.indexOf("]]>", start);
  return end < 0 ? html.length : end + 3;
}

/** 统一 HTML5 起始/闭合标签属性状态机：跳过单/双引号内的 `>`，未闭合返回 null 立即收敛。 */
export function scanTagAttrs(
  html: string,
  start: number,
  onAttr?: (name: string, value: string) => void,
): { end: number; selfClosing: boolean } | null {
  let i = start;
  while (i < html.length) {
    while (i < html.length && isAsciiWs(html[i])) i += 1;
    if (i >= html.length) return null;
    if (html[i] === ">") return { end: i + 1, selfClosing: false };
    if (html[i] === "/") {
      i += 1;
      if (html[i] === ">") return { end: i + 1, selfClosing: true };
      continue;
    }
    const nameStart = i;
    if (html[i] === "=") i += 1;
    while (
      i < html.length &&
      !isAsciiWs(html[i]) &&
      html[i] !== "=" &&
      html[i] !== "/" &&
      html[i] !== ">"
    ) {
      i += 1;
    }
    const attrName = html.slice(nameStart, i);
    while (i < html.length && isAsciiWs(html[i])) i += 1;
    let attrVal = "";
    if (html[i] === "=") {
      i += 1;
      while (i < html.length && isAsciiWs(html[i])) i += 1;
      if (i >= html.length) return null;
      const ch = html[i]!;
      if (ch === ">") {
        onAttr?.(attrName, attrVal);
        return { end: i + 1, selfClosing: false };
      }
      if (ch === '"' || ch === "'") {
        i += 1;
        const valStart = i;
        while (i < html.length && html[i] !== ch) i += 1;
        if (i >= html.length) return null;
        attrVal = html.slice(valStart, i);
        i += 1;
      } else {
        const valStart = i;
        while (i < html.length && !isAsciiWs(html[i]) && html[i] !== ">") i += 1;
        attrVal = html.slice(valStart, i);
      }
    }
    onAttr?.(attrName, attrVal);
  }
  return null;
}

/** 扫描 RAWTEXT/RCDATA 闭合标签，引号感知跳过属性内 `>`。 */
export function skipRawtextOrRcdata(html: string, start: number, tag: string): number {
  const target = `</${tag}`;
  let idx = start;
  while (idx < html.length) {
    const lt = html.indexOf("<", idx);
    if (lt < 0) return html.length;
    if (matchAsciiWord(html, lt, target) && isTagBoundary(html[lt + target.length])) {
      const closed = scanTagAttrs(html, lt + target.length);
      return closed ? closed.end : html.length;
    }
    idx = lt + 1;
  }
  return html.length;
}

/** 严格 O(N) `<script>` data / escaped / double-escaped 状态机，处理 `<!-->` / `<!--->` 与闭合标签引号。 */
export function skipScriptData(html: string, start: number): number {
  let state: "data" | "escaped" | "doubleEscaped" = "data";
  let i = start;
  let nextLt = -2;
  let nextDash = -2;

  while (i < html.length) {
    if (state === "data") {
      if (nextLt < i) {
        const found = html.indexOf("<", i);
        nextLt = found < 0 ? html.length : found;
      }
      if (nextLt >= html.length) return html.length;
      const lt = nextLt;
      if (html.startsWith("<!-->", lt)) {
        i = lt + 5;
        continue;
      }
      if (html.startsWith("<!--->", lt)) {
        i = lt + 6;
        continue;
      }
      if (html.startsWith("<!--", lt)) {
        state = "escaped";
        i = lt + 4;
        continue;
      }
      if (matchAsciiWord(html, lt, "</script") && isTagBoundary(html[lt + 8])) {
        const closed = scanTagAttrs(html, lt + 8);
        return closed ? closed.end : html.length;
      }
      i = lt + 1;
      continue;
    }

    if (nextLt < i) {
      const found = html.indexOf("<", i);
      nextLt = found < 0 ? html.length : found;
    }
    if (nextDash < i) {
      const found = html.indexOf("-", i);
      nextDash = found < 0 ? html.length : found;
    }
    i = nextLt < nextDash ? nextLt : nextDash;
    if (i >= html.length) return html.length;

    if (i === nextDash && html.startsWith("-->", i)) {
      state = state === "doubleEscaped" ? "escaped" : "data";
      i += 3;
      continue;
    }
    if (i === nextLt) {
      if (matchAsciiWord(html, i, "</script") && isTagBoundary(html[i + 8])) {
        if (state === "doubleEscaped") {
          state = "escaped";
          i += 8;
          continue;
        }
        const closed = scanTagAttrs(html, i + 8);
        return closed ? closed.end : html.length;
      }
      if (state === "escaped" && matchAsciiWord(html, i, "<script") && isTagBoundary(html[i + 7])) {
        state = "doubleEscaped";
        i += 7;
        continue;
      }
    }
    i += 1;
  }
  return html.length;
}

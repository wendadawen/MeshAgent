// HTML 预览轻量词法器：纯 ASCII 大小写无关扫描（免疫 U+0130 `İ` 偏移错位），
// 对齐后端 `html_preview_sanitize.rs` 剥离全部真实 `<meta http-equiv="refresh">` 标签。

import {
  decodeHtmlCharRefs,
  isAsciiAlpha,
  isAsciiWs,
  isHtmlBreakoutTag,
  isHtmlNonVoidSpecialTag,
  isRawtextOrRcdata,
  matchAsciiWord,
  mathIntegrationName,
  scanTagAttrs,
  skipCdata,
  skipRawtextOrRcdata,
  skipScriptData,
  skipToGt,
  svgIntegrationName,
  toAsciiLower,
  trimAsciiWs,
} from "./htmlPreviewLexer";

export { isAsciiWs, matchAsciiWord };

type ForeignFrame =
  | { kind: "svg" }
  | { kind: "math" }
  | { kind: "integration"; name: string }
  | {
      kind: "htmlSpecial";
      name: string;
      prevSvgs: number;
      prevMaths: number;
      prevInts: ReadonlyMap<string, number>;
    };

/**
 * 跟踪 `<svg>`/`<math>`、集成点与集成点内未闭合 HTML special 阻断元素：
 * 当前段内仅存最多 9 种集成点键与 `svg`/`math` 计数，确保退栈与 breakout 严格均摊 O(1)。
 */
class ForeignStack {
  private frames: ForeignFrame[] = [];
  private segSvgs = 0;
  private segMaths = 0;
  private segInts = new Map<string, number>();

  inForeign(): boolean {
    const top = this.frames[this.frames.length - 1];
    return top !== undefined && (top.kind === "svg" || top.kind === "math");
  }

  inHtmlInsideIntegration(): boolean {
    const top = this.frames[this.frames.length - 1];
    return top !== undefined && (top.kind === "integration" || top.kind === "htmlSpecial");
  }

  topKind(): ForeignFrame["kind"] | null {
    return this.frames[this.frames.length - 1]?.kind ?? null;
  }

  pushSvg() {
    this.frames.push({ kind: "svg" });
    this.segSvgs += 1;
  }

  pushMath() {
    this.frames.push({ kind: "math" });
    this.segMaths += 1;
  }

  pushIntegration(name: string) {
    this.frames.push({ kind: "integration", name });
    this.segInts.set(name, (this.segInts.get(name) ?? 0) + 1);
  }

  pushHtmlSpecial(name: string) {
    this.frames.push({
      kind: "htmlSpecial",
      name,
      prevSvgs: this.segSvgs,
      prevMaths: this.segMaths,
      prevInts: new Map(this.segInts),
    });
    this.segSvgs = 0;
    this.segMaths = 0;
    this.segInts.clear();
  }

  private decFrame(frame: ForeignFrame) {
    if (frame.kind === "svg") this.segSvgs = Math.max(0, this.segSvgs - 1);
    else if (frame.kind === "math") this.segMaths = Math.max(0, this.segMaths - 1);
    else if (frame.kind === "integration") {
      const next = (this.segInts.get(frame.name) ?? 1) - 1;
      if (next <= 0) this.segInts.delete(frame.name);
      else this.segInts.set(frame.name, next);
    }
  }

  breakout() {
    while (this.inForeign()) {
      this.decFrame(this.frames.pop()!);
    }
  }

  popEndTag(name: string) {
    if (this.frames.length === 0) return;
    const top = this.frames[this.frames.length - 1]!;
    if (top.kind === "htmlSpecial") {
      if (top.name === name) {
        this.frames.pop();
        this.segSvgs = top.prevSvgs;
        this.segMaths = top.prevMaths;
        this.segInts = new Map(top.prevInts);
      }
      return;
    }
    const isTargetSvg = name === "svg" && this.segSvgs > 0;
    const isTargetMath = name === "math" && this.segMaths > 0;
    const isTargetInt = (this.segInts.get(name) ?? 0) > 0;
    if (!isTargetSvg && !isTargetMath && !isTargetInt) return;

    while (this.frames.length > 0) {
      const frame = this.frames[this.frames.length - 1]!;
      if (frame.kind === "htmlSpecial") break;
      this.frames.pop();
      this.decFrame(frame);
      if (isTargetSvg && frame.kind === "svg") break;
      if (isTargetMath && frame.kind === "math") break;
      if (isTargetInt && frame.kind === "integration" && frame.name === name) break;
    }
  }
}

/** 将孤立 UTF-16 代理项（0xD800..=0xDFFF）替换为 U+FFFD，保持合法代理对不变。 */
export function replaceLoneSurrogates(input: string): string {
  let out: string[] | null = null;
  let cursor = 0;
  for (let i = 0; i < input.length; i += 1) {
    const code = input.charCodeAt(i);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = i + 1 < input.length ? input.charCodeAt(i + 1) : 0;
      if (next >= 0xdc00 && next <= 0xdfff) {
        i += 1;
        continue;
      }
    } else if (code < 0xdc00 || code > 0xdfff) {
      continue;
    }
    if (!out) out = [];
    out.push(input.slice(cursor, i), "\uFFFD");
    cursor = i + 1;
  }
  if (!out) return input;
  out.push(input.slice(cursor));
  return out.join("");
}

function findCommentEnd(html: string, start: number): number | null {
  for (let i = start; i + 2 < html.length; i += 1) {
    if (html.startsWith("-->", i)) return i + 3;
    if (html.startsWith("--!>", i)) return i + 4;
  }
  return null;
}

export function skipCommentBody(html: string, body: number): number {
  if (html.startsWith(">", body)) return body + 1;
  if (html.startsWith("->", body)) return body + 2;
  return findCommentEnd(html, body) ?? html.length;
}

export function matchDoctype(html: string, pos: number): number | null {
  if (!matchAsciiWord(html, pos, "<!doctype")) return null;
  const gt = html.indexOf(">", pos + 9);
  return gt < 0 ? null : gt + 1;
}

function scanTagNameEnd(html: string, start: number): number {
  let i = start;
  while (i < html.length && !isAsciiWs(html[i]) && html[i] !== "/" && html[i] !== ">") i += 1;
  return i;
}

interface ParsedOpenTag {
  name: string;
  end: number;
  selfClosing: boolean;
  isMetaRefresh: boolean;
  isFontBreakout: boolean;
  isMathHtmlEncoding: boolean;
}

/** 单遍线性 HTML5 起始标签解析器（按 §13.2.5.8 在空白/`/`/`>` 结束标签名，遇未闭合标签立即收敛防 O(N²)）。 */
export function parseOpenTag(html: string, start: number): ParsedOpenTag | null {
  if (html[start] !== "<" || start + 1 >= html.length) return null;
  if (!isAsciiAlpha(html.charCodeAt(start + 1))) return null;
  const nameEnd = scanTagNameEnd(html, start + 1);
  if (nameEnd >= html.length) return null;
  const name = toAsciiLower(html.slice(start + 1, nameEnd));
  const checkMeta = name === "meta";
  const checkFont = name === "font";
  const checkAnnotation = name === "annotation-xml";
  let isMetaRefresh = false;
  let isFontBreakout = false;
  let isMathHtmlEncoding = false;
  let seenEncoding = false;

  const scanned = scanTagAttrs(html, nameEnd, (rawAttrName, rawAttrVal) => {
    const attrName = toAsciiLower(rawAttrName);
    if (checkMeta) {
      const decName = trimAsciiWs(toAsciiLower(decodeHtmlCharRefs(rawAttrName)));
      if (decName === "http-equiv") {
        const decVal = trimAsciiWs(toAsciiLower(decodeHtmlCharRefs(rawAttrVal)));
        if (decVal === "refresh") isMetaRefresh = true;
      }
    } else if (checkFont && (attrName === "color" || attrName === "face" || attrName === "size")) {
      isFontBreakout = true;
    } else if (checkAnnotation && attrName === "encoding" && !seenEncoding) {
      // 按 HTML5 §13.2.5.33 仅取首个 encoding 属性，且不做首尾空白裁剪。
      seenEncoding = true;
      const decVal = toAsciiLower(decodeHtmlCharRefs(rawAttrVal));
      if (decVal === "text/html" || decVal === "application/xhtml+xml") isMathHtmlEncoding = true;
    }
  });
  if (!scanned) return null;
  return {
    name,
    end: scanned.end,
    selfClosing: scanned.selfClosing,
    isMetaRefresh,
    isFontBreakout,
    isMathHtmlEncoding,
  };
}

function handleForeignOpenTag(foreign: ForeignStack, tag: ParsedOpenTag) {
  if (isHtmlBreakoutTag(tag.name, tag.isFontBreakout)) {
    foreign.breakout();
    return;
  }
  if (tag.selfClosing) return;
  const top = foreign.topKind();
  const integration =
    top === "svg"
      ? svgIntegrationName(tag.name)
      : top === "math"
        ? mathIntegrationName(tag.name, tag.isMathHtmlEncoding)
        : null;
  if (integration) foreign.pushIntegration(integration);
  else if (tag.name === "svg") foreign.pushSvg();
  else if (tag.name === "math") foreign.pushMath();
}

/** 清理孤立代理项并单遍线性剥离全部真实 HTML `<meta http-equiv="refresh">` 标签。 */
export function stripMetaRefresh(rawHtml: string): string {
  const html = replaceLoneSurrogates(rawHtml);
  const parts: string[] = [];
  const foreign = new ForeignStack();
  let cursor = 0;
  let i = 0;

  while (i < html.length) {
    const lt = html.indexOf("<", i);
    if (lt < 0) break;
    if (html.startsWith("<!--", lt)) {
      i = skipCommentBody(html, lt + 4);
      continue;
    }
    if (foreign.inForeign() && html.startsWith("<![CDATA[", lt)) {
      i = skipCdata(html, lt + 9);
      continue;
    }
    if (html.startsWith("<?", lt) || html.startsWith("<!", lt)) {
      i = skipToGt(html, lt + 2);
      continue;
    }
    if (html.startsWith("</", lt)) {
      if (lt + 2 >= html.length) break;
      const after = html[lt + 2]!;
      if (after === ">") {
        i = lt + 3;
        continue;
      }
      if (!isAsciiAlpha(html.charCodeAt(lt + 2))) {
        i = skipToGt(html, lt + 2);
        continue;
      }
      const nameEnd = scanTagNameEnd(html, lt + 2);
      const closed = scanTagAttrs(html, nameEnd);
      if (!closed) break;
      const closeName = toAsciiLower(html.slice(lt + 2, nameEnd));
      if (foreign.inForeign() && (closeName === "br" || closeName === "p")) {
        foreign.breakout();
      } else {
        foreign.popEndTag(closeName);
      }
      i = closed.end;
      continue;
    }
    if (lt + 1 >= html.length) break;
    if (!isAsciiAlpha(html.charCodeAt(lt + 1))) {
      i = lt + 1;
      continue;
    }
    const tag = parseOpenTag(html, lt);
    if (!tag) break;
    if (foreign.inForeign()) {
      if (tag.isMetaRefresh) {
        parts.push(html.slice(cursor, lt));
        cursor = tag.end;
        foreign.breakout();
      } else {
        handleForeignOpenTag(foreign, tag);
      }
      i = tag.end;
      continue;
    }
    if (tag.isMetaRefresh) {
      parts.push(html.slice(cursor, lt));
      cursor = tag.end;
      i = tag.end;
      continue;
    }
    if (tag.name === "plaintext") break;
    if (tag.name === "script") {
      i = skipScriptData(html, tag.end);
      continue;
    }
    if (isRawtextOrRcdata(tag.name)) {
      i = skipRawtextOrRcdata(html, tag.end, tag.name);
      continue;
    }
    if (!tag.selfClosing) {
      if (tag.name === "svg") foreign.pushSvg();
      else if (tag.name === "math") foreign.pushMath();
      else if (foreign.inHtmlInsideIntegration() && isHtmlNonVoidSpecialTag(tag.name)) {
        foreign.pushHtmlSpecial(tag.name);
      }
    }
    i = tag.end;
  }

  if (parts.length === 0) return html;
  parts.push(html.slice(cursor));
  return parts.join("");
}

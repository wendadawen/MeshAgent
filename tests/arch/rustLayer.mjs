// Rust server 内部三层依赖边界分析：`crate::`/`super::` 路径、sqlx 直调与 `#[path = "..."]` 越界扫描。

import path from "node:path";
import { skipBalanced } from "./rust.mjs";

function splitTopLevelCommas(body) {
  const parts = [];
  let start = 0;
  let depth = 0;
  for (let i = 0; i < body.length; i += 1) {
    const ch = body[i];
    if (ch === "{" || ch === "(" || ch === "[") depth += 1;
    else if (ch === "}" || ch === ")" || ch === "]") depth -= 1;
    else if (ch === "," && depth === 0) {
      parts.push(body.slice(start, i).trim());
      start = i + 1;
    }
  }
  parts.push(body.slice(start).trim());
  return parts.filter(Boolean);
}

function collectForbiddenPathHits(expr, remainingSupers, forbid, hits) {
  let s = expr.trim();
  let rem = remainingSupers;
  while (true) {
    if (/^self\s*::/.test(s)) s = s.replace(/^self\s*::\s*/, "");
    else if (/^super\s*::/.test(s)) {
      s = s.replace(/^super\s*::\s*/, "");
      rem -= 1;
    } else break;
  }
  if (rem < 0) return;
  if (s.startsWith("{")) {
    const end = skipBalanced(s, 0, "{", "}");
    for (const part of splitTopLevelCommas(s.slice(1, end - 1))) {
      collectForbiddenPathHits(part, rem, forbid, hits);
    }
    return;
  }
  if (rem === 0) {
    const seg = s.match(/^(?:r#)?([A-Za-z_][A-Za-z0-9_]*)/)?.[1];
    if (seg && forbid.has(seg)) hits.add(seg);
  }
}

function hasSqlxInUseTree(expr) {
  let s = expr.trim();
  if (s.startsWith("::")) s = s.slice(2).trimStart();
  if (s.startsWith("{")) {
    const end = skipBalanced(s, 0, "{", "}");
    return splitTopLevelCommas(s.slice(1, end - 1)).some(hasSqlxInUseTree);
  }
  return /^(?:r#)?sqlx(?:\b|$)/.test(s);
}

/** 拦截直接 `sqlx::`、`extern crate sqlx` 及含分组/重命名的 `use {sqlx as db};` 等绕过。 */
export function hasForbiddenSqlx(code) {
  if (/\b(?:r#)?sqlx\s*::|\bextern\s+crate\s+(?:r#)?sqlx\b/.test(code)) return true;
  for (const m of code.matchAll(/\buse\s+/g)) {
    let i = m.index + m[0].length;
    let depth = 0;
    while (i < code.length) {
      const ch = code[i];
      if (ch === "{") depth += 1;
      else if (ch === "}") depth -= 1;
      else if (ch === ";" && depth === 0) break;
      i += 1;
    }
    if (hasSqlxInUseTree(code.slice(m.index + m[0].length, i))) return true;
  }
  return false;
}

function unescapeRustString(raw) {
  return raw.replace(
    /\\\r?\n[ \t]*|\\x([0-9a-fA-F]{2})|\\u\{([0-9a-fA-F_]{1,6})\}|\\([nrt0\\'"])/g,
    (_, hex, uni, esc) => {
      if (hex !== undefined) return String.fromCharCode(Number.parseInt(hex, 16));
      if (uni !== undefined) {
        const cp = Number.parseInt(uni.replaceAll("_", ""), 16);
        return Number.isFinite(cp) && cp <= 0x10ffff ? String.fromCodePoint(cp) : "";
      }
      if (esc !== undefined) {
        return { n: "\n", r: "\r", t: "\t", 0: "\0", "\\": "\\", "'": "'", '"': '"' }[esc] ?? esc;
      }
      return "";
    },
  );
}

function parseRustStringLiteral(src, pos) {
  let i = pos;
  while (i < src.length && /\s/.test(src[i])) i += 1;
  if (src[i] === '"') {
    let j = i + 1;
    while (j < src.length && src[j] !== '"') {
      if (src[j] === "\\") j += src[j + 1] === "\r" && src[j + 2] === "\n" ? 3 : 2;
      else j += 1;
    }
    if (j >= src.length) return null;
    return { value: unescapeRustString(src.slice(i + 1, j)), end: j + 1 };
  }
  if (src[i] === "r") {
    let j = i + 1;
    let hashes = 0;
    while (src[j] === "#") {
      hashes += 1;
      j += 1;
    }
    if (src[j] === '"') {
      const close = `"${"#".repeat(hashes)}`;
      const end = src.indexOf(close, j + 1);
      if (end === -1) return null;
      return { value: src.slice(j + 1, end), end: end + close.length };
    }
  }
  return null;
}

function splitMetaItems(body) {
  const parts = [];
  let start = 0;
  let depth = 0;
  for (let i = 0, n = body.length; i < n; ) {
    const ch = body[i];
    if (ch === '"' || (ch === "r" && (body[i + 1] === '"' || body[i + 1] === "#") && (i === 0 || !/[A-Za-z0-9_]/.test(body[i - 1])))) {
      const str = parseRustStringLiteral(body, i);
      if (str) {
        i = str.end;
        continue;
      }
    }
    if (ch === "(" || ch === "[" || ch === "{") depth += 1;
    else if (ch === ")" || ch === "]" || ch === "}") depth -= 1;
    else if (ch === "," && depth === 0) {
      const seg = body.slice(start, i).trim();
      if (seg) parts.push(seg);
      start = i + 1;
    }
    i += 1;
  }
  const tail = body.slice(start).trim();
  if (tail) parts.push(tail);
  return parts;
}

function collectPathTargetsFromMeta(metaBody, out) {
  for (const item of splitMetaItems(metaBody)) {
    const pathMatch = /^(?:r#)?path\s*=/.exec(item);
    if (pathMatch) {
      const str = parseRustStringLiteral(item, pathMatch[0].length);
      if (str && item.slice(str.end).trim() === "" && str.value) out.push(str.value);
      continue;
    }
    const cfgAttrMatch = /^cfg_attr\s*\(/.exec(item);
    if (cfgAttrMatch) {
      const openIdx = cfgAttrMatch[0].length - 1;
      const closeIdx = skipBalanced(item, openIdx, "(", ")");
      if (closeIdx <= item.length && item.slice(closeIdx).trim() === "") {
        const args = splitMetaItems(item.slice(openIdx + 1, closeIdx - 1));
        for (const sub of args.slice(1)) collectPathTargetsFromMeta(sub, out);
      }
    }
  }
}

/** 扫描 `#[path = "..."]` 与 `#[cfg_attr(..., path = "...")]` 是否跨层指向 `forbid` 目录/文件。 */
export function findCrossLayerPathAttrs(codeWithStrings, fileRel, forbid) {
  const hits = new Set();
  const baseDir = path.posix.dirname(fileRel);
  const serverPrefix = "crates/server/src/";
  for (let i = 0, n = codeWithStrings.length; i < n; ) {
    if (codeWithStrings[i] === "#") {
      let j = i + 1;
      while (j < n && /\s/.test(codeWithStrings[j])) j += 1;
      if (codeWithStrings[j] === "!") {
        j += 1;
        while (j < n && /\s/.test(codeWithStrings[j])) j += 1;
      }
      if (codeWithStrings[j] === "[") {
        const attrEnd = skipBalanced(codeWithStrings, j, "[", "]");
        const inner = codeWithStrings.slice(j + 1, attrEnd - 1);
        const targets = [];
        collectPathTargetsFromMeta(inner, targets);
        for (const rawTarget of targets) {
          const normalized = rawTarget.replaceAll("\\", "/");
          const resolved = path.posix.normalize(path.posix.join(baseDir, normalized));
          if (resolved.startsWith(serverPrefix)) {
            const seg = resolved.slice(serverPrefix.length).split("/")[0]?.replace(/\.rs$/, "");
            if (seg && forbid.has(seg)) hits.add(seg);
          }
        }
        i = attrEnd;
        continue;
      }
    }
    i += 1;
  }
  return hits;
}

/** 扫描 `crate::` 与任意层级 `super::` 路径（含花括号分组与内联 mod），返回越界模块名集合。 */
export function findCrossLayerImports(code, fileDepth, forbid) {
  const hits = new Set();
  const braceStack = [];
  let inlineModDepth = 0;
  let pendingModBrace = false;
  for (let i = 0, n = code.length; i < n; ) {
    const ch = code[i];
    if (ch === "{") {
      braceStack.push(pendingModBrace);
      if (pendingModBrace) inlineModDepth += 1;
      pendingModBrace = false;
      i += 1;
    } else if (ch === "}") {
      if (braceStack.pop()) inlineModDepth -= 1;
      pendingModBrace = false;
      i += 1;
    } else if (/[A-Za-z_]/.test(ch)) {
      const start = i;
      while (i < n && /[A-Za-z0-9_]/.test(code[i])) i += 1;
      const word = code.slice(start, i);
      if (word === "mod" && code[start - 1] !== "#") {
        let j = i;
        while (j < n && /\s/.test(code[j])) j += 1;
        if (code[j] === "r" && code[j + 1] === "#") j += 2;
        const nameStart = j;
        while (j < n && /[A-Za-z0-9_]/.test(code[j])) j += 1;
        while (j < n && /\s/.test(code[j])) j += 1;
        if (j > nameStart && code[j] === "{") {
          pendingModBrace = true;
          i = j;
        }
      } else if (
        (word === "crate" || word === "super") &&
        !(start >= 2 && code[start - 1] === ":" && code[start - 2] === ":")
      ) {
        let j = i;
        while (j < n && /\s/.test(code[j])) j += 1;
        if (code[j] === ":" && code[j + 1] === ":") {
          let end = j + 2;
          while (end < n) {
            while (end < n && /\s/.test(code[end])) end += 1;
            if (code[end] === "{") {
              end = skipBalanced(code, end, "{", "}");
              break;
            }
            const segStart = end;
            if (
              code[end] === "r" &&
              code[end + 1] === "#" &&
              /[A-Za-z_]/.test(code[end + 2] ?? "")
            ) {
              end += 2;
            }
            while (end < n && /[A-Za-z0-9_]/.test(code[end])) end += 1;
            if (end === segStart) break;
            let next = end;
            while (next < n && /\s/.test(code[next])) next += 1;
            if (code[next] === ":" && code[next + 1] === ":") {
              end = next + 2;
              continue;
            }
            break;
          }
          const rem = word === "crate" ? 0 : fileDepth + inlineModDepth - 1;
          collectForbiddenPathHits(code.slice(j + 2, end), rem, forbid, hits);
          i = end;
        }
      }
    } else {
      i += 1;
    }
  }
  return hits;
}

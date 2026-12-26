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

/** 扫描 `#[path = "..."]` 与 `#[cfg_attr(..., path = "...")]` 是否跨层指向 `forbid` 目录/文件。 */
export function findCrossLayerPathAttrs(codeWithStrings, fileRel, forbid) {
  const hits = new Set();
  const baseDir = path.posix.dirname(fileRel);
  const serverPrefix = "crates/server/src/";
  const pathAttrRe = /(?:^|[\[,(\s])path\s*=\s*(?:r(#*)"([^"]*)"\1|"((?:\\.|[^"\\])*)")/g;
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
        for (const match of inner.matchAll(pathAttrRe)) {
          const rawTarget = match[2] ?? match[3]?.replace(/\\(.)/g, "$1") ?? "";
          if (!rawTarget) continue;
          const resolved = path.posix.normalize(path.posix.join(baseDir, rawTarget));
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

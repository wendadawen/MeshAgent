// CSS 注释剥离、:global 剥离、本地类提取与递归触屏安全检查。

/** 剥离 CSS 注释（保留字符串字面量与换行）。 */
export function stripCssComments(css) {
  let out = "";
  let i = 0;
  while (i < css.length) {
    const ch = css[i];
    if (ch === '"' || ch === "'") {
      let p = i + 1;
      while (p < css.length) {
        if (css[p] === "\\") p += 2;
        else if (css[p] === ch) {
          p += 1;
          break;
        } else p += 1;
      }
      out += css.slice(i, p);
      i = p;
      continue;
    }
    if (ch === "/" && css[i + 1] === "*") {
      const end = css.indexOf("*/", i + 2);
      const stop = end === -1 ? css.length : end + 2;
      out += css.slice(i, stop).replace(/[^\n]/g, "") || " ";
      i = stop;
      continue;
    }
    out += ch;
    i += 1;
  }
  return out;
}

/** 剥离 `:global(...)` 包装，避免把外部库全局类误判为本地 CSS Modules 类。 */
export function stripCssGlobalBlocks(css) {
  let out = "";
  let i = 0;
  while (i < css.length) {
    if (css.startsWith(":global(", i)) {
      let depth = 1;
      i += 8;
      while (i < css.length && depth > 0) {
        if (css[i] === "(") depth += 1;
        else if (css[i] === ")") depth -= 1;
        i += 1;
      }
      continue;
    }
    out += css[i];
    i += 1;
  }
  return out;
}

/** 扫描当前层级的 CSS 块（返回 { header, body } 列表），自动跳过声明语句与字符串。 */
function parseCssBlocks(text) {
  const blocks = [];
  let i = 0;
  const n = text.length;
  while (i < n) {
    while (i < n && /\s/.test(text[i])) i += 1;
    if (i >= n) break;
    const start = i;
    let brace = -1;
    while (i < n) {
      const ch = text[i];
      if (ch === '"' || ch === "'") {
        i += 1;
        while (i < n) {
          if (text[i] === "\\") i += 2;
          else if (text[i] === ch) {
            i += 1;
            break;
          } else i += 1;
        }
        continue;
      }
      if (ch === "{") {
        brace = i;
        break;
      }
      if (ch === ";") {
        i += 1;
        break;
      }
      i += 1;
    }
    if (brace === -1) continue;
    let depth = 1;
    i = brace + 1;
    while (i < n && depth > 0) {
      const ch = text[i];
      if (ch === '"' || ch === "'") {
        i += 1;
        while (i < n) {
          if (text[i] === "\\") i += 2;
          else if (text[i] === ch) {
            i += 1;
            break;
          } else i += 1;
        }
        continue;
      }
      if (ch === "{") depth += 1;
      else if (ch === "}") depth -= 1;
      i += 1;
    }
    blocks.push({
      header: text.slice(start, brace).trim(),
      body: text.slice(brace + 1, i - 1),
    });
  }
  return blocks;
}

/** 仅扫描 CSS 规则选择器头部（先剥离注释与 `:global(...)`，支持 `@media/@supports/@layer/@container` 与嵌套块）。 */
export function extractLocalCssClasses(rawCss) {
  const css = stripCssGlobalBlocks(stripCssComments(rawCss));
  const defined = new Set();
  const scan = (text) => {
    for (const { header, body } of parseCssBlocks(text)) {
      if (/^@(?:-webkit-)?keyframes\b|^@(?:font-face|property)\b/i.test(header)) continue;
      if (header.startsWith("@")) {
        if (/^@(?:media|supports|layer|container|scope|starting-style)\b/i.test(header)) {
          scan(body);
        }
        continue;
      }
      for (const m of header.matchAll(/\.([A-Za-z_][A-Za-z0-9_-]*)/g)) {
        defined.add(m[1]);
      }
      if (body.includes("{")) scan(body);
    }
  };
  scan(css);
  return defined;
}

/** 判断 `@media` 头部是否对所有逗号分支均正向约束了 `(hover: hover)`（拒绝 `not` 取反与 `or` 放宽）。 */
function isSafeHoverMediaHeader(header) {
  const queryList = header.replace(/^@media\b/i, "").trim();
  if (!queryList) return false;
  const branches = queryList
    .split(",")
    .map((b) => b.trim())
    .filter(Boolean);
  if (branches.length === 0) return false;
  return branches.every((branch) => {
    if (!/\(\s*hover\s*:\s*hover\s*\)/i.test(branch)) return false;
    if (/^\s*not\b/i.test(branch)) return false;
    if (/\bnot\s*\([^)]*\bhover\s*:\s*hover\b/i.test(branch)) return false;
    if (/\bor\b/i.test(branch)) return false;
    return true;
  });
}

/** 递归校验 CSS 中所有 `:hover` 与 `::-webkit-scrollbar` 均处于正向 `@media (hover: hover)` 块内。 */
export function checkCssTouchSafety(content, relPath, fail) {
  const cleaned = stripCssComments(content);
  const scan = (text, inSafeHoverMedia) => {
    for (const { header, body } of parseCssBlocks(text)) {
      if (/^@(?:-webkit-)?keyframes\b|^@(?:font-face|property)\b/i.test(header)) continue;
      if (/^@media\b/i.test(header)) {
        const nextSafe = inSafeHoverMedia || isSafeHoverMediaHeader(header);
        scan(body, nextSafe);
        continue;
      }
      if (header.startsWith("@")) {
        scan(body, inSafeHoverMedia);
        continue;
      }
      if (!inSafeHoverMedia) {
        if (/:hover\b/.test(header)) {
          fail(
            "css-touch-safe",
            `${relPath} 存在裸 :hover 规则「${header.slice(0, 60)}」，请放进 @media (hover: hover)`,
          );
        }
        if (/::-webkit-scrollbar/.test(header)) {
          fail("css-touch-safe", `${relPath} 存在全局 ::-webkit-scrollbar，请放进 @media (hover: hover)`);
        }
      }
      if (body.includes("{")) {
        scan(body, inSafeHoverMedia);
      }
    }
  };
  scan(cleaned, false);
}

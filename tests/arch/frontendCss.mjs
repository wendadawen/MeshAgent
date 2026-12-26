// 前端 CSS Modules、设计令牌、触屏安全 :hover 与滚动条守卫。

import fs from "node:fs";
import path from "node:path";

const CSS_SKIP_AT_RE = /^@(?:-webkit-)?keyframes\b|^@(?:font-face|property)\b/i;
const CSS_LOCAL_AT_RE = /^@(?:media|supports|layer|container|scope|starting-style)\b/i;

function stripCssComments(css) {
  return css.replace(/"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\/\*[\s\S]*?\*\//g, (m) =>
    m.startsWith("/*") ? m.replace(/[^\n]/g, "") || " " : m,
  );
}

function stripCssGlobalBlocks(css) {
  let out = "";
  for (let i = 0; i < css.length;) {
    if (!css.startsWith(":global(", i)) {
      out += css[i++];
      continue;
    }
    let depth = 1;
    for (i += 8; i < css.length && depth > 0; i += 1) {
      if (css[i] === "(") depth += 1;
      else if (css[i] === ")") depth -= 1;
    }
  }
  return out;
}

function skipCssQuoted(text, i) {
  const q = text[i++];
  while (i < text.length && text[i] !== q) i += text[i] === "\\" ? 2 : 1;
  return i + 1;
}

function parseCssBlocks(text) {
  const blocks = [];
  for (let i = 0, n = text.length; i < n;) {
    while (i < n && /\s/.test(text[i])) i += 1;
    if (i >= n) break;
    const start = i;
    let brace = -1;
    while (i < n) {
      if (text[i] === '"' || text[i] === "'") i = skipCssQuoted(text, i);
      else if (text[i] === "{") {
        brace = i;
        break;
      } else if (text[i++] === ";") break;
    }
    if (brace === -1) continue;
    let depth = 1;
    for (i = brace + 1; i < n && depth > 0;) {
      if (text[i] === '"' || text[i] === "'") i = skipCssQuoted(text, i);
      else {
        if (text[i] === "{") depth += 1;
        else if (text[i] === "}") depth -= 1;
        i += 1;
      }
    }
    blocks.push({ header: text.slice(start, brace).trim(), body: text.slice(brace + 1, i - 1) });
  }
  return blocks;
}

function isSafeHoverMedia(header) {
  const list = header
    .replace(/^@media\b/i, "")
    .trim()
    .split(",")
    .map((b) => b.trim())
    .filter(Boolean);
  return (
    list.length > 0 &&
    list.every(
      (b) => /\(\s*hover\s*:\s*hover\s*\)/i.test(b) && !/\bnot\b/i.test(b) && !/\bor\b/i.test(b),
    )
  );
}

function hasUnsafeHoverMedia(header) {
  return /\(\s*(?:any-)?hover\s*:\s*none\s*\)/i.test(header) || /\bnot\b/i.test(header);
}

function stripCssQuoted(text) {
  return text.replace(/"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'/g, '""');
}

function stripCommentsForValueCheck(css) {
  return css.replace(/"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\/\*[\s\S]*?\*\//g, (m) =>
    m.startsWith("/*") ? "" : m,
  );
}

function decodeCssEscapes(text) {
  return text.replace(/\\([0-9a-fA-F]{1,6})[ \t\r\n\f]?|\\(.)/g, (_, hex, ch) => {
    if (hex) {
      const code = Number.parseInt(hex, 16);
      return code > 0 && code <= 0x10ffff ? String.fromCodePoint(code) : "\uFFFD";
    }
    return ch;
  });
}

function extractBalancedCalls(text, funcRe) {
  const calls = [];
  let m;
  funcRe.lastIndex = 0;
  while ((m = funcRe.exec(text)) !== null) {
    const start = m.index + m[0].length;
    let depth = 1;
    let i = start;
    while (i < text.length && depth > 0) {
      if (text[i] === "(") depth += 1;
      else if (text[i] === ")") depth -= 1;
      i += 1;
    }
    if (depth === 0) calls.push(text.slice(start, i - 1));
  }
  return calls;
}

const CSS_SAFE_KEYWORDS = new Set([
  "auto",
  "normal",
  "none",
  "inherit",
  "initial",
  "unset",
  "revert",
  "revert-layer",
  "transparent",
  "currentcolor",
  "solid",
  "dashed",
  "dotted",
  "double",
  "bold",
  "italic",
  "block",
  "inline",
  "flex",
  "grid",
  "hidden",
  "visible",
  "scroll",
  "wrap",
  "nowrap",
  "center",
  "left",
  "right",
  "top",
  "bottom",
  "start",
  "end",
  "middle",
  "baseline",
  "contain",
  "cover",
  "serif",
  "sans-serif",
  "monospace",
]);

function hasHardcodedColorMix(valText) {
  for (const rawArgs of extractBalancedCalls(valText, /\bcolor-mix\s*\(/gi)) {
    let cleaned = rawArgs;
    while (/\bvar\s*\(/i.test(cleaned)) {
      const next = cleaned.replace(/\bvar\s*\([^()]*\)/gi, " ");
      if (next === cleaned) break;
      cleaned = next;
    }
    cleaned = cleaned
      .replace(
        /\bin\s+(?:srgb(?:-linear)?|display-p3|a98-rgb|prophoto-rgb|rec2020|lab|oklab|xyz(?:-d50|-d65)?|hsl|hwb|lch|oklch)(?:\s+(?:shorter|longer|increasing|decreasing)\s+hue)?/gi,
        " ",
      )
      .replace(/[+-]?\d*\.?\d+%?/g, " ")
      .replace(/[,/\s]+/g, " ")
      .trim();
    if (!cleaned) continue;
    if (/#[0-9a-fA-F]{3,8}\b|\b(?:rgba?|hsla?|oklch|oklab|hwb|lab|lch|color)\s*\(/i.test(cleaned)) {
      return true;
    }
    for (const word of cleaned.split(" ")) {
      if (/^[a-z]{3,}$/i.test(word) && !CSS_SAFE_KEYWORDS.has(word.toLowerCase())) {
        return true;
      }
    }
  }
  return false;
}

function isHardcodedColorFallback(fb) {
  const trimmed = fb.trim();
  if (!trimmed) return false;
  if (/^var\s*\(/i.test(trimmed)) return false;
  if (/#[0-9a-fA-F]{3,8}\b|\b(?:rgba?|hsla?|oklch|oklab|hwb|lab|lch|color)\s*\(/i.test(trimmed)) {
    return true;
  }
  if (/^[a-z]{3,}$/i.test(trimmed) && !CSS_SAFE_KEYWORDS.has(trimmed.toLowerCase())) {
    return true;
  }
  return false;
}

/** 单趟校验 CSS 令牌、触屏安全规则并提取本地类名与变量定义/引用。 */
export function inspectCssFile(content, relPath, fail) {
  const isAllowedGlobal =
    relPath === "clients/ui/src/styles/reset.css" || relPath === "clients/ui/src/styles/tokens.css";
  if (!isAllowedGlobal && !relPath.endsWith(".module.css")) {
    fail("css-module", `${relPath} 必须使用局部 .module.css`);
  }
  const clean = stripCssComments(content);
  const valueUnquoted = decodeCssEscapes(stripCssQuoted(stripCommentsForValueCheck(content)));
  if (
    relPath !== "clients/ui/src/styles/tokens.css" &&
    (/#[0-9a-fA-F]{3,8}\b/.test(valueUnquoted) ||
      /\b(?:rgba?|hsla?|oklch|oklab|hwb|lab|lch|color)\s*\(/i.test(valueUnquoted) ||
      hasHardcodedColorMix(valueUnquoted))
  ) {
    fail("css-token", `${relPath} 禁止硬编码色值，请使用 tokens.css 变量`);
  }
  if (/--fs-(?:xs|md)\b/.test(valueUnquoted)) {
    fail("css-token", `${relPath} 禁止使用已废弃字号别名 --fs-xs / --fs-md`);
  }
  if (!isAllowedGlobal) {
    const hasHardFontPx = [...valueUnquoted.matchAll(/(?:^|[;{\s])font(?:-size)?\s*:([^;}]*)/gi)].some(
      ([, val]) => /\b\d+(?:\.\d+)?px\b/i.test(val),
    );
    if (hasHardFontPx) {
      fail("css-token", `${relPath} 禁止硬编码 font-size px，请使用 var(--fs-*)`);
    }
    if (
      /(?:^|[;{\s])(?:gap|row-gap|column-gap|inset(?:-[a-z]+)*|(?:padding|margin)(?:-[a-z]+)*)\s*:[^;}]*var\(\s*--radius-/i.test(
        valueUnquoted,
      )
    ) {
      fail("css-token", `${relPath} 禁止将圆角变量 var(--radius-*) 用作间距/边距`);
    }
  }
  const declaredVars = new Set();
  for (const [, name] of valueUnquoted.matchAll(/(?:^|[;{\s])(--[A-Za-z0-9_-]+)\s*:/gm)) {
    declaredVars.add(name);
  }
  const bareVarRefs = new Set();
  let hasColorVarFallback = false;
  for (const rawArgs of extractBalancedCalls(valueUnquoted, /\bvar\s*\(/gi)) {
    const commaIdx = rawArgs.indexOf(",");
    const nameMatch = (commaIdx === -1 ? rawArgs : rawArgs.slice(0, commaIdx)).trim().match(/^(--[A-Za-z0-9_-]+)$/);
    if (!nameMatch) continue;
    const varName = nameMatch[1];
    if (commaIdx === -1) {
      bareVarRefs.add(varName);
      continue;
    }
    const fallback = rawArgs.slice(commaIdx + 1).trim();
    if (!fallback || /^var\s*\(/i.test(fallback)) {
      bareVarRefs.add(varName);
    } else if (isHardcodedColorFallback(fallback)) {
      bareVarRefs.add(varName);
      hasColorVarFallback = true;
    }
  }
  if (hasColorVarFallback && relPath !== "clients/ui/src/styles/tokens.css") {
    fail("css-token", `${relPath} 禁止在 var() 回退值中硬编码色值`);
  }
  const defined = new Set();
  const scan = (text, safe, collectClasses) => {
    for (const { header, body } of parseCssBlocks(text)) {
      if (CSS_SKIP_AT_RE.test(header)) continue;
      if (header.startsWith("@")) {
        const nextSafe = /^@media\b/i.test(header)
          ? hasUnsafeHoverMedia(header)
            ? false
            : safe || isSafeHoverMedia(header)
          : safe;
        scan(body, nextSafe, collectClasses && CSS_LOCAL_AT_RE.test(header));
        continue;
      }
      const cleanHeader = stripCssQuoted(header);
      if (!safe && /:hover\b/i.test(cleanHeader)) {
        fail("css-touch-safe", `${relPath} 存在裸 :hover 规则，请放进 @media (hover: hover)`);
      }
      if (!safe && /::-webkit-scrollbar/i.test(cleanHeader)) {
        fail(
          "css-touch-safe",
          `${relPath} 存在裸 ::-webkit-scrollbar，请放进 @media (hover: hover)`,
        );
      }
      if (collectClasses) {
        for (const [, cls] of stripCssGlobalBlocks(cleanHeader).matchAll(
          /\.([A-Za-z_][A-Za-z0-9_-]*)/g,
        )) {
          defined.add(cls);
        }
      }
      if (body.includes("{")) scan(body, safe, collectClasses);
    }
  };
  scan(clean, false, true);
  return { defined, declaredVars, bareVarRefs };
}

/** 扫描 `clients/ui/src/` 下全部 CSS，构建令牌与 CSS Modules 索引。 */
export function collectCssInventory(uiSrc, walkFiles, rel, fail) {
  const moduleCssFiles = [];
  const cssClasses = new Map();
  const definedCssVars = new Set();
  const cssVarRefs = new Map();
  for (const file of walkFiles(uiSrc, (f) => f.endsWith(".css"))) {
    const r = rel(file);
    const { defined, declaredVars, bareVarRefs } = inspectCssFile(
      fs.readFileSync(file, "utf8"),
      r,
      fail,
    );
    for (const v of declaredVars) definedCssVars.add(v);
    if (bareVarRefs.size > 0) cssVarRefs.set(r, bareVarRefs);
    if (r.endsWith(".module.css")) {
      moduleCssFiles.push(file);
      cssClasses.set(path.resolve(file), defined);
    }
  }
  const cssUsage = new Map(
    moduleCssFiles.map((f) => [
      path.resolve(f),
      { imported: false, keys: new Set(), dynamic: false },
    ]),
  );
  return { moduleCssFiles, cssClasses, cssUsage, definedCssVars, cssVarRefs };
}

/** 仅采集 `.style.setProperty("--...", ...)` 写入的动态 CSS 变量，避免误收任意 `--*` 字面量。 */
export function collectStyleSetPropertyVar(ts, unwrapExpr, node, definedCssVars) {
  if (
    !ts.isPropertyAccessExpression(node.expression) ||
    node.expression.name.text !== "setProperty" ||
    node.arguments.length === 0
  ) {
    return;
  }
  const recv = unwrapExpr(ts, node.expression.expression);
  const firstArg = unwrapExpr(ts, node.arguments[0]);
  if (
    recv &&
    ts.isPropertyAccessExpression(recv) &&
    recv.name.text === "style" &&
    firstArg &&
    (ts.isStringLiteral(firstArg) || ts.isNoSubstitutionTemplateLiteral(firstArg)) &&
    /^--[A-Za-z0-9_-]+$/.test(firstArg.text)
  ) {
    definedCssVars.add(firstArg.text);
  }
}

/** 绑定 TS/TSX 中导入的 `.module.css` 命名空间与具名导入，并校验目标文件存在。 */
export function bindCssModuleImport(file, r, spec, clause, bindings, ts, inv, cssIdents, fail) {
  const cleanSpec = spec.split(/[?#]/, 1)[0];
  const cssPath = path.resolve(path.dirname(file), cleanSpec);
  const defined = inv.cssClasses.get(cssPath);
  if (!defined) {
    fail("css-module-key", `${r} 引用的样式文件不存在: ${spec}`);
    return;
  }
  const ident =
    clause?.name?.text ?? (bindings && ts.isNamespaceImport(bindings) ? bindings.name.text : null);
  if (ident) cssIdents.set(ident, { cssPath, defined });
  if (bindings && ts.isNamedImports(bindings)) {
    for (const el of bindings.elements) {
      if (el.isTypeOnly) continue;
      const key = (el.propertyName ?? el.name).text;
      if (key === "default") cssIdents.set(el.name.text, { cssPath, defined });
      else recordCssKey(inv.cssUsage, { cssPath, defined }, key, key, r, fail);
    }
  }
  const usage = inv.cssUsage.get(cssPath);
  if (usage) usage.imported = true;
}

/** 记录 CSS Modules 类名使用并拦截未定义类名引用。 */
export function recordCssKey(cssUsage, info, key, label, relPath, fail) {
  cssUsage.get(info.cssPath)?.keys.add(key);
  if (!info.defined.has(key)) fail("css-module-key", `${relPath} 引用了未定义的样式类 ${label}`);
}

/** 核对 CSS 变量定义完备性、孤立样式文件与未使用的局部类名。 */
export function finalizeCssChecks(inv, rel, fail) {
  for (const [r, refs] of inv.cssVarRefs) {
    const missing = [...refs].filter((v) => !inv.definedCssVars.has(v));
    if (missing.length > 0) {
      fail("css-token-defined", `${r} 引用了未定义的 CSS 变量: ${missing.join(", ")}`);
    }
  }
  for (const cssFile of inv.moduleCssFiles) {
    const abs = path.resolve(cssFile);
    const r = rel(cssFile);
    const usage = inv.cssUsage.get(abs);
    if (!usage?.imported) fail("css-unused-file", `${r} 未被任何组件导入，请清理死样式文件`);
    else if (!usage.dynamic) {
      const unused = [...(inv.cssClasses.get(abs) ?? [])].filter((c) => !usage.keys.has(c));
      if (unused.length > 0) {
        fail(
          "css-unused-class",
          `${r} 存在未使用的样式类: ${unused.map((c) => `.${c}`).join(", ")}`,
        );
      }
    }
  }
}

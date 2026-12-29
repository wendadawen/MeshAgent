// 跨端安全契约架构守卫：HTML 预览 CSP/响应头/桥接脚本对拍与命令收集，并统一导出 IPC 白名单守卫。

import fs from "node:fs";
import path from "node:path";
import { getAccessPropName, unwrapExpr } from "./frontendHelpers.mjs";
import {
  checkDesktopIpcAllowlist,
  DESKTOP_HOST_PRIVATE_CMDS,
  extractAllowedCoreRpcMethods,
} from "./ipcContract.mjs";
import { joinStringLiterals, stripJsComments } from "./jsScanner.mjs";
import { maskRustNonCode, skipBalanced, stripRustComments } from "./rust.mjs";

export {
  checkDesktopIpcAllowlist,
  DESKTOP_HOST_PRIVATE_CMDS,
  extractAllowedCoreRpcMethods,
  stripJsComments,
};

const RELEASE_FRAME_ANCESTORS = new Set([
  "meshagent://app",
  "tauri://localhost",
  "http://tauri.localhost",
  "https://tauri.localhost",
]);
const DEBUG_FRAME_ANCESTORS = new Set([
  ...RELEASE_FRAME_ANCESTORS,
  "http://localhost:1420",
  "http://127.0.0.1:1420",
]);
const ALLOWED_SCRIPT_SRC_TOKENS = new Set(["'unsafe-inline'", "'none'"]);
const REQUIRED_CSP_DIRECTIVES = {
  "default-src": ["'none'"],
  "script-src": ["'unsafe-inline'"],
  "style-src": ["'unsafe-inline'", "blob:", "data:"],
  "img-src": ["data:", "blob:"],
  "font-src": ["data:", "blob:"],
  "media-src": ["data:", "blob:"],
  "connect-src": ["data:", "blob:"],
  "worker-src": ["blob:"],
  "child-src": ["'none'"],
  "form-action": ["'none'"],
  "base-uri": ["'none'"],
  "object-src": ["'none'"],
};
const FORBIDDEN_CSP_TOKEN_RE =
  /(?:'unsafe-eval'|'wasm-unsafe-eval'|'unsafe-hashes'|\*|https?:|wss?:|ftp:|file:|meshagent:|meshpreview:)/i;
const FORBIDDEN_BRIDGE_RE =
  /'unsafe-eval'|'wasm-unsafe-eval'|'unsafe-hashes'|\beval\s*\(|\bnew\s+Function\b/i;

const BRIDGE_SCRIPT_OPEN_RE = /<script\b([^>]*)>/gi;
const BRIDGE_SCRIPT_CLOSE_RE = /<\/script\s*>/gi;
const BRIDGE_SECURITY_MARKERS = [
  ["mesh-preview-init-port", "缺少 MessageChannel 初始化握手"],
  ["e.source!==p", "缺少消息来源 e.source!==p 校验"],
  ["!port&&e.ports&&e.ports[0]", "缺少端口一次性绑定守卫"],
  ["stopImmediatePropagation", "缺少握手消息 stopImmediatePropagation 隔离"],
  [
    "if(port)return;",
    "缺少端口建立后拦截后续 window 消息的 if(port)return; 守卫",
  ],
  [
    "function syncContrast(t){var d=document.documentElement,b=document.body;if(!d)return;",
    "缺少 syncContrast 的 if(!d)return; 空节点守卫",
  ],
  [
    'function applyTheme(t){if(t!=="dark"&&t!=="light")return;curTheme=t;var d=document.documentElement;if(!d)return;',
    "缺少 applyTheme 的 if(!d)return; 空节点守卫",
  ],
  ['m.type!=="mesh-preview-local-link"', "缺少本地链接禁走 * 广播守卫"],
  ["BAD_LOCAL.test(raw)", "缺少 BAD_LOCAL 本地危险协议拦截"],
  [
    "var BAD_LOCAL=/^(?:[a-z][a-z0-9+.-]*:|[/\\\\~])/i;",
    "BAD_LOCAL 危险协议正则被削弱或篡改",
  ],
  ["HAS_HIDDEN.test(rawAttr)", "缺少 BiDi/零宽/控制符隐藏字符拦截"],
  ["isSameOriginAnchor(rawAttr)", "缺少同源锚点校验"],
  ["e.isTrusted&&EXT.test(raw)", "缺少外链 e.isTrusted 校验"],
  ["e.isTrusted&&!BAD_LOCAL.test(raw)", "缺少本地链接 e.isTrusted 校验"],
  ["mesh-preview-blocked-link", "缺少被拦截链接告警上报"],
  [
    'Object.defineProperty(window,"open",{value:openGuard,writable:false,configurable:false})',
    "缺少 window.open 不可篡改锁定",
  ],
];

function parseCspDirectives(csp) {
  const directives = new Map();
  const order = [];
  const duplicates = [];
  const invalid = [];
  if (/[\r\n\x00-\x1f\x7f]/.test(csp)) invalid.push("含控制字符或换行");
  if (/[^\S ]/.test(csp)) invalid.push("含非 0x20 空白字符");
  const rawParts = csp.split(";");
  if (rawParts.length > 0 && rawParts[0].trim() === "")
    invalid.push("存在前导分号");
  if (rawParts.slice(0, -1).some((p) => p.trim() === ""))
    invalid.push("存在连续或悬空分号 ;;");
  for (const rawPart of rawParts) {
    const part = rawPart.trim();
    if (!part) continue;
    const [rawName, ...vals] = part.split(/ +/);
    const name = rawName.toLowerCase();
    if (!/^[a-z0-9-]+$/.test(name)) invalid.push(part);
    else if (directives.has(name)) duplicates.push(name);
    else {
      directives.set(name, vals);
      order.push(name);
    }
  }
  return { directives, order, duplicates, invalid };
}

const normalizeWithoutFrameAncestors = (parsed) =>
  parsed.order
    .filter((n) => n !== "frame-ancestors")
    .map((n) => [n, ...parsed.directives.get(n)].join(" "))
    .join("; ");

function validateFrameAncestors(label, parsed, allowlist, fail) {
  const tokens = parsed.directives.get("frame-ancestors");
  const err = (msg) =>
    fail("html-preview-csp-sync", `HTML 预览 CSP (${label}) ${msg}`);
  if (!allowlist) return tokens && err("<meta> 禁止声明 frame-ancestors");
  if (!tokens || tokens.length === 0)
    return err("缺少非空 frame-ancestors 白名单");
  const seen = new Set();
  for (const tok of tokens) {
    if (!allowlist.has(tok))
      err(`frame-ancestors 包含未授权源或危险指令: ${tok}`);
    if (seen.has(tok)) err(`frame-ancestors 存在重复源: ${tok}`);
    seen.add(tok);
  }
  for (const req of allowlist) {
    if (!seen.has(req)) err(`frame-ancestors 缺少必需宿主源: ${req}`);
  }
}

function validatePreviewCspDirectives(label, parsed, fail) {
  const err = (msg) =>
    fail("html-preview-csp-sync", `HTML 预览 CSP (${label}) ${msg}`);
  const scriptSrc = parsed.directives.get("script-src");
  if (!scriptSrc || scriptSrc.length === 0) err("缺少 script-src 指令");
  else {
    for (const tok of scriptSrc) {
      const lower = tok.toLowerCase();
      if (
        lower === "blob:" ||
        lower === "data:" ||
        !ALLOWED_SCRIPT_SRC_TOKENS.has(lower)
      ) {
        err(`script-src 禁止放行 ${tok}`);
      }
    }
  }
  const sortNorm = (xs) =>
    xs
      .map((t) => t.toLowerCase())
      .sort()
      .join(" ");
  for (const [name, expected] of Object.entries(REQUIRED_CSP_DIRECTIVES)) {
    const actual = parsed.directives.get(name);
    if (!actual) err(`缺少必需指令 ${name} ${expected.join(" ")}`);
    else if (sortNorm(actual) !== sortNorm(expected)) {
      err(
        `${name} 必须严格为 ${expected.join(" ")}，实际: ${actual.join(" ")}`,
      );
    }
  }
  for (const name of parsed.order) {
    if (name === "frame-ancestors") continue;
    if (!Object.prototype.hasOwnProperty.call(REQUIRED_CSP_DIRECTIVES, name)) {
      err(`禁止包含未知或多余指令: ${name}`);
    }
    for (const tok of parsed.directives.get(name)) {
      if (FORBIDDEN_CSP_TOKEN_RE.test(tok))
        err(`${name} 禁止包含危险协议或通配符: ${tok}`);
    }
  }
}

function extractBridgeBlock(src, startRe, endRe) {
  const m = startRe.exec(src);
  if (!m) return null;
  const endMatch = endRe.exec(src.slice(m.index + m[0].length));
  return endMatch
    ? src.slice(
        m.index,
        m.index + m[0].length + endMatch.index + endMatch[0].length,
      )
    : null;
}

function extractScriptBodies(htmlFragment) {
  const scripts = [];
  BRIDGE_SCRIPT_OPEN_RE.lastIndex = 0;
  for (let m; (m = BRIDGE_SCRIPT_OPEN_RE.exec(htmlFragment));) {
    const bodyStart = m.index + m[0].length;
    BRIDGE_SCRIPT_CLOSE_RE.lastIndex = bodyStart;
    const close = BRIDGE_SCRIPT_CLOSE_RE.exec(htmlFragment);
    if (!close) return null;
    scripts.push({
      attrs: m[1],
      body: htmlFragment.slice(bodyStart, close.index),
    });
    BRIDGE_SCRIPT_OPEN_RE.lastIndex = close.index + close[0].length;
  }
  return scripts;
}

function markerMatchesRealCode(bridge, marker, strRanges) {
  if (/^mesh-preview-[a-z-]+$/.test(marker)) {
    return strRanges.some((r) => r.text === marker);
  }
  let from = 0;
  for (;;) {
    const idx = bridge.indexOf(marker, from);
    if (idx < 0) return false;
    if (!strRanges.some((r) => idx >= r.start && idx < r.end)) return true;
    from = idx + 1;
  }
}

function checkBuildHttpPreviewResponse(rsSrc, fail) {
  const err = (msg) => fail("html-preview-csp-sync", msg);
  const masked = maskRustNonCode(rsSrc, true);
  if (/\buse\s+[^;]*\bHTML_PREVIEW_CSP\b/.test(masked)) {
    err("html_preview.rs 禁止 use 导入外部 HTML_PREVIEW_CSP 覆盖单一真源");
  }
  const m = /\bpub\s+fn\s+build_http_preview_response\s*\(/.exec(masked);
  if (!m) return err("html_preview.rs 缺少 build_http_preview_response");
  const openBrace = masked.indexOf("{", m.index + m[0].length);
  if (openBrace < 0) return err("无法解析 build_http_preview_response 函数体");
  const bodyMasked = masked.slice(
    openBrace,
    skipBalanced(masked, openBrace, "{", "}"),
  );
  if (
    /\b(?:const|let|static)\s+HTML_PREVIEW_CSP\b|\bas\s+HTML_PREVIEW_CSP\b/.test(
      bodyMasked,
    )
  ) {
    err("build_http_preview_response 禁止局部遮蔽 HTML_PREVIEW_CSP");
  }
  if (/\.\s*csp\s*=|\*\s*csp\s*=/.test(bodyMasked)) {
    err("build_http_preview_response 禁止构造后改写 .csp 或 *csp 字段");
  }
  const hits = [...bodyMasked.matchAll(/\bHtmlPreviewResponse\s*\{/g)];
  if (hits.length === 0)
    return err("build_http_preview_response 未构造 HtmlPreviewResponse");
  for (const hit of hits) {
    const start = bodyMasked.indexOf("{", hit.index);
    const lit = bodyMasked.slice(
      start + 1,
      skipBalanced(bodyMasked, start, "{", "}") - 1,
    );
    const cspMatches = [...lit.matchAll(/\bcsp\s*:/g)];
    if (/\.\./.test(lit)) {
      err("build_http_preview_response 禁止使用结构体展开绕过 csp 响应头");
    } else if (
      cspMatches.length !== 1 ||
      !/\bcsp\s*:\s*Some\s*\(\s*HTML_PREVIEW_CSP\s*\)\s*(?:,|$)/.test(lit)
    ) {
      err(
        "build_http_preview_response 存在未携带 csp: Some(HTML_PREVIEW_CSP) 的响应分支",
      );
    }
  }
}

function checkSkipBogusComments(root, ts, rsClean, tsClean, fail) {
  const err = (msg) => fail("html-preview-csp-sync", msg);
  const rsSkipRaw =
    extractBridgeBlock(rsClean, /fn\s+skip_ws_and_comments\s*\(/, /\r?\n\}/) ??
    "";
  const rsSkipCode = maskRustNonCode(rsSkipRaw, false);
  const rsSkipNoStr = maskRustNonCode(rsSkipRaw, true);
  if (
    !/\bif\s+bytes\[pos\.\.\]\.starts_with\s*\(\s*b"<!"\s*\)\s*&&\s*match_doctype\s*\(\s*bytes\s*,\s*pos\s*\)\.is_none\s*\(\s*\)/.test(
      rsSkipCode,
    ) ||
    !/\bif\s+bytes\[pos\.\.\]\.starts_with\s*\(\s*b\s+\)\s*&&\s*match_doctype\s*\(\s*bytes\s*,\s*pos\s*\)\.is_none\s*\(\s*\)/.test(
      rsSkipNoStr,
    )
  ) {
    err("html_preview.rs skip_ws_and_comments 缺少 <!...> bogus comment 跳过");
  }
  const tokPath = path.join(
    root,
    "clients/ui/src/views/workspace/htmlPreviewTokenizer.ts",
  );
  const tokClean = fs.existsSync(tokPath)
    ? stripJsComments(ts, fs.readFileSync(tokPath, "utf8"))
    : "";
  const tsSkip =
    extractBridgeBlock(
      tsClean,
      /function\s+skipWsAndComments\s*\(/,
      /\r?\n\}/,
    ) ??
    extractBridgeBlock(
      tokClean,
      /function\s+skipWsAndComments\s*\(/,
      /\r?\n\}/,
    ) ??
    "";
  const tsSkipRanges = [];
  const tsSkipClean = stripJsComments(ts, tsSkip, tsSkipRanges);
  const tsGuardRe =
    /\bif\s*\(\s*html\.startsWith\s*\(\s*"<!"\s*,\s*pos\s*\)\s*&&\s*matchDoctype\s*\(\s*html\s*,\s*pos\s*\)\s*===\s*null\s*\)/;
  const tsMatch = tsGuardRe.exec(tsSkipClean);
  if (
    !tsMatch ||
    tsSkipRanges.some((r) => tsMatch.index >= r.start && tsMatch.index < r.end)
  ) {
    err(
      "usePreviewAssets.ts / htmlPreviewTokenizer.ts skipWsAndComments 缺少 <!...> bogus comment 跳过",
    );
  }
  const tsSf = ts.createSourceFile(
    "usePreviewAssets.ts",
    tsClean,
    ts.ScriptTarget.Latest,
    true,
    ts.ScriptKind.TS,
  );
  const importsSkipBody = tsSf.statements.some(
    (s) =>
      ts.isImportDeclaration(s) &&
      ts.isStringLiteralLike(s.moduleSpecifier) &&
      s.moduleSpecifier.text === "./htmlPreviewTokenizer" &&
      s.importClause?.namedBindings &&
      ts.isNamedImports(s.importClause.namedBindings) &&
      s.importClause.namedBindings.elements.some(
        (el) =>
          !el.isTypeOnly &&
          (el.propertyName ?? el.name).text === "skipCommentBody",
      ),
  );
  if (
    !importsSkipBody ||
    !/\bexport\s+function\s+skipCommentBody\s*\(/.test(tokClean)
  ) {
    err(
      "usePreviewAssets.ts 必须从 htmlPreviewTokenizer.ts 导入并实现 skipCommentBody",
    );
  }
}

function checkPreviewBridgeParity(root, ts, rsClean, tsClean, fail) {
  const err = (msg) => fail("html-preview-csp-sync", msg);
  const rsRaw = extractBridgeBlock(
    rsClean,
    /const\s+HTML_PREVIEW_BRIDGE_SCRIPT\s*:\s*&str\s*=\s*concat!\s*\(/,
    /\r?\n[ \t]*\);/,
  );
  const tsRaw = extractBridgeBlock(
    tsClean,
    /const\s+HTML_PREVIEW_BRIDGE_SCRIPT\s*=\s*\[/,
    /\r?\n[ \t]*\]\.join\(["']["']\);/,
  );
  if (!rsRaw || !tsRaw)
    return err("无法解析 HTML_PREVIEW_BRIDGE_SCRIPT（Rust/TS）");
  for (const [label, html] of [
    ["html_preview.rs", joinStringLiterals(rsRaw, true)],
    ["usePreviewAssets.ts", joinStringLiterals(tsRaw, false)],
  ]) {
    const scripts = extractScriptBodies(html);
    if (!scripts || scripts.length === 0) {
      err(`${label} 预览桥接脚本缺少闭合 <script> 块`);
      continue;
    }
    const bridgeScripts = scripts.filter((s) =>
      /\bdata-mesh-preview-bridge\b/.test(s.attrs),
    );
    if (bridgeScripts.length !== 1) {
      err(`${label} 必须包含唯一 data-mesh-preview-bridge 脚本块`);
      continue;
    }
    for (const s of scripts) {
      if (FORBIDDEN_BRIDGE_RE.test(stripJsComments(ts, s.body))) {
        err(
          `${label} 预览桥接脚本禁止包含 unsafe-eval / unsafe-hashes / eval / Function`,
        );
      }
    }
    const strRanges = [];
    const bridge = stripJsComments(ts, bridgeScripts[0].body, strRanges);
    for (const [marker, reason] of BRIDGE_SECURITY_MARKERS) {
      if (!markerMatchesRealCode(bridge, marker, strRanges))
        err(`${label} 预览桥接脚本${reason}`);
    }
  }
  checkSkipBogusComments(root, ts, rsClean, tsClean, fail);
}

/** 校验 HTML 预览 Blob 降级 `<meta>` CSP、frame-ancestors 集合相等、响应头与桥接脚本安全特征。 */
export function checkHtmlPreviewCsp(root, fail, ts) {
  const err = (msg) => fail("html-preview-csp-sync", msg);
  const rsPath = path.join(root, "crates/connector/src/html_preview.rs");
  const tsPath = path.join(
    root,
    "clients/ui/src/views/workspace/usePreviewAssets.ts",
  );
  const [rsExists, tsExists] = [fs.existsSync(rsPath), fs.existsSync(tsPath)];
  if (!rsExists) err("缺少 crates/connector/src/html_preview.rs");
  if (!tsExists) err("缺少 clients/ui/src/views/workspace/usePreviewAssets.ts");
  if (!rsExists || !tsExists) return;
  const rsSrc = fs.readFileSync(rsPath, "utf8");
  const rsClean = stripRustComments(rsSrc);
  const tsClean = stripJsComments(ts, fs.readFileSync(tsPath, "utf8"));
  const relM = [
    ...rsClean.matchAll(
      /#\[cfg\(not\(debug_assertions\)\)\]\s*const\s+HTML_PREVIEW_CSP\s*:\s*&str\s*=\s*"([^"]+)";/g,
    ),
  ];
  const dbgM = [
    ...rsClean.matchAll(
      /#\[cfg\(debug_assertions\)\]\s*const\s+HTML_PREVIEW_CSP\s*:\s*&str\s*=\s*"([^"]+)";/g,
    ),
  ];
  const metaM = [
    ...tsClean.matchAll(
      /http-equiv=(?:\\"|")Content-Security-Policy(?:\\"|")\s+content=(?:\\"|")([^"\\]+)(?:\\"|")/g,
    ),
  ];
  if (relM.length !== 1 || dbgM.length !== 1 || metaM.length !== 1) {
    return err("无法唯一解析 HTML 预览 CSP 定义（Rust/TS）");
  }
  const entries = [
    ["release", parseCspDirectives(relM[0][1]), RELEASE_FRAME_ANCESTORS],
    ["debug", parseCspDirectives(dbgM[0][1]), DEBUG_FRAME_ANCESTORS],
    ["blob-meta", parseCspDirectives(metaM[0][1]), null],
  ];
  for (const [label, parsed, allowlist] of entries) {
    if (parsed.invalid.length > 0) {
      err(
        `HTML 预览 CSP (${label}) 存在非法指令: ${parsed.invalid.join(", ")}`,
      );
    }
    if (parsed.duplicates.length > 0) {
      err(
        `HTML 预览 CSP (${label}) 存在重复指令: ${parsed.duplicates.join(", ")}`,
      );
    }
    validateFrameAncestors(label, parsed, allowlist, fail);
    validatePreviewCspDirectives(label, parsed, fail);
  }
  const [normRel, normDbg, normMeta] = entries.map(([, p]) =>
    normalizeWithoutFrameAncestors(p),
  );
  if (normMeta !== normRel || normDbg !== normRel) {
    err(
      `HTML 预览 Blob/Debug CSP 与 Rust Release 单一真源漂移：\n    Rust: ${normRel}\n    Debug: ${normDbg}\n    Meta: ${normMeta}`,
    );
  }
  checkBuildHttpPreviewResponse(rsSrc, fail);
  checkPreviewBridgeParity(root, ts, rsClean, tsClean, fail);
}

export function collectInvokedMeshCommands(
  root,
  ts,
  parseTs,
  fileRel,
  calleeNames,
  propNames = new Set(),
) {
  const sf = parseTs(
    ts,
    path.basename(fileRel),
    fs.readFileSync(path.join(root, fileRel), "utf8"),
  );
  const out = new Set();
  const visit = (node) => {
    let first = null;
    if (ts.isCallExpression(node)) {
      const callee = unwrapExpr(ts, node.expression);
      if (callee && ts.isIdentifier(callee) && calleeNames.has(callee.text)) {
        first = node.arguments[0];
      } else if (
        callee &&
        (ts.isPropertyAccessExpression(callee) ||
          ts.isElementAccessExpression(callee)) &&
        propNames.has(getAccessPropName(ts, callee))
      ) {
        first = node.arguments[0];
      }
    }
    const lit = first ? unwrapExpr(ts, first) : null;
    if (
      lit &&
      (ts.isStringLiteral(lit) || ts.isNoSubstitutionTemplateLiteral(lit)) &&
      /^mesh_[a-z0-9_]+$/.test(lit.text)
    ) {
      out.add(lit.text);
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return out;
}

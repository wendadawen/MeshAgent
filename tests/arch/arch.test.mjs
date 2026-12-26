// 架构守卫确定性单元测试：覆盖 Rust 词法/cfg(test)/跨层扫描、test-no-sleep 与 TSX AST 纪律检查。

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { countFileLines, extractTauriRegisteredCommands, FORBIDDEN_SQLX_RE, hasRustLintBypass, SEMVER_RE } from "./check.mjs";
import {
  checkTsDiscipline,
  getAccessPropName,
  hasStylePropInObject,
  isNamedOrGlobal,
  isNativeGlobalNode,
  loadTypeScript,
  parseTs,
} from "./frontend.mjs";
import { inspectCssFile } from "./frontendCss.mjs";
import {
  extractRustEnumVariants,
  findCrossLayerImports,
  findCrossLayerPathAttrs,
  findInlineTestRanges,
  findTestSleepLines,
  hasForbiddenSqlx,
  maskRustNonCode,
  stripInlineTests,
} from "./rust.mjs";

const ROOT = process.cwd();
const ts = loadTypeScript(ROOT);

function braceBalance(code) {
  let bal = 0;
  let minBal = 0;
  for (const ch of code) {
    if (ch === "{") bal += 1;
    else if (ch === "}") {
      bal -= 1;
      if (bal < minBal) minBal = bal;
    }
  }
  return { bal, minBal };
}

function hasNativeGlobalHit(relPath, content) {
  const sf = parseTs(ts, relPath, content);
  let hit = false;
  const visit = (node) => {
    if (hit) return;
    if (isNativeGlobalNode(ts, node)) {
      hit = true;
      return;
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return hit;
}

function runTsDiscipline(relPath, content) {
  const sf = parseTs(ts, relPath, content);
  const rules = [];
  checkTsDiscipline(ts, sf, content, relPath, (rule) => rules.push(rule));
  return rules;
}

test("maskRustNonCode 正确处理转义字符字面量且不吞噬后续代码", () => {
  const cases = [
    "if ch == '\\\\' { keep(); }",
    "if byte == b'\\\\' { keep(); }",
    "if ch == '\\'' { keep(); }",
    "let x = '\\\\' + b'\"'; fn keep() { let ok = 1; }",
    "if ch == '\\x7f' || ch == '\\u{1F600}' { keep(); }",
    "fn after_unclosed() { let _ = '\\",
  ];
  for (const src of cases.slice(0, 5)) {
    const masked = maskRustNonCode(src, true);
    assert.deepEqual(braceBalance(masked), { bal: 0, minBal: 0 }, src);
    assert.match(masked, /\bkeep\b/, src);
  }
  const unclosedMasked = maskRustNonCode(cases[5], true);
  assert.match(unclosedMasked, /\bafter_unclosed\b/);
});

test("maskRustNonCode 对实仓高危字符字面量文件保持大括号精准归零", () => {
  const files = [
    "crates/providers/src/redact.rs",
    "crates/server/src/workspace/external_files.rs",
    "crates/server/src/workspace/web_dialog.rs",
    "crates/server/src/workspace/git_diff_filter.rs",
    "crates/server/src/workspace/files.rs",
  ];
  for (const relPath of files) {
    const src = fs.readFileSync(path.join(ROOT, relPath), "utf8");
    const masked = maskRustNonCode(src, true);
    assert.deepEqual(braceBalance(masked), { bal: 0, minBal: 0 }, relPath);
  }
  const redactMasked = maskRustNonCode(
    fs.readFileSync(path.join(ROOT, "crates/providers/src/redact.rs"), "utf8"),
    true,
  );
  assert.match(redactMasked, /\bfn\s+match_auth_bearer_token\b/);
});

test("findCrossLayerImports 兼容 mod r#inner 原始标识符内联模块深度与路径段", () => {
  const forbid = new Set(["gateway", "team"]);
  const srcNested = `
    mod r#inner {
      use super::super::gateway::Server;
    }
  `;
  assert.deepEqual([...findCrossLayerImports(srcNested, 1, forbid)], ["gateway"]);

  const srcRawSeg = "use crate::r#team::Runner;";
  assert.deepEqual([...findCrossLayerImports(srcRawSeg, 1, forbid)], ["team"]);

  const srcSibling = `
    mod r#inner {
      use super::helper;
    }
  `;
  assert.deepEqual([...findCrossLayerImports(srcSibling, 1, forbid)], []);
});

test("findInlineTestRanges 兼容 pub(...) use、const/static 结构体初始化与 #![cfg(test)]", () => {
  const srcConst = [
    "#[cfg(test)]",
    "const X: S = S { a: 1 } + S { b: 2 };",
    "#[cfg(test)]",
    "pub(crate) use crate::gateway::{A, B};",
    "#[cfg(test)]",
    "pub(super) static Y: S = S { a: 3 };",
    "#[cfg(test)]",
    "const fn helper() -> S { S { a: 4 } }",
    "fn prod_keep() {}",
  ].join("\n");
  const stripped = stripInlineTests(srcConst);
  assert.doesNotMatch(stripped, /\bX\b|\bY\b|\bgateway\b|\bhelper\b/);
  assert.match(stripped, /\bfn prod_keep\b/);
  assert.deepEqual(braceBalance(maskRustNonCode(stripped, true)), { bal: 0, minBal: 0 });

  const fileInnerTest = [
    "#![allow(clippy::unwrap_used)]",
    "#![cfg(test)]",
    "fn test_only() { Some(1).unwrap(); }",
  ].join("\n");
  assert.deepEqual(findInlineTestRanges(fileInnerTest), [[0, fileInnerTest.length]]);
  assert.equal(stripInlineTests(fileInnerTest).trim(), "");

  const modInnerTest = [
    "mod inner {",
    "    #![cfg(test)]",
    "    fn test_only() { Some(1).unwrap(); }",
    "}",
    "fn prod_after() {}",
  ].join("\n");
  const modStripped = stripInlineTests(modInnerTest);
  assert.doesNotMatch(modStripped, /\btest_only\b|\bunwrap\b/);
  assert.match(modStripped, /\bfn prod_after\b/);
  assert.deepEqual(braceBalance(maskRustNonCode(modStripped, true)), { bal: 0, minBal: 0 });

  const notTest = "#![cfg(not(test))]\nfn prod_only() {}";
  assert.deepEqual(findInlineTestRanges(notTest), []);

  // 宏内非标识符与路径谓词不能触发死循环，且 all(foo::bar, test) 仍正确判为仅测试生效
  const macroCfg = "macro_rules! m { ($($p:meta)*) => { #[cfg(all($($p)*))] fn gen() {} }; }";
  assert.deepEqual(findInlineTestRanges(macroCfg), []);
  const pathPredCfg = "#[cfg(all(foo::bar, test))]\nfn test_only() {}\nfn prod_keep() {}";
  const pathStripped = stripInlineTests(pathPredCfg);
  assert.doesNotMatch(pathStripped, /\btest_only\b/);
  assert.match(pathStripped, /\bprod_keep\b/);
});

test("findInlineTestRanges 回溯同项前置外部属性且不误吞内部属性或前一项", () => {
  const withAllow = [
    "#![allow(dead_code)]",
    "#[allow(clippy::unwrap_used)]",
    "// 夹杂行注释",
    "/* 夹杂块注释 */",
    "#[cfg(test)]",
    "fn helper() { Some(1).unwrap(); }",
    "#[allow(unused_variables)]",
    "fn prod_keep() {}",
  ].join("\n");
  const stripped = stripInlineTests(withAllow);
  assert.match(stripped, /#!\[allow\(dead_code\)\]/);
  assert.doesNotMatch(stripped, /clippy::unwrap_used|\bhelper\b/);
  assert.match(stripped, /#\[allow\(unused_variables\)\][\s\S]*fn prod_keep/);

  const enumWithPreAttr = `
    pub enum DemoEvent {
        #[serde(rename = "wrong")]
        #[cfg(test)]
        TestOnly,
        RealOne,
    }
  `;
  assert.deepEqual([...extractRustEnumVariants(enumWithPreAttr, "DemoEvent")], ["real_one"]);
});

test("FORBIDDEN_SQLX_RE 拦截绝对路径 use ::sqlx 绕过且不误报普通标识", () => {
  assert.equal(FORBIDDEN_SQLX_RE.test("use ::sqlx as db;"), true);
  assert.equal(FORBIDDEN_SQLX_RE.test("use :: sqlx as db;"), true);
  assert.equal(FORBIDDEN_SQLX_RE.test("use sqlx as db;"), true);
  assert.equal(FORBIDDEN_SQLX_RE.test('::sqlx::query("SELECT 1");'), true);
  assert.equal(FORBIDDEN_SQLX_RE.test("extern crate sqlx;"), true);
  assert.equal(FORBIDDEN_SQLX_RE.test("use crate::storage::sqlx_helper;"), false);
});

test("findTestSleepLines 遮罩字符串字面量防止误报同时拦截 sleep 与 sleep_until", () => {
  const slice = [
    'let script = "import time; time.sleep(1); sleep_until(t)";',
    'let raw = r#"sh -c "sleep(1)""#;',
    "// tokio::time::sleep_until(deadline);",
    "tokio::time::sleep(Duration::from_millis(1)).await; // allow-sleep: 显式豁免",
    "std::thread::sleep(Duration::from_millis(5));",
    "tokio::time::sleep_until(Instant::now()).await;",
  ].join("\n");
  assert.deepEqual(findTestSleepLines(slice, 10), [15, 16]);
});

test("countFileLines 剥离单个末尾换行符避免 600 行文件 off-by-one 误报", () => {
  assert.equal(countFileLines(""), 0);
  assert.equal(countFileLines("a"), 1);
  assert.equal(countFileLines("a\n"), 1);
  assert.equal(countFileLines("a\r\n"), 1);
  assert.equal(countFileLines("line\n".repeat(600)), 600);
  assert.equal(countFileLines("line\r\n".repeat(600)), 600);
  assert.equal(countFileLines("line\n".repeat(601)), 601);
  assert.equal(countFileLines("a\nb\n\n"), 3);
});

test("inspectCssFile 剥离选择器引号、忽略伪类大小写并阻断嵌套 not(...) 绕过", () => {
  const fails = [];
  const css = [
    '.link[href$=".pdf"],',
    '.anchor[href="#dead"],',
    ".card[data-ext='.png'][data-tip=\"a:hover\"] {",
    "  color: var(--fg);",
    "}",
  ].join("\n");
  const { defined } = inspectCssFile(css, "clients/ui/src/views/Demo.module.css", (rule) =>
    fails.push(rule),
  );
  assert.deepEqual(fails, []);
  assert.deepEqual([...defined].sort(), ["anchor", "card", "link"]);

  const upperHoverFails = [];
  inspectCssFile(".btn:HOVER { opacity: 0.8; }", "clients/ui/src/views/Demo.module.css", (rule) =>
    upperHoverFails.push(rule),
  );
  assert.deepEqual(upperHoverFails, ["css-touch-safe"]);

  const upperScrollbarFails = [];
  inspectCssFile(
    ".list::-WEBKIT-SCROLLBAR { width: 4px; }",
    "clients/ui/src/views/Demo.module.css",
    (rule) => upperScrollbarFails.push(rule),
  );
  assert.deepEqual(upperScrollbarFails, ["css-touch-safe"]);

  const nestedNotFails = [];
  inspectCssFile(
    "@media not ((min-width: 1px) and (hover: hover)) { .btn:hover { opacity: 0.8; } }",
    "clients/ui/src/views/Demo.module.css",
    (rule) => nestedNotFails.push(rule),
  );
  assert.deepEqual(nestedNotFails, ["css-touch-safe"]);
});

test("extractRustEnumVariants 遮罩字符串并识别 #[serde(rename = ...)] 自定义变体名", () => {
  const src = `
    const FAKE: &str = "pub enum DemoEvent { FakeVariant }";
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum DemoEvent {
        #[doc = "含大括号 } 与方括号 ] 的文档串"]
        #[serde(rename = "custom_ping")]
        Ping {
            #[serde(rename = "inner_field")]
            value: String,
        },
        #[serde(rename_all = "camelCase", rename = "foo-bar")]
        FooBar(u32),
        #[serde(rename_all = "camelCase")]
        StateChanged { ok: bool },
        #[cfg(test)]
        TestOnly,
    }
  `;
  const variants = extractRustEnumVariants(src, "DemoEvent");
  assert.deepEqual([...variants].sort(), ["custom_ping", "foo-bar", "state_changed"]);
});

test("checkTsDiscipline 在 TSX AST 上封堵 Don't 单引号绕过 @ts-ignore 且不误报 JSX 文本", () => {
  assert.deepEqual(
    runTsDiscipline(
      "clients/ui/src/views/Demo.tsx",
      "export const A = () => <div>Don't</div>; // @ts-ignore",
    ),
    ["ts-no-ignore"],
  );
  assert.deepEqual(
    runTsDiscipline(
      "clients/ui/src/views/Demo.tsx",
      "export const A = () => <div>Don't</div>;\n// @ts-expect-error\nexport const b = 1;",
    ),
    ["ts-no-ignore"],
  );
  assert.deepEqual(
    runTsDiscipline(
      "clients/ui/src/views/Demo.tsx",
      "export const A = () => <div>{/* @ts-ignore */}</div>;",
    ),
    ["ts-no-ignore"],
  );
  assert.deepEqual(
    runTsDiscipline(
      "clients/ui/src/views/Demo.tsx",
      "export const A = () => <div>// @ts-ignore</div>;",
    ),
    [],
  );
});

test("isNativeGlobalNode 在 TSX AST 上封堵 https:// 绕过并识别各类原生全局访问", () => {
  assert.equal(
    hasNativeGlobalHit(
      "clients/ui/src/views/Demo.tsx",
      "export const x = <div>https://example.com</div> && window.__TAURI_INTERNALS__;",
    ),
    true,
  );
  assert.equal(
    hasNativeGlobalHit("clients/ui/src/views/Demo.tsx", "export const x = window.__TAURI__;"),
    true,
  );
  assert.equal(
    hasNativeGlobalHit(
      "clients/ui/src/views/Demo.tsx",
      'export const x = window["__TAURI_INTERNALS__"];',
    ),
    true,
  );
  assert.equal(
    hasNativeGlobalHit(
      "clients/ui/src/views/Demo.tsx",
      'window.addEventListener("mesh-host-resume", () => {});',
    ),
    true,
  );
  assert.equal(
    hasNativeGlobalHit(
      "clients/ui/src/views/Demo.tsx",
      "// window.__TAURI_INTERNALS__\nexport const A = () => <div>https://example.com</div>;",
    ),
    false,
  );
});

test("SEMVER_RE 严格遵循 SemVer 2.0.0 接受预发布+构建元数据并拒绝前导零", () => {
  for (const valid of [
    "0.8.45",
    "0.8.45-rc.1+build.9",
    "0.9.0+build.42",
    "1.0.0-0",
    "1.0.0-0a",
    "1.2.3+01",
  ]) {
    assert.equal(SEMVER_RE.test(valid), true, valid);
  }
  for (const invalid of [
    "01.2.3",
    "1.02.3",
    "1.2.03",
    "1.0.0-01",
    "1.0.0-rc.01",
    "1.0.0-",
    "1.0.0+",
    "1.0.0-a..b",
    "1.0.0+a..b",
  ]) {
    assert.equal(SEMVER_RE.test(invalid), false, invalid);
  }
});

test("hasRustLintBypass 封堵空白、嵌套括号、clippy::todo、unsafe_code 与 cfg_attr 绕过", () => {
  for (const bad of [
    "#[allow(clippy :: unwrap_used)]",
    "#[allow(clippy:: unwrap_used)]",
    "#![expect(clippy :: panic)]",
    "# [ allow ( clippy :: expect_used ) ]",
    "#[cfg_attr(not(test), allow(clippy :: unwrap_used))]",
    "#[allow(dead_code, warnings)]",
    "#[allow(unknown_lints, foo(bar), clippy::todo)]",
    "#![allow(unsafe_code)]",
  ]) {
    assert.equal(hasRustLintBypass(bad), true, bad);
  }
  assert.equal(hasRustLintBypass("#[allow(deprecated)]"), false);
  assert.equal(hasRustLintBypass("#[allow(dead_code)]"), false);
  assert.deepEqual(
    [...extractTauriRegisteredCommands("use tauri::generate_handler as gh;\nfn run() { gh![mesh_ping, mesh_pong]; }")],
    ["mesh_ping", "mesh_pong"],
  );
});

test("hasForbiddenSqlx 与 findCrossLayerPathAttrs 封堵分组 use 与 #[path] 跨层绕过", () => {
  for (const bad of [
    "use {sqlx as db};",
    "use {crate::foo, sqlx as db};",
    "use ::{sqlx};",
    "use {foo, {sqlx}};",
    "use ::sqlx as db;",
    "pub(crate) use {\n  foo,\n  sqlx,\n};",
    "extern crate r#sqlx;",
    "::sqlx::query(\"SELECT 1\");",
  ]) {
    assert.equal(hasForbiddenSqlx(bad), true, bad);
  }
  for (const ok of [
    "use crate::storage::sqlx_helper;",
    "use crate::storage::{foo, sqlx};",
    "use crate::storage::sqlx;",
  ]) {
    assert.equal(hasForbiddenSqlx(ok), false, ok);
  }

  const forbid = new Set(["storage", "sessions", "gateway", "team"]);
  assert.deepEqual(
    [
      ...findCrossLayerPathAttrs(
        '#[path = "../team/mod.rs"] mod t;',
        "crates/server/src/workspace/evil.rs",
        forbid,
      ),
    ],
    ["team"],
  );
  assert.deepEqual(
    [
      ...findCrossLayerPathAttrs(
        '#[cfg_attr(unix, path = r#"../storage.rs"#)] mod s;',
        "crates/server/src/workspace/evil.rs",
        forbid,
      ),
    ],
    ["storage"],
  );
  assert.deepEqual(
    [
      ...findCrossLayerPathAttrs(
        '#[path = "../router_tests.rs"] mod tests;',
        "crates/server/src/gateway/router/mod.rs",
        new Set(["team"]),
      ),
    ],
    [],
  );
});

test("findInlineTestRanges 完整覆盖 #[cfg(test)] 常量泛型 { 1 } 并继续检出 sleep", () => {
  const src = [
    "#[cfg(test)]",
    "fn with_const_generic<const N: usize = { 1 }>() {",
    "    std::thread::sleep(Duration::from_millis(1));",
    "}",
    "#[cfg(test)]",
    "impl<const N: usize> Foo<{ 1 + 2 }> where Foo<{ 3 }>: Send {",
    "    fn run() { tokio::time::sleep(Duration::from_millis(2)).await; }",
    "}",
    "fn prod_after() {}",
  ].join("\n");
  const stripped = stripInlineTests(src);
  assert.doesNotMatch(stripped, /\bwith_const_generic\b|\brun\b|\bsleep\b/);
  assert.match(stripped, /\bfn prod_after\b/);
  const ranges = findInlineTestRanges(src);
  const sleepHits = ranges.flatMap(([s, e]) =>
    findTestSleepLines(src.slice(s, e), src.slice(0, s).split("\n").length - 1),
  );
  assert.deepEqual(sleepHits, [3, 7]);
});

test("frontend AST 辅助函数封堵 window.WebSocket、window.console.log 与 JSX 展开 style", () => {
  const sample = [
    "export const a = new window.WebSocket('ws://x');",
    "export const b = globalThis['WebSocket'];",
    "export const c = window.console.log('x');",
    "export const d = self.console['debug']('x');",
    "export const E = () => <div {...{ style: { color: 'rgb(255,0,0)' } }} />;",
    "export const F = () => <div {...({ ['style']: {} })} />;",
  ].join("\n");
  const sf = parseTs(ts, "Demo.tsx", sample);
  let wsHits = 0;
  let consoleHits = 0;
  let styleSpreadHits = 0;
  const visit = (node) => {
    if (ts.isNewExpression(node) && isNamedOrGlobal(ts, node.expression, "WebSocket")) wsHits += 1;
    if (ts.isPropertyAccessExpression(node) || ts.isElementAccessExpression(node)) {
      const prop = getAccessPropName(ts, node);
      if (prop && ["log", "debug", "info"].includes(prop) && isNamedOrGlobal(ts, node.expression, "console")) {
        consoleHits += 1;
      }
    }
    if (ts.isJsxSpreadAttribute(node) && hasStylePropInObject(ts, node.expression)) {
      styleSpreadHits += 1;
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  assert.equal(wsHits, 1);
  assert.equal(consoleHits, 2);
  assert.equal(styleSpreadHits, 2);
});

test("inspectCssFile 封堵大写 PX、calc、font 简写、oklab、padding-top radius、嵌套 hover:none 与 fallback var", () => {
  const check = (css) => {
    const rules = [];
    const info = inspectCssFile(css, "clients/ui/src/views/Demo.module.css", (r) => rules.push(r));
    return { rules, bareVarRefs: [...info.bareVarRefs] };
  };
  assert.deepEqual(check(".a { FONT-SIZE: 14PX; }").rules, ["css-token"]);
  assert.deepEqual(check(".a { font-size: calc(14px); }").rules, ["css-token"]);
  assert.deepEqual(check(".a { font: bold 14px/1.4 sans-serif; }").rules, ["css-token"]);
  assert.deepEqual(check(".a { --my-font: 14px; font-family: sans-serif; }").rules, []);
  assert.deepEqual(check(".a { color: oklab(0.5 0.1 -0.1); }").rules, ["css-token"]);
  assert.deepEqual(check(".a { padding-top: var(--radius-md); }").rules, ["css-token"]);
  assert.deepEqual(check(".a { margin-inline-start: var(--radius-sm); }").rules, ["css-token"]);
  assert.deepEqual(
    check("@media (hover: hover) { @media (hover: none) { .a:hover { opacity: 0.5; } } }").rules,
    ["css-touch-safe"],
  );
  assert.deepEqual(
    check("@media (hover: hover) { @media (min-width: 768px) { .a:hover { opacity: 0.5; } } }").rules,
    [],
  );
  assert.deepEqual(
    check(".a { color: VAR(--miss-a, var(--miss-b)); border-color: var(--miss-c, ); }").bareVarRefs.sort(),
    ["--miss-a", "--miss-b", "--miss-c"],
  );
});

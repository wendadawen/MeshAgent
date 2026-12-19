// 架构守卫边界单元测试：同时覆盖有 TypeScript 的开发环境与纯 Node 降级环境。
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  checkBridgeIpcContract,
  checkReadmeMsrvSync,
  stripRustTestSection,
} from "./check.mjs";
import { checkCssTouchSafety, extractLocalCssClasses } from "./cssAnalysis.mjs";
import { checkCssFileRules, checkTauriCommandContract } from "./frontend.mjs";
import {
  checkRustHygieneSource,
  checkServerLayerSource,
  hasWorkspaceLints,
  parseCargoMeshDependencies,
} from "./rust.mjs";
import {
  checkTsDiscipline,
  checkViewsNoDirectInvoke,
  checkZustandSelectors,
  extractCssModuleImports,
  hasInlineStyleAttr,
  scanTsSource,
} from "./uiAnalysis.mjs";
import {
  checkLayerImport,
  checkStateAcyclic,
  createImportReader,
  loadTypeScript,
  readImportsWithoutTs,
  resolveStateImport,
} from "./uiImports.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
const ts = loadTypeScript(root);

const collect = (fn) => {
  const list = [];
  fn((rule, msg) => list.push({ rule, msg }));
  return list;
};

for (const [label, read] of [
  ["当前环境", createImportReader(root)],
  ["纯 Node", readImportsWithoutTs],
]) {
  test(`${label}：多行、动态、仅类型、重导出、命名空间与副作用导入按层级判断`, () => {
    const code = `
      // import { x } from "../bridge/ignored";
      const example = 'import("../bridge/ignored")';
      import type { Type } from "../bridge/interface";
      import { type A, type B } from "../bridge/interface";
      import {
        type C,
        open,
      } from "../bridge/runtime";
      export { value } from "../bridge/export";
      import * as ns from "../bridge/ns";
      import "../bridge/init";
      const lazy = () => import(/* 注释 */ "../bridge/lazy");
      const native = import("@tauri-apps/api/core");
    `;
    const refs = read(code, "sample.tsx");
    const errors = [];
    for (const ref of refs) {
      checkLayerImport("clients/ui/src/views/sample.tsx", ref, (_, msg) => errors.push(msg));
    }
    assert.equal(refs.length, 8);
    assert.equal(errors.length, 6);
    for (const target of ["runtime", "export", "ns", "init", "lazy", "@tauri-apps"]) {
      assert.ok(errors.some((e) => e.includes(target)), target);
    }
    for (const [layer, dep] of [
      ["components", "state"],
      ["state", "views"],
    ]) {
      const violations = [];
      for (const ref of read(`import("../${dep}/x")`, "sample.ts")) {
        checkLayerImport(`clients/ui/src/${layer}/sample.ts`, ref, (_, msg) => violations.push(msg));
      }
      assert.equal(violations.length, 1);
    }
  });
}

test("checkLayerImport：禁止 protocol/ 外直引 protocol/generated/*，并覆盖 App.tsx/main.tsx 与 bridge/", () => {
  for (const file of [
    "clients/ui/src/views/workspace/A.tsx",
    "clients/ui/src/state/workspace.ts",
    "clients/ui/src/bridge/mock.ts",
    "clients/ui/src/App.tsx",
  ]) {
    const spec = file.endsWith("App.tsx")
      ? "./protocol/generated/Command"
      : file.includes("/views/workspace/")
        ? "../../protocol/generated/WebControlHolder"
        : "../protocol/generated/Command";
    const errs = collect((fail) => checkLayerImport(file, { spec, typeOnly: true }, fail));
    assert.equal(errs.length, 1, file);
  }
  assert.equal(
    collect((fail) =>
      checkLayerImport(
        "clients/ui/src/protocol/index.ts",
        { spec: "./generated/Command", typeOnly: true },
        fail,
      ),
    ).length,
    0,
  );
  assert.equal(
    collect((fail) =>
      checkLayerImport("clients/ui/src/App.tsx", { spec: "@tauri-apps/api/core", typeOnly: false }, fail),
    ).length,
    1,
  );
  assert.equal(
    collect((fail) =>
      checkLayerImport("clients/ui/src/main.tsx", { spec: "@tauri-apps/api/core", typeOnly: false }, fail),
    ).length,
    1,
  );
  assert.equal(
    collect((fail) =>
      checkLayerImport("clients/ui/src/bridge/tauri.ts", { spec: "@tauri-apps/api/core", typeOnly: false }, fail),
    ).length,
    0,
  );
  // bridge 禁止反向依赖 state/components/views。
  for (const dep of ["state", "components", "views"]) {
    assert.equal(
      collect((fail) =>
        checkLayerImport("clients/ui/src/bridge/tauri.ts", { spec: `../${dep}/x`, typeOnly: false }, fail),
      ).length,
      1,
      `bridge -> ${dep}`,
    );
  }
  // state 仅允许导入 bridge/interface（含 .ts），禁止导入 bridge 其他实现。
  for (const allowed of ["../bridge/interface", "../bridge/interface.ts"]) {
    assert.equal(
      collect((fail) =>
        checkLayerImport("clients/ui/src/state/rpc.ts", { spec: allowed, typeOnly: true }, fail),
      ).length,
      0,
      `state -> ${allowed}`,
    );
  }
  for (const forbidden of ["../bridge/tauri", "../bridge/mock", "../bridge/androidNative.ts"]) {
    assert.equal(
      collect((fail) =>
        checkLayerImport("clients/ui/src/state/rpc.ts", { spec: forbidden, typeOnly: false }, fail),
      ).length,
      1,
      `state -> ${forbidden}`,
    );
  }
});

test("resolveStateImport 与 checkStateAcyclic：支持 state/ 下的 .tsx 与 index.ts 并拦截循环依赖", () => {
  const files = new Set(["a.tsx", "sub/index.ts", "leaf.ts"]);
  assert.equal(resolveStateImport("clients/ui/src/state/a", files), "a.tsx");
  assert.equal(resolveStateImport("clients/ui/src/state/sub", files), "sub/index.ts");
  assert.equal(resolveStateImport("clients/ui/src/state/leaf.js", files), "leaf.ts");
  const edges = new Map([
    ["a.tsx", new Set(["sub/index.ts"])],
    ["sub/index.ts", new Set(["a.tsx"])],
    ["leaf.ts", new Set()],
  ]);
  const errs = collect((fail) => checkStateAcyclic(edges, fail));
  assert.equal(errs.length, 1);
  assert.match(errs[0].msg, /a\.tsx <-> sub\/index\.ts/);
});

test("共用 IPC 命令仅在一端漏注册也必须被拦截", (t) => {
  const read = fs.readFileSync;
  const target = path.join(root, "clients/mobile/src-tauri/src/lib.rs");
  t.mock.method(fs, "readFileSync", (file, ...args) => {
    const text = read(file, ...args);
    return file === target ? text.replace(/updater::mesh_update_check,/, "") : text;
  });
  const errors = [];
  checkTauriCommandContract(root, (_, msg) => errors.push(msg));
  assert.equal(errors.length, 1);
  assert.match(errors[0], /mobile.*mesh_update_check/);
});

test("stripRustTestSection 仅剥离 #[cfg(test)] mod 声明或块，绝不截断后续生产代码", () => {
  const sample = `
#[cfg(test)]
use ts_rs::TS;

#[cfg(test)]
mod unit_tests;

pub fn prod_after_decl() {
    let x = Some(1).unwrap();
}

#[cfg(test)]
#[allow(dead_code)]
mod inline_tests {
    fn ok() {
        let brace = "}";
        /* nested /* } */ comment */
        let raw = r#"} still string"#;
        let ch = '}';
        let _ = (brace, raw, ch);
        Some(1).unwrap();
    }
}

pub fn prod_after_inline() {
    let y = Some(2).expect("boom");
}
`;
  const stripped = stripRustTestSection(sample);
  assert.match(stripped, /use ts_rs::TS;/);
  assert.doesNotMatch(stripped, /mod unit_tests;/);
  assert.doesNotMatch(stripped, /mod inline_tests/);
  assert.doesNotMatch(stripped, /still string/);
  assert.match(stripped, /prod_after_decl[\s\S]*\.unwrap\(\)/);
  assert.match(stripped, /prod_after_inline[\s\S]*\.expect\("boom"\)/);
});

test("checkRustHygieneSource：防 \"/*\" 吞代码绕过，补拦 unsafe 修饰符与 allow/expect 绕过", () => {
  // 字符串内含 "/*" 与 "*/" 时，其间的 .unwrap() 绝不可被吞掉
  const stringCommentBypass = `
    pub fn f() {
        let a = "/*";
        let _ = Some(1).unwrap();
        let b = "*/";
        let _ = (a, b);
    }
  `;
  const bypassErrs = collect((fail) => checkRustHygieneSource(stringCommentBypass, "a.rs", fail));
  assert.ok(bypassErrs.some((e) => e.rule === "rust-no-unwrap"));

  // 字符串字面量与转义字符字面量中的伪违规不误报
  const safeSample = `
    #[allow(deprecated)]
    pub fn ok() -> char {
        let _s = "unsafe fn x() { y.unwrap(); panic!(); }";
        let _r#unsafe = 1;
        '\\''
    }
  `;
  assert.equal(collect((fail) => checkRustHygieneSource(safeSample, "ok.rs", fail)).length, 0);

  for (const [label, snippet, expectedRule] of [
    ["unsafe extern", `unsafe extern "C" { fn f(); }`, "rust-no-unsafe"],
    ["unsafe async fn", `pub unsafe async fn f() {}`, "rust-no-unsafe"],
    ["unsafe const fn", `pub unsafe const fn f() {}`, "rust-no-unsafe"],
    ["#!allow too_many", `#![allow(clippy::too_many_arguments)]\npub fn f() {}`, "rust-no-too-many-args"],
    ["#expect too_many", `#[expect(clippy::too_many_arguments)]\npub fn f() {}`, "rust-no-too-many-args"],
    ["allow unwrap_used", `#[allow(clippy::unwrap_used)]\npub fn f() {}`, "rust-no-lint-bypass"],
    ["expect expect_used", `#[expect(clippy::expect_used)]\npub fn f() {}`, "rust-no-lint-bypass"],
    ["allow panic", `#![allow(clippy::panic)]\npub fn f() {}`, "rust-no-lint-bypass"],
    ["allow clippy::all", `#[cfg_attr(not(test), allow(clippy::all))]\npub fn f() {}`, "rust-no-lint-bypass"],
  ]) {
    const errs = collect((fail) => checkRustHygieneSource(snippet, "bad.rs", fail));
    assert.ok(errs.some((e) => e.rule === expectedRule), `${label} 应触发 ${expectedRule}`);
  }
});

test("TOML 解析：识别子表头、点分键、内联表、package 别名依赖与 [lints] workspace = true", () => {
  const manifest = `
dependencies.mesh-storage.path = "../storage"

[package]
name = "mesh-demo"

[dependencies]
mesh-protocol = { path = "../protocol" }
srv = { package = "mesh-server", path = "../server" }
aliased.package = "mesh-updater"

[dependencies.mesh-connector]
path = "../connector"

[target.'cfg(unix)'.dev-dependencies]
relay = { package = "mesh-wss-relay", path = "../transport/wss-relay" }

[lints]
workspace = true
`;
  const deps = new Set(parseCargoMeshDependencies(manifest));
  for (const expected of [
    "mesh-storage",
    "mesh-protocol",
    "mesh-server",
    "mesh-updater",
    "mesh-connector",
    "mesh-wss-relay",
  ]) {
    assert.ok(deps.has(expected), `应识别 ${expected}`);
  }
  assert.equal(hasWorkspaceLints(manifest), true);
  assert.equal(hasWorkspaceLints(`lints.workspace = true\n`), true);
  assert.equal(hasWorkspaceLints(`# [lints]\n# workspace = true\n`), false);
  assert.equal(hasWorkspaceLints(`[lints]\nworkspace = false\n`), false);

  const inlineRoot = `dependencies = { a = { package = "mesh-execution" }, mesh-transport = "0.1" }\n`;
  const inlineDeps = new Set(parseCargoMeshDependencies(inlineRoot));
  assert.ok(inlineDeps.has("mesh-execution"));
  assert.ok(inlineDeps.has("mesh-transport"));
});

test("checkServerLayerSource：展开分组导入并同步拦截 mesh_server:: 与 sqlx", () => {
  const rule = {
    forbidModules: ["gateway", "team"],
    forbidSqlx: true,
    desc: "sessions 禁依 gateway/team/sqlx",
  };
  for (const [label, src] of [
    ["crate 分组", `use crate::{storage, team};`],
    ["super 分组", `use super::{gateway, sessions};`],
    ["嵌套分组", `use crate::{self, gateway::{router, auth}};`],
    ["mesh_server 直引", `fn f() { mesh_server::team::run(); }`],
    ["mesh_server 分组", `use ::mesh_server::{sessions, gateway};`],
    ["use sqlx", `use sqlx;`],
  ]) {
    const errs = collect((fail) => checkServerLayerSource(src, "s.rs", rule, fail));
    assert.ok(errs.length > 0, `${label} 应被拦截`);
  }
  const safe = `
    const DOC: &str = "use crate::{gateway, team}; mesh_server::gateway::x;";
    #[cfg(test)]
    mod tests { use crate::{gateway, team}; }
    use crate::{storage, workspace};
  `;
  assert.equal(collect((fail) => checkServerLayerSource(safe, "ok.rs", rule, fail)).length, 0);
});

test("README MSRV 与桥接 IPC 通道/事件集合一致性校验", (t) => {
  assert.equal(collect((fail) => checkReadmeMsrvSync(root, fail)).length, 0);
  assert.equal(collect((fail) => checkBridgeIpcContract(root, fail)).length, 0);

  const read = fs.readFileSync;
  const readmePath = path.join(root, "README.md");
  const ifacePath = path.join(root, "clients/ui/src/bridge/interface.ts");
  t.mock.method(fs, "readFileSync", (file, ...args) => {
    const text = read(file, ...args);
    if (file === readmePath) return text.replace(/Rust ≥ \d+\.\d+/, "Rust ≥ 1.80");
    if (file === ifacePath) {
      return text
        .replace(`"mesh://bridge-event"`, `"mesh://drifted"`)
        .replace(/\| \{ kind: "update_changed";[^}]+\}/, "");
    }
    return text;
  });
  const msrvErrs = collect((fail) => checkReadmeMsrvSync(root, fail));
  assert.equal(msrvErrs.length, 1);
  assert.match(msrvErrs[0].msg, /1\.80/);

  const ipcErrs = collect((fail) => checkBridgeIpcContract(root, fail));
  assert.ok(ipcErrs.some((e) => e.msg.includes("通道名漂移")));
  assert.ok(ipcErrs.some((e) => e.msg.includes("update_changed")));
});

for (const [label, tsImpl] of [
  ["TS AST", ts],
  ["纯词法降级", null],
]) {
  test(`checkTsDiscipline（${label}）：防 URL 吞行绕过并拦 satisfies/extends/(any)/@ts-nocheck`, () => {
    for (const [name, sample, rule] of [
      ["URL 后 as any", `const u = "https://example.com" as any;`, "ts-no-any"],
      ["URL 后 : any", `const u = "https://example.com"; const x: any = 1;`, "ts-no-any"],
      ["satisfies any", `const x = 1 satisfies any;`, "ts-no-any"],
      ["extends any", `interface Foo extends any { a: number }`, "ts-no-any"],
      ["括号 any", `const x: (any) = 1;`, "ts-no-any"],
      ["@ts-nocheck", `// @ts-nocheck\nexport const x = 1;`, "ts-no-ignore"],
      ["URL 后 @ts-ignore", `const u = "https://a.com"; // @ts-ignore`, "ts-no-ignore"],
      ["块注释 @ts-expect-error", `/* @ts-expect-error */\nexport const x = 1;`, "ts-no-ignore"],
      ["空块内 @ts-ignore", `function f() { // @ts-ignore\n}`, "ts-no-ignore"],
      ...(tsImpl
        ? [
            ["正则引号后 @ts-ignore", `const re = /["\\r\\n]/; // @ts-ignore\nexport const x = 1;`, "ts-no-ignore"],
            ["模板插值内 @ts-expect-error", "const s = `a ${/* @ts-expect-error */ 1} b`;", "ts-no-ignore"],
          ]
        : []),
    ]) {
      const errs = collect((fail) => checkTsDiscipline(sample, "a.ts", fail, tsImpl));
      assert.ok(errs.some((e) => e.rule === rule), `${label}/${name} 应命中 ${rule}`);
    }
    const clean = `export const msg = "any @ts-ignore value"; export const anyCount = 1;`;
    assert.equal(collect((fail) => checkTsDiscipline(clean, "ok.ts", fail, tsImpl)).length, 0);
  });
}

test("checkZustandSelectors：AST 检查最外层返回表达式，封堵回调绕过与新集合构造", () => {
  for (const [name, code] of [
    ["filter 回调含 includes", `useMesh((s) => s.items.filter((x) => x.tags.includes("a")));`],
    ["flat()", `useMesh((s) => s.nested.flat());`],
    ["flatMap()", `useMesh((s) => s.items.flatMap((x) => x.children));`],
    ["toSorted()", `useMesh((s) => s.items.toSorted());`],
    ["reduce 返回新数组", `useMesh((s) => s.items.reduce((acc, x) => [...acc, x], []));`],
    ["Array.from", `useMesh((s) => Array.from(s.set));`],
    ["new Map", `usePrefs((s) => new Map(s.entries));`],
    ["new Set", `useUpdater((s) => new Set(s.ids));`],
    ["展开数组", `useMesh((s) => [...s.items]);`],
    ["块语句 return", `useMesh((s) => { const list = s.items.filter(Boolean); return list; });`],
  ]) {
    const errs = collect((fail) => checkZustandSelectors(code, "v.tsx", fail, ts));
    assert.equal(errs.length, 1, `${name} 应被拦截`);
  }
  const safe = `
    useMesh((s) => s.items.filter((x) => x.ok).length);
    useMesh((s) => s.items.reduce((n, x) => n + (x.ok ? 1 : 0), 0));
    useMesh((s) => {
      const m = new Map<string, number>();
      let out = "";
      for (const x of s.items) m.set(x.id, 1);
      out = String(m.size);
      return out;
    });
  `;
  assert.equal(collect((fail) => checkZustandSelectors(safe, "ok.tsx", fail, ts)).length, 0);
});

test("CSS 守卫：递归块触屏安全、拒绝否定 hover 媒体查询、拦截色值函数与历史字号别名", () => {
  for (const [name, css] of [
    ["not all and (hover: hover)", `@media not all and (hover: hover) { .a:hover { opacity: 1; } }`],
    ["not (hover: hover)", `@media not (hover: hover) { .a:hover { opacity: 1; } }`],
    ["hover or coarse", `@media (hover: hover) or (pointer: coarse) { .a:hover { opacity: 1; } }`],
    ["逗号分支漏保护", `@media (hover: hover), screen { .a:hover { opacity: 1; } }`],
    ["@supports 内 :hover", `@supports (display: grid) { .a:hover { opacity: 1; } }`],
    ["@layer 内 scrollbar", `@layer base { .a::-webkit-scrollbar { width: 4px; } }`],
    ["@container 内 :hover", `@container (min-width: 300px) { .a:hover { opacity: 1; } }`],
    ["CSS 嵌套 &:hover", `.card { color: var(--fg); &:hover { opacity: 1; } }`],
  ]) {
    const errs = collect((fail) => checkCssTouchSafety(css, "a.module.css", fail));
    assert.ok(errs.length > 0, `${name} 应被拦截`);
  }
  const safeCss = `
    @media (hover: hover) and (pointer: fine) {
      @supports (display: grid) {
        .card { &:hover { opacity: 0.9; } }
      }
      .scroll::-webkit-scrollbar { width: 6px; }
    }
  `;
  assert.equal(collect((fail) => checkCssTouchSafety(safeCss, "ok.module.css", fail)).length, 0);

  for (const bad of [
    `.a { color: rgb(1, 2, 3); }`,
    `.a { color: rgba(1, 2, 3, 0.5); }`,
    `.a { color: hsl(10, 20%, 30%); }`,
    `.a { color: oklch(0.6 0.1 200); }`,
    `.a { font-size: var(--fs-xs); }`,
    `.a { font-size: var(--fs-md); }`,
  ]) {
    const errs = collect((fail) => checkCssFileRules(bad, "clients/ui/src/views/A.module.css", fail));
    assert.ok(errs.some((e) => e.rule === "css-token"), bad);
  }
  assert.equal(
    collect((fail) =>
      checkCssFileRules(`:root { --bg: rgba(0, 0, 0, 0.5); }`, "clients/ui/src/styles/tokens.css", fail),
    ).length,
    0,
  );
});

test("JSX style={...}、CSS Modules :global 剥离与 import * as、views 禁调 invoke", () => {
  for (const [label, tsImpl] of [
    ["TS", ts],
    ["fallback", null],
  ]) {
    assert.equal(hasInlineStyleAttr(`export const A = () => <div style={obj} />;`, "A.tsx", tsImpl), true, label);
    assert.equal(
      hasInlineStyleAttr(`export const A = () => <div style={{ color: "red" }} />;`, "A.tsx", tsImpl),
      true,
      label,
    );
    assert.equal(hasInlineStyleAttr(`export const A = () => <div style="color:red" />;`, "A.tsx", tsImpl), true, label);
    assert.equal(
      hasInlineStyleAttr(`export const A = () => <div className="x">style={{}}</div>;`, "A.tsx", tsImpl),
      false,
      label,
    );

    const cssImports = extractCssModuleImports(
      `import a from "./A.module.css";\nimport * as b from "./B.module.css";`,
      "A.tsx",
      tsImpl,
    );
    assert.deepEqual(
      cssImports,
      [
        { ident: "a", spec: "./A.module.css" },
        { ident: "b", spec: "./B.module.css" },
      ],
      label,
    );
    for (const badView of [
      `import { invoke } from "../../state/connection"; invoke("x");`,
      `import { invoke } from "../../state/connection.js"; invoke("x");`,
      `import { invoke } from "../../state/connection.mjs"; invoke("x");`,
      `import { invoke } from "../../state/connection.mts"; invoke("x");`,
      `import * as api from "../../state/connection"; api.invoke("x");`,
      `import * as api from "../../state/connection.js"; api["invoke"]("x");`,
      `import * as api from "../../state/connection.mjs"; api[\`invoke\`]("x");`,
      `import * as api from "../../state/connection"; const { invoke } = api;`,
    ]) {
      const errs = collect((fail) => checkViewsNoDirectInvoke(badView, "clients/ui/src/views/A.tsx", fail, tsImpl));
      assert.equal(errs.length, 1, `${label}: ${badView}`);
    }
    for (const badAny of [
      `class C extends (any) {}`,
      `class D implements any {}`,
    ]) {
      const errs = collect((fail) => checkTsDiscipline(badAny, "clients/ui/src/A.ts", fail, tsImpl));
      assert.ok(errs.some((e) => e.rule === "ts-no-any"), `${label}: ${badAny}`);
    }
  }
  for (const tsOnlyBad of [
    `import * as api from "../../state/connection"; const { "invoke": fn } = api; fn("x");`,
    `import * as api from "../../state/connection"; const { ["invoke"]: fn } = api; fn("x");`,
    `import * as api from "../../state/connection"; let fn; ({ ["invoke"]: fn } = api); fn("x");`,
    `import * as api from "../../state/connection"; let invoke; ({ invoke } = api); invoke("x");`,
  ]) {
    const errs = collect((fail) => checkViewsNoDirectInvoke(tsOnlyBad, "clients/ui/src/views/A.tsx", fail, ts));
    assert.equal(errs.length, 1, `TS AST: ${tsOnlyBad}`);
  }
  const local = extractLocalCssClasses(`.wrap :global(.hljs-keyword) { color: red; }\n.local { display: block; }`);
  assert.equal(local.has("wrap"), true);
  assert.equal(local.has("local"), true);
  assert.equal(local.has("hljs-keyword"), false);
  assert.equal(
    collect((fail) =>
      checkViewsNoDirectInvoke(
        `import * as conn from "../../state/connection"; conn.capabilities();`,
        "clients/ui/src/views/A.tsx",
        fail,
        ts,
      ),
    ).length,
    0,
  );
});

test("scanTsSource：正则字面量内引号与字符串续行符均不吞后续源码，注释保留行号", () => {
  const sample = [
    `const re = /["\\r\\n]/;`,
    `export function ok() {`,
    `  console.log("debug");`,
    `  // color #ff0000`,
    `  return "#123456";`,
    `}`,
  ].join("\n");
  const res = scanTsSource(sample, "sample.tsx", ts);
  assert.match(res.code, /console\.log\("\s+"\)/);
  assert.equal(res.code.split("\n").length, sample.split("\n").length);
  assert.doesNotMatch(res.noComments, /#ff0000/);
  assert.match(res.noComments, /#123456/);
  assert.equal(res.comments.length, 1);

  const cont = `"hello\\\nworld"; console.log("leak"); // @ts-ignore`;
  for (const [label, tsImpl] of [
    ["TS", ts],
    ["fallback", null],
  ]) {
    const scanned = scanTsSource(cont, "cont.ts", tsImpl);
    assert.equal(scanned.code.split("\n").length, cont.split("\n").length, label);
    assert.match(scanned.code, /console\.log\(/, label);
    assert.equal(scanned.comments.length, 1, label);
    const errs = collect((fail) => checkTsDiscipline(cont, "cont.ts", fail, tsImpl));
    assert.ok(errs.some((e) => e.rule === "ts-no-ignore"), label);
  }

  const jsxMulti = `<div title="a\nb" />; // @ts-ignore`;
  const jsxScanned = scanTsSource(jsxMulti, "multi.tsx", ts);
  assert.equal(jsxScanned.code.split("\n").length, jsxMulti.split("\n").length);
  assert.equal(jsxScanned.comments.length, 1);
  assert.match(jsxScanned.code, /title="\s*\n\s*"/);
  const jsxErrs = collect((fail) => checkTsDiscipline(jsxMulti, "multi.tsx", fail, ts));
  assert.ok(jsxErrs.some((e) => e.rule === "ts-no-ignore"));
});

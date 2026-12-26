// 前端与 CSS 架构守卫边界测试：覆盖后缀扫描、invoke/CSS Modules、原生全局、inline style、Zustand 与 CSS 绕过封堵。

import assert from "node:assert/strict";
import fs from "node:fs";
import mkdtemp from "node:os";
import path from "node:path";
import test from "node:test";
import {
  checkFrontendRules,
  hasUnstableZustandReturn,
  isNativeGlobalNode,
  loadTypeScript,
  parseTs,
} from "./frontend.mjs";
import { inspectCssFile } from "./frontendCss.mjs";
import {
  HARD_COLOR_RE,
  hasStylePropInObject,
  isCreateElementCall,
  isScriptFile,
  isStateConnectionSpec,
} from "./frontendHelpers.mjs";

const ROOT = process.cwd();
const ts = loadTypeScript(ROOT);

function withTempUi(files, fn) {
  const root = fs.mkdtempSync(path.join(mkdtemp.tmpdir(), "mesh-arch-fe-"));
  try {
    fs.mkdirSync(path.join(root, "clients/ui/src/protocol/generated"), { recursive: true });
    for (const req of [
      "Command.ts",
      "Reply.ts",
      "EventEnvelope.ts",
      "Session.ts",
      "CollabChild.ts",
      "CollabTurn.ts",
      "ExternalMcpServer.ts",
    ]) {
      fs.writeFileSync(path.join(root, "clients/ui/src/protocol/generated", req), "export type X = 1;\n");
    }
    fs.writeFileSync(
      path.join(root, "clients/ui/src/protocol/index.ts"),
      [
        "Command",
        "Reply",
        "EventEnvelope",
        "Session",
        "CollabChild",
        "CollabTurn",
        "ExternalMcpServer",
      ]
        .map((n) => `export type { X as ${n} } from "./generated/${n}";`)
        .join("\n"),
    );
    fs.writeFileSync(
      path.join(root, "clients/ui/tsconfig.json"),
      JSON.stringify({ include: ["src", "tests"] }),
    );
    fs.mkdirSync(path.join(root, "clients/ui/src/styles"), { recursive: true });
    fs.writeFileSync(path.join(root, "clients/ui/src/styles/tokens.css"), ":root { --fg: #111; }\n");
    for (const [relPath, content] of Object.entries(files)) {
      const full = path.join(root, relPath);
      fs.mkdirSync(path.dirname(full), { recursive: true });
      fs.writeFileSync(full, content);
    }
    const walk = (dir, pred, out = []) => {
      if (!fs.existsSync(dir)) return out;
      for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
        const p = path.join(dir, e.name);
        if (e.isDirectory()) walk(p, pred, out);
        else if (pred(p)) out.push(p);
      }
      return out;
    };
    const rel = (f) => path.relative(root, f).replaceAll(path.sep, "/");
    const fails = [];
    checkFrontendRules(root, walk, rel, (rule, msg) => fails.push({ rule, msg }));
    return fn(fails);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

test("V50-729: 扫描 .js/.jsx/.mjs/.mts/.cts 全部脚本后缀", () => {
  for (const ok of ["a.ts", "a.tsx", "a.js", "a.jsx", "a.mjs", "a.mts", "a.cts", "a.cjs"]) {
    assert.equal(isScriptFile(ok), true, ok);
  }
  assert.equal(isScriptFile("a.css"), false);
  withTempUi(
    {
      "clients/ui/src/views/Bad.mjs": "// @ts-nocheck\nimport '@tauri-apps/api/core';\n",
      "clients/ui/src/views/Bad2.jsx": "export const A = (x: any) => <div>{x}</div>;\n",
      "clients/ui/src/views/Bad3.mts": "export const x: any = 1;\n",
    },
    (fails) => {
      const rules = fails.map((f) => `${f.rule}:${path.basename(f.msg.split(" ")[0])}`);
      assert.ok(rules.includes("ts-no-ignore:Bad.mjs"), JSON.stringify(fails));
      assert.ok(rules.includes("ui-layer:Bad.mjs"), JSON.stringify(fails));
      assert.ok(rules.includes("ts-no-any:Bad2.jsx"), JSON.stringify(fails));
      assert.ok(rules.includes("ts-no-any:Bad3.mts"), JSON.stringify(fails));
    },
  );
});

test("V50-173: 拦截 invoke 各种绕过、window/globalThis URL 未配对释放与 CSS Modules 具名导入", () => {
  assert.equal(isStateConnectionSpec("clients/ui/src/views/V.tsx", "../state/connection/index.ts?t=1"), true);
  assert.equal(isStateConnectionSpec("clients/ui/src/views/V.tsx", "../state/connection#hash"), true);
  assert.equal(isStateConnectionSpec("clients/ui/src/views/V.tsx", "../state/connectionHelper"), false);

  withTempUi(
    {
      "clients/ui/src/state/connection.ts": "export const invoke = () => 1;\n",
      "clients/ui/src/views/LeakUrl.ts":
        'export const u = () => window.URL["createObjectURL"](new Blob());\n',
      "clients/ui/src/views/LeakUrl2.ts":
        "export const u = () => globalThis.URL.createObjectURL(new Blob());\n",
      "clients/ui/src/views/InvokeBracket.ts":
        'import * as conn from "../state/connection/index.ts?v=1";\nexport const f = () => conn["invoke"]();\n',
      "clients/ui/src/views/InvokeDestructure.ts":
        'import * as conn from "../state/connection";\nconst { invoke } = conn;\nexport const f = () => invoke();\n',
      "clients/ui/src/views/InvokeReexport.ts":
        'export { invoke } from "../state/connection";\n',
      "clients/ui/src/views/InvokeDyn.ts":
        'export const f = () => import("../state/connection?t=1");\n',
      "clients/ui/src/views/Box.module.css": ".btn { color: var(--fg); }\n",
      "clients/ui/src/views/Box.tsx": 'import { btn } from "./Box.module.css";\nexport const B = () => <div className={btn} />;\n',
    },
    (fails) => {
      const has = (rule, frag) => fails.some((f) => f.rule === rule && f.msg.includes(frag));
      assert.equal(has("ui-object-url-revoke", "LeakUrl.ts"), true, JSON.stringify(fails));
      assert.equal(has("ui-object-url-revoke", "LeakUrl2.ts"), true, JSON.stringify(fails));
      assert.equal(has("ui-layer", "InvokeBracket.ts"), true, JSON.stringify(fails));
      assert.equal(has("ui-layer", "InvokeDestructure.ts"), true, JSON.stringify(fails));
      assert.equal(has("ui-layer", "InvokeReexport.ts"), true, JSON.stringify(fails));
      assert.equal(has("ui-layer", "InvokeDyn.ts"), true, JSON.stringify(fails));
      assert.equal(has("css-unused-class", "Box.module.css"), false, JSON.stringify(fails));
    },
  );
});

test("V50-732: index.tsx 环依赖、spread/createElement style、模板串色值、计算键全局钩子与 Zustand .sort/Date", () => {
  withTempUi(
    {
      "clients/ui/src/state/a.ts": 'import { b } from "./sub";\nexport const a = b;\n',
      "clients/ui/src/state/sub/index.tsx": 'import { a } from "../a";\nexport const b = a;\n',
      "clients/ui/src/views/InlineStyle.tsx":
        'import React from "react";\nconst st = { style: {} };\nexport const A = () => <div {...st} />;\nexport const B = () => React.createElement("div", { style: {} });\n',
      "clients/ui/src/views/HardColor.tsx":
        "export const C = (r: number) => `rgb(${r}, 0, 0)`;\n",
      "clients/ui/src/views/Meta.ts":
        'export const m = window["__TAURI" + "_METADATA__"];\n',
    },
    (fails) => {
      const has = (rule, frag) => fails.some((f) => f.rule === rule && f.msg.includes(frag));
      assert.equal(has("ui-state-acyclic", "sub/index.tsx"), true, JSON.stringify(fails));
      assert.equal(fails.filter((f) => f.rule === "ui-no-inline-style" && f.msg.includes("InlineStyle.tsx")).length, 2, JSON.stringify(fails));
      assert.equal(has("ui-no-hard-color", "HardColor.tsx"), true, JSON.stringify(fails));
      assert.equal(has("ui-no-native-global", "Meta.ts"), true, JSON.stringify(fails));
    },
  );

  // 辅助函数直测
  assert.equal(HARD_COLOR_RE.test("hwb(0 0% 0%)"), true);
  assert.equal(HARD_COLOR_RE.test("#anchor-${id}"), false);
  const sf = parseTs(
    ts,
    "Z.ts",
    [
      "const s1 = (s: { xs: number[] }) => s.xs.sort();",
      "const s2 = () => new Date();",
      "const s3 = (s: { xs: number[] }) => s.xs.length;",
    ].join("\n"),
  );
  const fns = [];
  sf.forEachChild((n) => {
    if (ts.isVariableStatement(n)) fns.push(n.declarationList.declarations[0].initializer);
  });
  assert.equal(hasUnstableZustandReturn(ts, fns[0]), true);
  assert.equal(hasUnstableZustandReturn(ts, fns[1]), true);
  assert.equal(hasUnstableZustandReturn(ts, fns[2]), false);

  const metaSf = parseTs(ts, "M.ts", 'window["__TAURI_METADATA__"];');
  let hit = false;
  const walkMeta = (n) => {
    if (isNativeGlobalNode(ts, n)) hit = true;
    ts.forEachChild(n, walkMeta);
  };
  walkMeta(metaSf);
  assert.equal(hit, true);

  const ceSf = parseTs(ts, "C.ts", 'React.createElement("div", { style: { display: "none" } });');
  let ceHit = false;
  const walkCe = (n) => {
    if (ts.isCallExpression(n) && isCreateElementCall(ts, n) && hasStylePropInObject(ts, n.arguments[1])) {
      ceHit = true;
    }
    ts.forEachChild(n, walkCe);
  };
  walkCe(ceSf);
  assert.equal(ceHit, true);
});

test("V50-733: CSS 守卫封堵 hwb/lab/lch/color/color-mix、注释与转义 px、inset radius 与 var color fallback", () => {
  const check = (css) => {
    const rules = [];
    const info = inspectCssFile(css, "clients/ui/src/views/Demo.module.css", (r) => rules.push(r));
    return { rules, bareVarRefs: [...info.bareVarRefs] };
  };
  assert.deepEqual(check(".a { color: hwb(0 0% 0%); }").rules, ["css-token"]);
  assert.deepEqual(check(".a { color: lab(50% 0 0); }").rules, ["css-token"]);
  assert.deepEqual(check(".a { color: lch(50% 0 0); }").rules, ["css-token"]);
  assert.deepEqual(check(".a { color: color(display-p3 1 0 0); }").rules, ["css-token"]);
  assert.deepEqual(check(".a { color: color-mix(in srgb, red 50%, transparent); }").rules, ["css-token"]);
  assert.deepEqual(check(".a { background: color-mix(in srgb, var(--vc) 14%, transparent); }").rules, []);
  assert.deepEqual(check(".a { font-size: 14/*\n*/px; }").rules, ["css-token"]);
  assert.deepEqual(check(".a { font-size: 14\\0070x; }").rules, ["css-token"]);
  assert.deepEqual(check(".a { inset: var(--radius-md); }").rules, ["css-token"]);
  const varColor = check(".a { color: var(--missing, red); }");
  assert.deepEqual(varColor.rules, ["css-token"]);
  assert.deepEqual(varColor.bareVarRefs, ["--missing"]);
  assert.deepEqual(check(".a { height: var(--v-h, 0px); color: var(--git-fg, inherit); }").rules, []);
});

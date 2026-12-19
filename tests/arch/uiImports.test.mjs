// 同一批边界样例同时覆盖有 TypeScript 的开发环境与纯 Node 的首次拉取环境。
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { stripRustTestSection } from "./check.mjs";
import { checkTauriCommandContract } from "./frontend.mjs";
import { checkLayerImport, createImportReader, readImportsWithoutTs } from "./uiImports.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
for (const [label, read] of [["当前环境", createImportReader(root)], ["纯 Node", readImportsWithoutTs]]) {
  test(`${label}：多行、动态、仅类型、重导出与副作用导入按层级判断`, () => {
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
      import "../bridge/init";
      const lazy = () => import(/* 注释 */ "../bridge/lazy");
      const native = import("@tauri-apps/api/core");
    `;
    const refs = read(code, "sample.tsx");
    const errors = [];
    for (const ref of refs) checkLayerImport("clients/ui/src/views/sample.tsx", ref, (_, msg) => errors.push(msg));
    assert.equal(refs.length, 7);
    assert.equal(errors.length, 5);
    for (const target of ["runtime", "export", "init", "lazy", "@tauri-apps"]) {
      assert.ok(errors.some((e) => e.includes(target)), target);
    }
    for (const [layer, dep] of [["components", "state"], ["state", "views"]]) {
      const violations = [];
      for (const ref of read(`import("../${dep}/x")`, "sample.ts")) {
        checkLayerImport(`clients/ui/src/${layer}/sample.ts`, ref, (_, msg) => violations.push(msg));
      }
      assert.equal(violations.length, 1);
    }
  });
}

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

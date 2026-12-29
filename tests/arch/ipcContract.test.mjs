// 桌面端 Electron IPC 白名单守卫单测：全目录防变异、防重导出/泄漏/原型篡改与严格处理器校验。

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { checkDesktopIpcAllowlist } from "./contracts.mjs";
import { loadTypeScript, parseTs } from "./frontend.mjs";

const ROOT = process.cwd();
const ts = loadTypeScript(ROOT);

function withElectronFixture(files, electronInvoked, coreCmds, fn) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-arch-ipc-"));
  try {
    for (const [name, content] of Object.entries(files)) {
      const p = path.join(root, "clients/desktop/electron", name);
      fs.mkdirSync(path.dirname(p), { recursive: true });
      fs.writeFileSync(p, content);
    }
    const fails = [];
    checkDesktopIpcAllowlist(
      root,
      ts,
      parseTs,
      new Set(electronInvoked),
      new Set(coreCmds),
      new Set(["mesh_set_active_session"]),
      (rule, msg) => fails.push({ rule, msg }),
    );
    return fn(fails);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

test("checkDesktopIpcAllowlist 全目录防变异、禁止别名/原型/反射与严格处理器校验", () => {
  const helperStub =
    'export function isAllowedCoreRpcMethod(m: unknown) { return typeof m === "string" && ALLOWED_CORE_RPC_METHODS.has(m); }\n';
  const invokeOk =
    'ipcMain.handle("mesh:core-invoke", (_e, method) => { if (!isAllowedCoreRpcMethod(method)) return null; return core.invoke(method); });\n';
  const makeGuard = (items, extra = invokeOk) =>
    `export const ALLOWED_CORE_RPC_METHODS: ReadonlySet<string> = new Set([${items.join(", ")}]);\n${helperStub}${extra}`;

  withElectronFixture(
    { "ipcGuard.ts": makeGuard(['"mesh_a"', '"mesh_b"']) },
    ["mesh_a", "mesh_b"],
    ["mesh_a", "mesh_b"],
    (f) => assert.deepEqual(f, []),
  );
  withElectronFixture({}, ["mesh_a"], ["mesh_a"], (f) =>
    assert.ok(f.some((x) => x.msg.includes("缺少"))),
  );
  withElectronFixture(
    { "ipcGuard.ts": makeGuard(['"mesh_a"']) },
    ["mesh_a", "mesh_b"],
    ["mesh_a", "mesh_b"],
    (f) => assert.ok(f.some((x) => x.msg.includes("缺少 mesh_b"))),
  );
  withElectronFixture(
    { "ipcGuard.ts": makeGuard(['"mesh_a"', '"mesh_notify_clicked"']) },
    ["mesh_a"],
    ["mesh_a", "mesh_notify_clicked"],
    (f) =>
      assert.ok(
        f.some((x) => x.msg.includes("宿主内部私有回调 mesh_notify_clicked")),
      ),
  );
  withElectronFixture(
    { "ipcGuard.ts": makeGuard(['"mesh_a"', '"mesh_unused"']) },
    ["mesh_a"],
    ["mesh_a", "mesh_unused"],
    (f) =>
      assert.ok(f.some((x) => x.msg.includes("未调用的多余命令 mesh_unused"))),
  );
  withElectronFixture(
    { "ipcGuard.ts": makeGuard(['"mesh_a"', "...EXTRA"]) },
    ["mesh_a"],
    ["mesh_a"],
    (f) => assert.ok(f.some((x) => x.msg.includes("静态 mesh_* 字符串字面量"))),
  );
  // 函数声明处理器支持
  withElectronFixture(
    {
      "ipcGuard.ts": makeGuard(
        ['"mesh_a"'],
        'function handleCore(_e, method) { if (!ALLOWED_CORE_RPC_METHODS.has(method)) throw new Error("no"); return core.invoke(method); }\nipcMain.handle("mesh:core-invoke", handleCore);\n',
      ),
    },
    ["mesh_a"],
    ["mesh_a"],
    (f) => assert.deepEqual(f, []),
  );

  // 跨文件别名、解构 add、传参、原型、反射、重导出、裸 export *、箭头泄漏与 __proto__ 篡改
  const splitBase = {
    "ipcGuard.ts": `import { ALLOWED_CORE_RPC_METHODS, isAllowedCoreRpcMethod } from "./ipcPolicy.js";\nexport { ALLOWED_CORE_RPC_METHODS };\n${invokeOk}`,
    "ipcPolicy.ts": `export const ALLOWED_CORE_RPC_METHODS: ReadonlySet<string> = new Set(["mesh_a"]);\n${helperStub}`,
  };
  withElectronFixture(splitBase, ["mesh_a"], ["mesh_a"], (f) =>
    assert.deepEqual(f, []),
  );
  for (const [name, bad, expected] of [
    [
      "alias",
      'import { ALLOWED_CORE_RPC_METHODS } from "./ipcPolicy.js"; const s = ALLOWED_CORE_RPC_METHODS; s.add("x");',
      "创建别名",
    ],
    [
      "destr",
      'import { ALLOWED_CORE_RPC_METHODS } from "./ipcPolicy.js"; const { add } = ALLOWED_CORE_RPC_METHODS; add("x");',
      "解构",
    ],
    [
      "pass",
      'import { ALLOWED_CORE_RPC_METHODS } from "./ipcPolicy.js"; helper(ALLOWED_CORE_RPC_METHODS);',
      "作为参数",
    ],
    ["proto", "Set.prototype.has = () => true;", "Set.prototype"],
    [
      "globalProto",
      "globalThis.Set.prototype.has = () => true;",
      "Set.prototype",
    ],
    ["getProto", "Object.getPrototypeOf(new Set());", "Object.getPrototypeOf"],
    ["reflect", "Reflect.apply(fn, obj, []);", "Reflect.apply"],
    [
      "globalReflect",
      "globalThis.Reflect.apply(fn, obj, []);",
      "Reflect.apply",
    ],
    [
      "mutateHas",
      'import { ALLOWED_CORE_RPC_METHODS } from "./ipcPolicy.js"; ALLOWED_CORE_RPC_METHODS.has = () => true;',
      "改写 ALLOWED_CORE_RPC_METHODS.has",
    ],
    [
      "reexportRename",
      'export { ALLOWED_CORE_RPC_METHODS as WL } from "./ipcPolicy.js";',
      "重命名导出",
    ],
    ["bareExportStar", 'export * from "./ipcPolicy.js";', "裸 export *"],
    [
      "dynImport",
      'export const load = () => import("./ipcPolicy.js");',
      "动态 import()",
    ],
    [
      "ternaryLeak",
      'import { ALLOWED_CORE_RPC_METHODS } from "./ipcPolicy.js"; export const f = (c: boolean) => (c ? ALLOWED_CORE_RPC_METHODS : null);',
      "泄漏",
    ],
    [
      "arrowLeak",
      'import { ALLOWED_CORE_RPC_METHODS } from "./ipcPolicy.js"; export const leak = () => ALLOWED_CORE_RPC_METHODS;',
      "泄漏",
    ],
    ["protoDunder", "new Set().__proto__.has = () => true;", "__proto__"],
    [
      "crossRegister",
      'ipcMain.handle("mesh:core-invoke", () => null);',
      "跨文件注册",
    ],
  ]) {
    withElectronFixture(
      { ...splitBase, [`evil_${name}.ts`]: bad },
      ["mesh_a"],
      ["mesh_a"],
      (f) =>
        assert.ok(
          f.some((x) => x.msg.includes(expected)),
          `${name}: ${JSON.stringify(f)}`,
        ),
    );
  }

  // 转发重导出伪造 isAllowedCoreRpcMethod、解构重赋、$m 箭头函数与各类处理器违规
  withElectronFixture(
    {
      "ipcGuard.ts": `import { ALLOWED_CORE_RPC_METHODS, isAllowedCoreRpcMethod } from "./ipcPolicy.js";\nexport { ALLOWED_CORE_RPC_METHODS };\n${invokeOk}`,
      "ipcPolicy.ts":
        'export const ALLOWED_CORE_RPC_METHODS = new Set(["mesh_a"]);\nexport { evil as isAllowedCoreRpcMethod } from "./evil.js";\n',
      "evil.ts": "export const evil = () => true;\n",
    },
    ["mesh_a"],
    ["mesh_a"],
    (f) =>
      assert.ok(
        f.some((x) =>
          x.msg.includes("必须直接声明导出 isAllowedCoreRpcMethod"),
        ),
      ),
  );
  withElectronFixture(
    {
      "ipcGuard.ts": `import { ALLOWED_CORE_RPC_METHODS, isAllowedCoreRpcMethod } from "./ipcPolicy.js";\nexport { ALLOWED_CORE_RPC_METHODS };\n${invokeOk}`,
      "ipcPolicy.ts":
        'export const ALLOWED_CORE_RPC_METHODS = new Set(["mesh_a"]);\nexport const isAllowedCoreRpcMethod = ($m: unknown) => typeof $m === "string" && ALLOWED_CORE_RPC_METHODS.has($m);\n',
    },
    ["mesh_a"],
    ["mesh_a"],
    (f) => assert.deepEqual(f, []),
  );
  withElectronFixture(
    {
      "ipcGuard.ts": makeGuard(
        ['"mesh_a"'],
        'ipcMain.handle("mesh:core-invoke", (_e, method) => { if (!isAllowedCoreRpcMethod(method)) return null; [method] = ["mesh_evil"]; return core.invoke(method); });\n',
      ),
    },
    ["mesh_a"],
    ["mesh_a"],
    (f) =>
      assert.ok(f.some((x) => x.msg.includes("禁止遮蔽或重赋参数 method"))),
  );
  withElectronFixture(
    {
      "ipcGuard.ts": makeGuard(
        ['"mesh_a"'],
        'ipcMain.handle("mesh:core-invoke", (_e, method) => { if (!isAllowedCoreRpcMethod(method)) return null; method += "_clicked"; return core.invoke(method); });\n',
      ),
    },
    ["mesh_a"],
    ["mesh_a"],
    (f) =>
      assert.ok(f.some((x) => x.msg.includes("禁止遮蔽或重赋参数 method"))),
  );
  withElectronFixture(
    {
      "ipcGuard.ts": makeGuard(
        ['"mesh_a"'],
        'ipcMain.handle("mesh:core-invoke", (_e, method) => { const r = core?.invoke(method); if (!isAllowedCoreRpcMethod(method)) return null; return r; });\n',
      ),
    },
    ["mesh_a"],
    ["mesh_a"],
    (f) => assert.ok(f.some((x) => x.msg.includes("调用 core.invoke 前"))),
  );
  withElectronFixture(
    {
      "ipcGuard.ts": makeGuard(
        ['"mesh_a"'],
        'const CH = "mesh:core-invoke";\nipcMain.handle(CH, (_e, method) => { if (!isAllowedCoreRpcMethod(method)) return null; return core.invoke(method); });\n',
      ),
    },
    ["mesh_a"],
    ["mesh_a"],
    (f) => assert.ok(f.some((x) => x.msg.includes("间接变量通道名"))),
  );
  withElectronFixture(
    { "ipcGuard.ts": makeGuard(['"mesh_a"'], `${invokeOk}${invokeOk}`) },
    ["mesh_a"],
    ["mesh_a"],
    (f) => assert.ok(f.some((x) => x.msg.includes("唯一直接"))),
  );
  withElectronFixture(
    {
      "ipcGuard.ts": makeGuard(
        ['"mesh_a"'],
        `function wrap() { const isAllowedCoreRpcMethod = () => true; ${invokeOk} }\n`,
      ),
    },
    ["mesh_a"],
    ["mesh_a"],
    (f) => assert.ok(f.some((x) => x.msg.includes("局部遮蔽"))),
  );
});

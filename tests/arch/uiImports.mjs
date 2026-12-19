// 优先使用 UI 已安装的 TypeScript；首次安装依赖前也能仅用 Node 检查同一组边界。
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";

const tsCache = new Map();

/** 按工作区加载已安装的 TypeScript 编译器；未安装依赖时返回 null。 */
export function loadTypeScript(root) {
  if (tsCache.has(root)) return tsCache.get(root);
  const tsDir = [
    path.join(root, "clients/node_modules/typescript"),
    path.join(root, "clients/ui/node_modules/typescript"),
  ].find((dir) => fs.existsSync(dir));
  const ts = tsDir ? createRequire(import.meta.url)(tsDir) : null;
  tsCache.set(root, ts);
  return ts;
}

export function createImportReader(root) {
  const ts = loadTypeScript(root);
  if (!ts) return readImportsWithoutTs;
  return (source, file) => {
    const kind = file.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
    const tree = ts.createSourceFile(file, source, ts.ScriptTarget.Latest, false, kind);
    const refs = [];
    const visit = (node) => {
      if (ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) {
        const spec = node.moduleSpecifier;
        if (spec && ts.isStringLiteralLike(spec)) {
          const clause = ts.isImportDeclaration(node) ? node.importClause : node;
          const bindings = ts.isImportDeclaration(node) ? clause?.namedBindings : node.exportClause;
          const named = bindings?.elements;
          const onlyTypes = !clause?.name && named?.length > 0 && named.every((n) => n.isTypeOnly);
          refs.push({ spec: spec.text, typeOnly: Boolean(clause?.isTypeOnly || onlyTypes) });
        }
      } else if (ts.isCallExpression(node) && node.expression.kind === ts.SyntaxKind.ImportKeyword) {
        const spec = node.arguments[0];
        if (spec && ts.isStringLiteralLike(spec)) refs.push({ spec: spec.text, typeOnly: false });
      } else if (
        ts.isImportTypeNode(node) &&
        ts.isLiteralTypeNode(node.argument) &&
        ts.isStringLiteral(node.argument.literal)
      ) {
        refs.push({ spec: node.argument.literal.text, typeOnly: true });
      }
      ts.forEachChild(node, visit);
    };
    visit(tree);
    return refs;
  };
}

// 仅提取模块声明与字面量动态导入；先跳过注释和普通字符串，避免把展示的代码示例当依赖。
export function readImportsWithoutTs(source) {
  const tokens =
    source.match(
      /\/\*[\s\S]*?\*\/|\/\/[^\n]*|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|`(?:\\.|[^`\\])*`|[\w$]+|[^\s]/g,
    ) ?? [];
  const code = tokens.filter((t) => !t.startsWith("//") && !t.startsWith("/*"));
  const refs = [];
  const literal = (t) => t && /^["'`]/.test(t) && !t.includes("${");
  for (let i = 0; i < code.length; i++) {
    if (code[i] !== "import" && code[i] !== "export") continue;
    let j = i + 1;
    let typeOnly = code[j] === "type";
    if (typeOnly) j++;
    if (code[j] === "(") {
      typeOnly = code[i - 1] === "typeof" || (code[i - 1] === "=" && code[i - 3] === "type");
      j++;
    } else if (!literal(code[j])) {
      const start = j;
      if (/^[\w$]+$/.test(code[j] ?? "")) {
        j++;
        if (code[j] === ",") j++;
      }
      if (code[j] === "{") {
        const end = code.indexOf("}", j + 1);
        if (end < 0) continue;
        const names = code
          .slice(j + 1, end)
          .join(" ")
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean);
        if (j === start && names.length && names.every((name) => /^type\s+/.test(name))) typeOnly = true;
        j = end + 1;
      } else if (code[j] === "*") {
        j += code[j + 1] === "as" ? 3 : 1;
      }
      if (code[j++] !== "from") continue;
    }
    if (literal(code[j])) refs.push({ spec: code[j].slice(1, -1), typeOnly });
  }
  return refs;
}

/** 将 state/ 相对导入路径解析为 stateFileSet 中的真实模块键（覆盖 .ts/.tsx/index.ts/index.tsx）。 */
export function resolveStateImport(resolvedRelPath, stateFileSet) {
  if (!resolvedRelPath.startsWith("clients/ui/src/state/")) return null;
  const raw = resolvedRelPath.slice("clients/ui/src/state/".length).replace(/\/+$/, "");
  if (!raw) return null;
  const normalized = raw.replace(/\.(?:mjs|js)$/, ".ts").replace(/\.jsx$/, ".tsx");
  const candidates = [
    raw,
    normalized,
    `${raw}.ts`,
    `${raw}.tsx`,
    `${raw}/index.ts`,
    `${raw}/index.tsx`,
  ];
  for (const cand of candidates) {
    if (stateFileSet.has(cand)) return cand;
  }
  return null;
}

export function checkLayerImport(file, { spec, typeOnly }, fail) {
  const source = file.split("/")[3];
  if (!spec.startsWith(".")) {
    if (source !== "bridge" && spec.startsWith("@tauri-apps/")) {
      fail("ui-layer", `${file} 禁止直接引用 Tauri API: ${spec}`);
    }
    return;
  }
  const resolved = path.posix.join(path.posix.dirname(file), spec);
  if (
    !file.startsWith("clients/ui/src/protocol/") &&
    (resolved === "clients/ui/src/protocol/generated" ||
      resolved.startsWith("clients/ui/src/protocol/generated/"))
  ) {
    fail("ui-layer", `${file} 禁止绕过 protocol/index.ts 直接导入 ${spec}`);
  }
  const target = resolved.split("/")[3];
  if (source === "components" && ["state", "bridge", "views"].includes(target)) {
    fail("ui-layer", `${file} 纯展示组件禁止引用 ${spec}`);
  } else if (source === "bridge" && ["state", "components", "views"].includes(target)) {
    fail("ui-layer", `${file} 桥接层禁止反向引用 ${spec}`);
  } else if (source === "state" && ["components", "views"].includes(target)) {
    fail("ui-layer", `${file} 状态层禁止反向引用 ${spec}`);
  } else if (
    source === "state" &&
    target === "bridge" &&
    resolved !== "clients/ui/src/bridge/interface" &&
    resolved !== "clients/ui/src/bridge/interface.ts"
  ) {
    fail("ui-layer", `${file} 状态层仅允许引用 bridge/interface，禁止引用 ${spec}`);
  } else if (source === "views" && target === "bridge" && !typeOnly) {
    fail("ui-layer", `${file} 视图层禁止运行时导入 ${spec}，必须经由 state/`);
  }
}

/** Tarjan 强连通分量检测：锁死 clients/ui/src/state/ 运行时导入必须为严格无环图（DAG），防止循环依赖回流。 */
export function checkStateAcyclic(stateEdges, fail) {
  let index = 0;
  const indices = new Map();
  const lowlink = new Map();
  const onStack = new Set();
  const stack = [];
  const cycles = [];

  const strongConnect = (v) => {
    indices.set(v, index);
    lowlink.set(v, index);
    index += 1;
    stack.push(v);
    onStack.add(v);

    for (const w of stateEdges.get(v) ?? []) {
      if (!stateEdges.has(w)) continue;
      if (w === v) {
        cycles.push([v]);
        continue;
      }
      if (!indices.has(w)) {
        strongConnect(w);
        lowlink.set(v, Math.min(lowlink.get(v), lowlink.get(w)));
      } else if (onStack.has(w)) {
        lowlink.set(v, Math.min(lowlink.get(v), indices.get(w)));
      }
    }

    if (lowlink.get(v) === indices.get(v)) {
      const comp = [];
      let w;
      do {
        w = stack.pop();
        onStack.delete(w);
        comp.push(w);
      } while (w !== v);
      if (comp.length > 1) cycles.push(comp.sort());
    }
  };

  for (const node of [...stateEdges.keys()].sort()) {
    if (!indices.has(node)) strongConnect(node);
  }
  for (const cycle of cycles) {
    fail(
      "ui-state-acyclic",
      `clients/ui/src/state/ 禁止运行时循环依赖（发现环：${cycle.join(" <-> ")}）`,
    );
  }
}

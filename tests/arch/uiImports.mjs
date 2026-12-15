// 优先使用 UI 已安装的 TypeScript；首次安装依赖前也能仅用 Node 检查同一组边界。
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";

export function createImportReader(root) {
  const tsDir = [
    path.join(root, "clients/node_modules/typescript"),
    path.join(root, "clients/ui/node_modules/typescript"),
  ].find((dir) => fs.existsSync(dir));
  if (!tsDir) return readImportsWithoutTs;
  const ts = createRequire(import.meta.url)(tsDir);
  return (source, file) => {
    const tree = ts.createSourceFile(file, source, ts.ScriptTarget.Latest);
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
      } else if (ts.isImportTypeNode(node) && ts.isLiteralTypeNode(node.argument) && ts.isStringLiteral(node.argument.literal)) {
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
  const tokens = source.match(/\/\*[\s\S]*?\*\/|\/\/[^\n]*|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|`(?:\\.|[^`\\])*`|[\w$]+|[^\s]/g) ?? [];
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
        const names = code.slice(j + 1, end).join(" ").split(",").map((s) => s.trim()).filter(Boolean);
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

export function checkLayerImport(file, { spec, typeOnly }, fail) {
  const source = file.split("/")[3];
  if (!spec.startsWith(".")) {
    if (spec.startsWith("@tauri-apps/")) fail("ui-layer", `${file} 禁止直接引用 Tauri API: ${spec}`);
    return;
  }
  const target = path.posix.join(path.posix.dirname(file), spec).split("/")[3];
  if (source === "components" && ["state", "bridge", "views"].includes(target)) {
    fail("ui-layer", `${file} 纯展示组件禁止引用 ${spec}`);
  } else if (source === "state" && ["components", "views"].includes(target)) {
    fail("ui-layer", `${file} 状态层禁止反向引用 ${spec}`);
  } else if (source === "views" && target === "bridge" && !typeOnly) {
    fail("ui-layer", `${file} 视图层禁止运行时导入 ${spec}，必须经由 state/`);
  }
}

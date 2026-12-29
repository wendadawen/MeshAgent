// Electron IPC 白名单防篡改与跨文件注册扫描辅助。

import fs from "node:fs";
import path from "node:path";
import {
  getAccessPropName,
  isScriptFile,
  unwrapExpr,
} from "./frontendHelpers.mjs";

export const DESKTOP_HOST_PRIVATE_CMDS = new Set([
  "mesh_local_hub_node_id",
  "mesh_fetch_html_preview",
  "mesh_notify_clicked",
  "mesh_notify_closed",
  "mesh_window_focused",
  "mesh_window_reset",
]);

const SET_MUTATION_METHODS = new Set(["add", "delete", "clear"]);
const GLOBAL_RECEIVERS = new Set(["globalThis", "window", "self"]);
const BANNED_REFLECT_METHODS = new Set([
  "apply",
  "set",
  "defineProperty",
  "deleteProperty",
  "setPrototypeOf",
]);

export function walkScripts(dir, out = []) {
  if (!fs.existsSync(dir)) return out;
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, e.name);
    if (e.isDirectory()) walkScripts(full, out);
    else if (isScriptFile(e.name)) out.push(full);
  }
  return out;
}

export function isAssignmentOp(ts, kind) {
  return (
    kind >= ts.SyntaxKind.FirstAssignment &&
    kind <= ts.SyntaxKind.LastAssignment
  );
}

function isGlobalObj(ts, node, name) {
  const e = unwrapExpr(ts, node);
  if (!e) return false;
  if (ts.isIdentifier(e) && e.text === name) return true;
  if (ts.isPropertyAccessExpression(e) || ts.isElementAccessExpression(e)) {
    const recv = unwrapExpr(ts, e.expression);
    return Boolean(
      recv &&
      ts.isIdentifier(recv) &&
      GLOBAL_RECEIVERS.has(recv.text) &&
      getAccessPropName(ts, e) === name,
    );
  }
  return false;
}

export function isAllowlistRef(ts, node, aliases, namespaces) {
  const e = unwrapExpr(ts, node);
  if (!e) return false;
  if (ts.isIdentifier(e) && aliases.has(e.text)) return true;
  if (ts.isPropertyAccessExpression(e) || ts.isElementAccessExpression(e)) {
    const recv = unwrapExpr(ts, e.expression);
    return Boolean(
      recv &&
      ts.isIdentifier(recv) &&
      namespaces.has(recv.text) &&
      getAccessPropName(ts, e) === "ALLOWED_CORE_RPC_METHODS",
    );
  }
  return false;
}

export function lhsBindsIdent(ts, node, name) {
  const n = unwrapExpr(ts, node);
  if (!n) return false;
  if (ts.isIdentifier(n)) return n.text === name;
  if (ts.isArrayLiteralExpression(n) || ts.isArrayBindingPattern(n)) {
    return n.elements.some((el) => lhsBindsIdent(ts, el, name));
  }
  if (ts.isObjectLiteralExpression(n)) {
    return n.properties.some((p) => {
      if (ts.isShorthandPropertyAssignment(p)) return p.name.text === name;
      if (ts.isPropertyAssignment(p))
        return lhsBindsIdent(ts, p.initializer, name);
      if (ts.isSpreadAssignment(p))
        return lhsBindsIdent(ts, p.expression, name);
      return false;
    });
  }
  if (ts.isObjectBindingPattern(n))
    return n.elements.some((e) => lhsBindsIdent(ts, e.name, name));
  if (ts.isSpreadElement(n)) return lhsBindsIdent(ts, n.expression, name);
  if (
    ts.isBinaryExpression(n) &&
    n.operatorToken.kind === ts.SyntaxKind.EqualsToken
  ) {
    return lhsBindsIdent(ts, n.left, name);
  }
  if (ts.isBindingElement(n)) return lhsBindsIdent(ts, n.name, name);
  return false;
}

function isLeakParent(ts, p, cur) {
  return (
    ts.isArrowFunction(p) ||
    ts.isConditionalExpression(p) ||
    (ts.isBinaryExpression(p) &&
      p.operatorToken.kind === ts.SyntaxKind.CommaToken) ||
    (ts.isParameter(p) && p.initializer === cur) ||
    ts.isPropertyAssignment(p) ||
    ts.isShorthandPropertyAssignment(p) ||
    ts.isArrayLiteralExpression(p) ||
    ts.isReturnStatement(p) ||
    ts.isSpreadElement(p) ||
    ts.isSpreadAssignment(p)
  );
}

export function scanAllowlistTampering(ts, sf, label, isPolicyFile, fail) {
  const err = (msg) => fail("desktop-ipc-allowlist", `${label} ${msg}`);
  const aliases = new Set(["ALLOWED_CORE_RPC_METHODS"]);
  const namespaces = new Set();
  for (const stmt of sf.statements) {
    if (ts.isImportDeclaration(stmt) && stmt.importClause?.namedBindings) {
      const nb = stmt.importClause.namedBindings;
      if (ts.isNamespaceImport(nb)) {
        namespaces.add(nb.name.text);
      } else if (ts.isNamedImports(nb)) {
        for (const el of nb.elements) {
          if (
            !el.isTypeOnly &&
            (el.propertyName ?? el.name).text === "ALLOWED_CORE_RPC_METHODS"
          ) {
            aliases.add(el.name.text);
          }
        }
      }
    } else if (
      ts.isExportDeclaration(stmt) &&
      !stmt.exportClause &&
      stmt.moduleSpecifier
    ) {
      if (
        ts.isStringLiteralLike(stmt.moduleSpecifier) &&
        /ipcPolicy/.test(stmt.moduleSpecifier.text)
      ) {
        err("禁止裸 export * 重导出 ipcPolicy");
      }
    } else if (
      ts.isExportDeclaration(stmt) &&
      stmt.exportClause &&
      ts.isNamedExports(stmt.exportClause)
    ) {
      for (const el of stmt.exportClause.elements) {
        if (
          (el.propertyName ?? el.name).text === "ALLOWED_CORE_RPC_METHODS" &&
          el.propertyName &&
          el.name.text !== el.propertyName.text
        ) {
          err("禁止重命名导出 ALLOWED_CORE_RPC_METHODS");
        }
      }
    } else if (
      ts.isExportDeclaration(stmt) &&
      stmt.exportClause &&
      ts.isNamespaceExport(stmt.exportClause) &&
      stmt.moduleSpecifier &&
      ts.isStringLiteralLike(stmt.moduleSpecifier) &&
      /ipcPolicy/.test(stmt.moduleSpecifier.text)
    ) {
      err("禁止命名空间重导出 ipcPolicy");
    }
  }
  const visit = (n) => {
    if (
      ts.isCallExpression(n) &&
      n.expression.kind === ts.SyntaxKind.ImportKeyword
    ) {
      const arg = unwrapExpr(ts, n.arguments[0]);
      if (
        !arg ||
        !ts.isStringLiteralLike(arg) ||
        /ipcPolicy|ipcGuard/.test(arg.text)
      ) {
        err("禁止动态 import() 加载或绕过 IPC 策略模块");
      }
    }
    if (ts.isPropertyAccessExpression(n) || ts.isElementAccessExpression(n)) {
      const prop = getAccessPropName(ts, n);
      const recv = unwrapExpr(ts, n.expression);
      if (prop === "__proto__") err("禁止访问或篡改 __proto__");
      if (prop === "prototype" && isGlobalObj(ts, recv, "Set"))
        err("禁止访问或改写 Set.prototype");
      if (prop === "getPrototypeOf" && isGlobalObj(ts, recv, "Object")) {
        err("禁止调用 Object.getPrototypeOf");
      }
      if (
        isGlobalObj(ts, recv, "Reflect") &&
        prop &&
        BANNED_REFLECT_METHODS.has(prop)
      ) {
        err(`禁止调用 Reflect.${prop} 绕过白名单`);
      }
      if (
        prop &&
        SET_MUTATION_METHODS.has(prop) &&
        isAllowlistRef(ts, recv, aliases, namespaces)
      ) {
        err(`禁止调用 ${prop}(...) 变异白名单`);
      }
    }
    if (ts.isBinaryExpression(n) && isAssignmentOp(ts, n.operatorToken.kind)) {
      const lhs = unwrapExpr(ts, n.left);
      if (
        lhs &&
        (ts.isPropertyAccessExpression(lhs) ||
          ts.isElementAccessExpression(lhs)) &&
        isAllowlistRef(ts, lhs.expression, aliases, namespaces)
      ) {
        err(
          `禁止改写 ALLOWED_CORE_RPC_METHODS.${getAccessPropName(ts, lhs) ?? "*"}`,
        );
      }
      if (isAllowlistRef(ts, n.right, aliases, namespaces)) {
        err("禁止将 ALLOWED_CORE_RPC_METHODS 赋值泄漏");
      }
    }
    if (ts.isVariableDeclaration(n) && n.initializer) {
      const init = unwrapExpr(ts, n.initializer);
      if (init && ts.isIdentifier(init) && namespaces.has(init.text)) {
        err("禁止为 ipcPolicy 命名空间创建别名");
      }
      if (isAllowlistRef(ts, n.initializer, aliases, namespaces)) {
        if (ts.isObjectBindingPattern(n.name)) {
          for (const el of n.name.elements) {
            const p = el.propertyName ?? el.name;
            const name =
              ts.isIdentifier(p) || ts.isStringLiteralLike(p) ? p.text : null;
            if (!name || SET_MUTATION_METHODS.has(name)) {
              err("禁止解构 ALLOWED_CORE_RPC_METHODS 的变异方法");
            }
          }
        } else {
          err("禁止为 ALLOWED_CORE_RPC_METHODS 创建别名");
        }
      }
    }
    if (ts.isCallExpression(n) || ts.isNewExpression(n)) {
      for (const arg of n.arguments ?? []) {
        if (isAllowlistRef(ts, arg, aliases, namespaces)) {
          err("禁止将 ALLOWED_CORE_RPC_METHODS 作为参数传入函数");
        }
      }
    }
    if (ts.isIdentifier(n) && aliases.has(n.text)) {
      let cur = n;
      while (
        cur.parent &&
        (ts.isParenthesizedExpression(cur.parent) ||
          ts.isAsExpression(cur.parent) ||
          ts.isSatisfiesExpression(cur.parent) ||
          ts.isNonNullExpression(cur.parent))
      ) {
        cur = cur.parent;
      }
      const p = cur.parent;
      const isTopDecl =
        isPolicyFile &&
        ts.isVariableDeclaration(p) &&
        p.name === cur &&
        p.parent?.parent?.parent === sf;
      const isHasRecv =
        (ts.isPropertyAccessExpression(p) || ts.isElementAccessExpression(p)) &&
        p.expression === cur &&
        getAccessPropName(ts, p) === "has";
      const isSafe =
        isTopDecl ||
        isHasRecv ||
        ts.isImportSpecifier(p) ||
        ts.isExportSpecifier(p);
      if (!isSafe && isLeakParent(ts, p, cur)) {
        err(
          "禁止经箭头/三元/逗号/默认参数/容器或返回值泄漏 ALLOWED_CORE_RPC_METHODS",
        );
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(sf);
}

export function scanOtherFilesForCoreInvoke(ts, allFiles, guardPath, fail) {
  for (const { file, sf } of allFiles) {
    if (file === guardPath) continue;
    const visit = (n) => {
      if (ts.isCallExpression(n) && n.arguments.length >= 1) {
        const ch = unwrapExpr(ts, n.arguments[0]);
        if (
          ch &&
          ts.isStringLiteralLike(ch) &&
          ch.text === "mesh:core-invoke" &&
          path.extname(file) !== ".cjs"
        ) {
          fail(
            "desktop-ipc-allowlist",
            `${path.basename(file)} 禁止跨文件注册 mesh:core-invoke`,
          );
        }
      }
      ts.forEachChild(n, visit);
    };
    visit(sf);
  }
}

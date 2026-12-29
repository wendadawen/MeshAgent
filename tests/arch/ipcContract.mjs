// 桌面端 Electron IPC 白名单契约守卫：解析白名单、校验前置守卫与双向核对 electron.ts / rpc.rs。

import fs from "node:fs";
import path from "node:path";
import { getAccessPropName, unwrapExpr } from "./frontendHelpers.mjs";
import {
  DESKTOP_HOST_PRIVATE_CMDS,
  isAllowlistRef,
  isAssignmentOp,
  lhsBindsIdent,
  scanAllowlistTampering,
  scanOtherFilesForCoreInvoke,
  walkScripts,
} from "./ipcTamper.mjs";

export { DESKTOP_HOST_PRIVATE_CMDS };

const escapeRe = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/** 经 TS AST 仅接受模块顶层 `export const ALLOWED_CORE_RPC_METHODS = new Set([...])`。 */
export function extractAllowedCoreRpcMethods(ts, sf, fail) {
  const err = (msg) => {
    fail("desktop-ipc-allowlist", msg);
    return null;
  };
  const topDecls = [];
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    const isExported = Boolean(
      stmt.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword),
    );
    const isConst = (stmt.declarationList.flags & ts.NodeFlags.Const) !== 0;
    for (const decl of stmt.declarationList.declarations) {
      if (
        ts.isIdentifier(decl.name) &&
        decl.name.text === "ALLOWED_CORE_RPC_METHODS"
      ) {
        topDecls.push({ decl, isExported, isConst });
      }
    }
  }
  if (
    topDecls.length !== 1 ||
    !topDecls[0].isExported ||
    !topDecls[0].isConst ||
    !topDecls[0].decl.initializer
  ) {
    return err(
      "ALLOWED_CORE_RPC_METHODS 必须是模块顶层唯一 export const 静态声明",
    );
  }
  const init = unwrapExpr(ts, topDecls[0].decl.initializer);
  if (
    !init ||
    !ts.isNewExpression(init) ||
    !ts.isIdentifier(init.expression) ||
    init.expression.text !== "Set" ||
    init.arguments?.length !== 1
  ) {
    return err("ALLOWED_CORE_RPC_METHODS 必须是 new Set([...]) 静态字面量");
  }
  const arr = unwrapExpr(ts, init.arguments[0]);
  if (!arr || !ts.isArrayLiteralExpression(arr)) {
    return err("ALLOWED_CORE_RPC_METHODS 参数必须是静态数组字面量");
  }
  const out = new Set();
  for (const el of arr.elements) {
    const item = unwrapExpr(ts, el);
    if (
      !item ||
      (!ts.isStringLiteral(item) &&
        !ts.isNoSubstitutionTemplateLiteral(item)) ||
      !/^mesh_[a-z0-9_]+$/.test(item.text)
    ) {
      return err("ALLOWED_CORE_RPC_METHODS 仅允许静态 mesh_* 字符串字面量");
    }
    if (out.has(item.text)) {
      fail(
        "desktop-ipc-allowlist",
        `ALLOWED_CORE_RPC_METHODS 存在重复项 ${item.text}`,
      );
    }
    out.add(item.text);
  }
  return out;
}

function resolveGuardPolicyFile(root, guardPath, ts, sf) {
  const aliases = new Set(["ALLOWED_CORE_RPC_METHODS"]);
  const hasTopLevel = sf.statements.some(
    (s) =>
      ts.isVariableStatement(s) &&
      s.declarationList.declarations.some(
        (d) =>
          ts.isIdentifier(d.name) && d.name.text === "ALLOWED_CORE_RPC_METHODS",
      ),
  );
  if (hasTopLevel) return { filePath: guardPath, sf, aliases };
  const electronRoot = path.resolve(root, "clients/desktop/electron");
  for (const stmt of sf.statements) {
    if (
      !ts.isImportDeclaration(stmt) ||
      !stmt.importClause?.namedBindings ||
      !ts.isNamedImports(stmt.importClause.namedBindings) ||
      !ts.isStringLiteralLike(stmt.moduleSpecifier)
    ) {
      continue;
    }
    const hit = stmt.importClause.namedBindings.elements.find(
      (el) =>
        !el.isTypeOnly &&
        (el.propertyName ?? el.name).text === "ALLOWED_CORE_RPC_METHODS",
    );
    if (!hit) continue;
    aliases.add(hit.name.text);
    const spec = stmt.moduleSpecifier.text;
    if (!spec.startsWith(".")) return null;
    const resolvedBase = path.resolve(
      path.dirname(guardPath),
      spec.replace(/\.js$/, ".ts"),
    );
    return resolvedBase.startsWith(`${electronRoot}${path.sep}`) &&
      fs.existsSync(resolvedBase)
      ? { filePath: resolvedBase, sf: null, aliases }
      : null;
  }
  return null;
}

const isTerminatingStmt = (ts, s) =>
  Boolean(
    s &&
    (ts.isReturnStatement(s) ||
      ts.isThrowStatement(s) ||
      (ts.isBlock(s) &&
        s.statements.length > 0 &&
        isTerminatingStmt(ts, s.statements[s.statements.length - 1]))),
  );

function isNegatedAllowCall(ts, expr, methodParam, guardAliases) {
  const e = unwrapExpr(ts, expr);
  if (
    !e ||
    !ts.isPrefixUnaryExpression(e) ||
    e.operator !== ts.SyntaxKind.ExclamationToken
  ) {
    return false;
  }
  const call = unwrapExpr(ts, e.operand);
  if (!call || !ts.isCallExpression(call) || call.arguments.length !== 1)
    return false;
  const arg = unwrapExpr(ts, call.arguments[0]);
  if (!arg || !ts.isIdentifier(arg) || arg.text !== methodParam) return false;
  const callee = unwrapExpr(ts, call.expression);
  if (
    callee &&
    ts.isIdentifier(callee) &&
    callee.text === "isAllowedCoreRpcMethod"
  )
    return true;
  return Boolean(
    callee &&
    (ts.isPropertyAccessExpression(callee) ||
      ts.isElementAccessExpression(callee)) &&
    getAccessPropName(ts, callee) === "has" &&
    isAllowlistRef(ts, callee.expression, guardAliases, new Set()),
  );
}

function hasLocalShadow(ts, guardSf, isSameFile, guardAliases) {
  const names = new Set([...guardAliases, "isAllowedCoreRpcMethod"]);
  let shadowed = false;
  const visit = (n) => {
    if (shadowed) return;
    if (
      ts.isFunctionDeclaration(n) &&
      n.name &&
      names.has(n.name.text) &&
      !(isSameFile && n.parent === guardSf)
    ) {
      shadowed = true;
    } else if (
      ts.isVariableDeclaration(n) &&
      ts.isIdentifier(n.name) &&
      names.has(n.name.text) &&
      !(isSameFile && n.parent?.parent?.parent === guardSf)
    ) {
      shadowed = true;
    } else if (
      ts.isParameter(n) &&
      ts.isIdentifier(n.name) &&
      names.has(n.name.text)
    ) {
      shadowed = true;
    }
    ts.forEachChild(n, visit);
  };
  visit(guardSf);
  return shadowed;
}

function isInsideTrustedWrapper(ts, callNode, prop) {
  const wrapperName =
    prop === "on" ? "trustedOn" : prop === "handle" ? "trustedHandle" : null;
  if (!wrapperName) return false;
  let cur = callNode.parent;
  while (cur) {
    const ch = unwrapExpr(ts, callNode.arguments[0]);
    if (
      ts.isVariableDeclaration(cur) &&
      ts.isIdentifier(cur.name) &&
      cur.name.text === wrapperName &&
      cur.initializer &&
      (ts.isArrowFunction(cur.initializer) ||
        ts.isFunctionExpression(cur.initializer)) &&
      ts.isIdentifier(cur.initializer.parameters[0]?.name) &&
      ch &&
      ts.isIdentifier(ch) &&
      ch.text === cur.initializer.parameters[0].name.text
    ) {
      return true;
    }
    cur = cur.parent;
  }
  return false;
}

function verifyAllowHelper(ts, targetSf, fail) {
  let helper = targetSf.statements.find(
    (s) =>
      ts.isFunctionDeclaration(s) && s.name?.text === "isAllowedCoreRpcMethod",
  );
  if (!helper) {
    for (const s of targetSf.statements) {
      if (!ts.isVariableStatement(s)) continue;
      for (const d of s.declarationList.declarations) {
        if (
          ts.isIdentifier(d.name) &&
          d.name.text === "isAllowedCoreRpcMethod" &&
          d.initializer
        ) {
          const init = unwrapExpr(ts, d.initializer);
          if (
            init &&
            (ts.isArrowFunction(init) || ts.isFunctionExpression(init))
          )
            helper = init;
        }
      }
    }
  }
  if (!helper) {
    fail(
      "desktop-ipc-allowlist",
      "策略模块必须直接声明导出 isAllowedCoreRpcMethod（禁止缺失或转发重导出伪造）",
    );
    return;
  }
  const hp = helper.parameters[0]?.name;
  const body = helper.body;
  const expr =
    body && ts.isBlock(body)
      ? body.statements.length === 1 && ts.isReturnStatement(body.statements[0])
        ? body.statements[0].expression
        : null
      : body;
  const exprText = expr?.getText(targetSf)?.trim() ?? "";
  const ep = hp && ts.isIdentifier(hp) ? escapeRe(hp.text) : null;
  const re = ep
    ? new RegExp(
        `^typeof\\s+${ep}\\s*===\\s*["']string["']\\s*&&\\s*ALLOWED_CORE_RPC_METHODS\\.has\\(\\s*${ep}\\s*\\)$`,
      )
    : null;
  if (!re || !re.test(exprText)) {
    fail(
      "desktop-ipc-allowlist",
      "isAllowedCoreRpcMethod 必须严格返回 typeof m === 'string' && ALLOWED_CORE_RPC_METHODS.has(m)",
    );
  }
}

function verifyCoreInvokeEnforcesAllowlist(
  ts,
  guardPath,
  guardSf,
  targetPath,
  targetSf,
  guardAliases,
  fail,
) {
  const err = (msg) => fail("desktop-ipc-allowlist", msg);
  const isSameFile = guardPath === targetPath;
  if (!isSameFile) {
    for (const stmt of guardSf.statements) {
      if (
        !ts.isImportDeclaration(stmt) ||
        !stmt.importClause?.namedBindings ||
        !ts.isNamedImports(stmt.importClause.namedBindings) ||
        !ts.isStringLiteralLike(stmt.moduleSpecifier)
      ) {
        continue;
      }
      for (const el of stmt.importClause.namedBindings.elements) {
        const orig = (el.propertyName ?? el.name).text;
        if (
          orig === "ALLOWED_CORE_RPC_METHODS" ||
          orig === "isAllowedCoreRpcMethod"
        ) {
          const resolved = path.resolve(
            path.dirname(guardPath),
            stmt.moduleSpecifier.text.replace(/\.js$/, ".ts"),
          );
          if (resolved !== targetPath) {
            return err(
              `ipcGuard.ts 的 ${orig} 必须直接来自 ${path.basename(targetPath)}`,
            );
          }
        }
      }
    }
  }
  if (hasLocalShadow(ts, guardSf, isSameFile, guardAliases)) {
    return err(
      "ipcGuard.ts 禁止局部遮蔽 isAllowedCoreRpcMethod 或 ALLOWED_CORE_RPC_METHODS",
    );
  }
  const fnDecls = new Map();
  const collectDecls = (n) => {
    if (ts.isFunctionDeclaration(n) && n.name) fnDecls.set(n.name.text, n);
    ts.forEachChild(n, collectDecls);
  };
  collectDecls(guardSf);
  const coreHandles = [];
  const visit = (n) => {
    if (ts.isCallExpression(n) && n.arguments.length >= 2) {
      const ch = unwrapExpr(ts, n.arguments[0]);
      const callee = unwrapExpr(ts, n.expression);
      const recv =
        callee &&
        (ts.isPropertyAccessExpression(callee) ||
          ts.isElementAccessExpression(callee))
          ? unwrapExpr(ts, callee.expression)
          : null;
      const prop = callee ? getAccessPropName(ts, callee) : null;
      const isIpcHandle = Boolean(
        recv &&
        ts.isIdentifier(recv) &&
        recv.text === "ipcMain" &&
        ["handle", "handleOnce", "on"].includes(prop),
      );
      const isTrusted = Boolean(
        callee &&
        ts.isIdentifier(callee) &&
        (callee.text === "trustedHandle" || callee.text === "trustedOn"),
      );
      if (
        (isIpcHandle || isTrusted) &&
        ch &&
        ts.isStringLiteralLike(ch) &&
        ch.text === "mesh:core-invoke"
      ) {
        coreHandles.push({
          isDirect: isIpcHandle && prop === "handle",
          fnArg: unwrapExpr(ts, n.arguments[1]),
        });
      }
      if (
        (isIpcHandle &&
          ch &&
          !ts.isStringLiteralLike(ch) &&
          !isInsideTrustedWrapper(ts, n, prop)) ||
        (isTrusted && (!ch || !ts.isStringLiteralLike(ch)))
      ) {
        err(
          "ipcMain.handle/on 与 trustedHandle/trustedOn 禁止使用间接变量通道名注册处理器",
        );
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(guardSf);
  if (coreHandles.length !== 1 || !coreHandles[0].isDirect) {
    return err(
      'ipcGuard.ts 必须仅通过唯一直接的 ipcMain.handle("mesh:core-invoke", ...) 注册核心 RPC',
    );
  }
  const fnArg = coreHandles[0].fnArg;
  const handler =
    fnArg && (ts.isArrowFunction(fnArg) || ts.isFunctionExpression(fnArg))
      ? fnArg
      : fnArg && ts.isIdentifier(fnArg)
        ? fnDecls.get(fnArg.text)
        : null;
  if (
    !handler ||
    !handler.body ||
    !ts.isBlock(handler.body) ||
    handler.parameters.length < 2
  ) {
    return err(
      "mesh:core-invoke 处理器必须是带 (event, method, ...) 参数绑定的函数体",
    );
  }
  const [p0, p1] = handler.parameters;
  if (!ts.isIdentifier(p0.name) || !ts.isIdentifier(p1.name)) {
    return err("mesh:core-invoke 处理器前两参数必须是具名标识符");
  }
  const methodParam = p1.name.text;
  let methodMutated = false;
  const chkMut = (n) => {
    if (ts.isVariableDeclaration(n) && lhsBindsIdent(ts, n.name, methodParam))
      methodMutated = true;
    if (
      ts.isBinaryExpression(n) &&
      isAssignmentOp(ts, n.operatorToken.kind) &&
      lhsBindsIdent(ts, n.left, methodParam)
    ) {
      methodMutated = true;
    }
    if (
      (ts.isPrefixUnaryExpression(n) || ts.isPostfixUnaryExpression(n)) &&
      [ts.SyntaxKind.PlusPlusToken, ts.SyntaxKind.MinusMinusToken].includes(
        n.operator,
      ) &&
      lhsBindsIdent(ts, n.operand, methodParam)
    ) {
      methodMutated = true;
    }
    if (
      (ts.isForOfStatement(n) || ts.isForInStatement(n)) &&
      lhsBindsIdent(ts, n.initializer, methodParam)
    ) {
      methodMutated = true;
    }
    ts.forEachChild(n, chkMut);
  };
  chkMut(handler.body);
  if (methodMutated)
    return err(`mesh:core-invoke 禁止遮蔽或重赋参数 ${methodParam}`);
  const stmts = handler.body.statements;
  const guardIdx = stmts.findIndex(
    (s) =>
      ts.isIfStatement(s) &&
      isNegatedAllowCall(ts, s.expression, methodParam, guardAliases) &&
      isTerminatingStmt(ts, s.thenStatement),
  );
  const invokeIdx = stmts.findIndex((s) =>
    /\b(?:core\s*\??\.\s*invoke|getCore)\b/.test(s.getText(guardSf)),
  );
  if (guardIdx < 0 || (invokeIdx >= 0 && guardIdx >= invokeIdx)) {
    return err(
      "mesh:core-invoke 必须在调用 core.invoke 前用 if (!isAllowedCoreRpcMethod(method)) return/throw 拦截",
    );
  }
  verifyAllowHelper(ts, targetSf, fail);
}

/** 双向核对桌面端 Electron 白名单（含全目录防变异与处理器前置守卫）、`electron.ts` 与 `rpc.rs`。 */
export function checkDesktopIpcAllowlist(
  root,
  ts,
  parseTs,
  electronInvoked,
  coreCmds,
  mobileOnlyCmds,
  fail,
) {
  const err = (msg) => fail("desktop-ipc-allowlist", msg);
  const electronDir = path.join(root, "clients/desktop/electron");
  const guardPath = path.join(electronDir, "ipcGuard.ts");
  if (!fs.existsSync(guardPath))
    return err("缺少 clients/desktop/electron/ipcGuard.ts");
  const guardSf = parseTs(
    ts,
    "ipcGuard.ts",
    fs.readFileSync(guardPath, "utf8"),
  );
  const target = resolveGuardPolicyFile(root, guardPath, ts, guardSf);
  if (!target) {
    return err(
      "ipcGuard.ts 必须顶层声明或从同目录策略模块导入 ALLOWED_CORE_RPC_METHODS",
    );
  }
  const targetSf =
    target.sf ??
    parseTs(
      ts,
      path.basename(target.filePath),
      fs.readFileSync(target.filePath, "utf8"),
    );
  const allowed = extractAllowedCoreRpcMethods(ts, targetSf, fail);
  if (!allowed) return;
  const allFiles = walkScripts(electronDir).map((file) => ({
    file,
    sf:
      file === guardPath
        ? guardSf
        : file === target.filePath
          ? targetSf
          : parseTs(ts, path.basename(file), fs.readFileSync(file, "utf8")),
  }));
  for (const { file, sf } of allFiles) {
    scanAllowlistTampering(
      ts,
      sf,
      path.basename(file),
      file === target.filePath,
      fail,
    );
  }
  scanOtherFilesForCoreInvoke(ts, allFiles, guardPath, fail);
  verifyCoreInvokeEnforcesAllowlist(
    ts,
    guardPath,
    guardSf,
    target.filePath,
    targetSf,
    target.aliases,
    fail,
  );
  for (const cmd of electronInvoked) {
    if (DESKTOP_HOST_PRIVATE_CMDS.has(cmd))
      err(`electron.ts 禁止调用宿主内部私有回调 ${cmd}`);
    else if (!allowed.has(cmd)) {
      err(
        `${path.basename(target.filePath)} ALLOWED_CORE_RPC_METHODS 缺少 ${cmd}`,
      );
    }
  }
  for (const cmd of allowed) {
    if (DESKTOP_HOST_PRIVATE_CMDS.has(cmd)) {
      err(`ALLOWED_CORE_RPC_METHODS 禁止放行宿主内部私有回调 ${cmd}`);
    } else if (mobileOnlyCmds.has(cmd)) {
      err(`ALLOWED_CORE_RPC_METHODS 禁止放行移动端专属命令 ${cmd}`);
    } else if (!electronInvoked.has(cmd)) {
      err(`ALLOWED_CORE_RPC_METHODS 存在 electron.ts 未调用的多余命令 ${cmd}`);
    }
    if (!coreCmds.has(cmd)) {
      err(`ALLOWED_CORE_RPC_METHODS 引用了 rpc.rs 不存在的命令 ${cmd}`);
    }
  }
}

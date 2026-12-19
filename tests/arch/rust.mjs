// Rust 词法剥离、Cargo TOML 轻量解析、Rust 生产代码卫生与 server 三层依赖校验。

/** 跳过 Rust 注释、字符串、原始字符串与字符字面量，返回跳过后的下标（未命中返回 -1）。 */
export function skipRustTriviaOrLiteral(src, i) {
  const ch = src[i];
  const next = src[i + 1];
  const prevIsIdent = i > 0 && /[A-Za-z0-9_]/.test(src[i - 1]);
  if (ch === "/" && next === "/") {
    const nl = src.indexOf("\n", i + 2);
    return nl === -1 ? src.length : nl + 1;
  }
  if (ch === "/" && next === "*") {
    let depth = 1;
    let p = i + 2;
    while (p < src.length && depth > 0) {
      if (src[p] === "/" && src[p + 1] === "*") {
        depth += 1;
        p += 2;
      } else if (src[p] === "*" && src[p + 1] === "/") {
        depth -= 1;
        p += 2;
      } else {
        p += 1;
      }
    }
    return p;
  }
  // 原始字符串：r"...", r#"..."#, br#"..."#, cr#"..."#
  if (!prevIsIdent) {
    let rawStart = -1;
    if (ch === "r") rawStart = i + 1;
    else if ((ch === "b" || ch === "c") && next === "r") rawStart = i + 2;
    if (rawStart !== -1 && (src[rawStart] === '"' || src[rawStart] === "#")) {
      let p = rawStart;
      while (src[p] === "#") p += 1;
      if (src[p] === '"') {
        const hashes = p - rawStart;
        const closeToken = `"${"#".repeat(hashes)}`;
        const end = src.indexOf(closeToken, p + 1);
        return end === -1 ? src.length : end + closeToken.length;
      }
    }
  }
  // 普通/字节/C 字符串："...", b"...", c"..."
  let strStart = -1;
  if (ch === '"') strStart = i;
  else if (!prevIsIdent && (ch === "b" || ch === "c") && next === '"') strStart = i + 1;
  if (strStart !== -1) {
    let p = strStart + 1;
    while (p < src.length) {
      if (src[p] === "\\") {
        p += 2;
      } else if (src[p] === '"') {
        return p + 1;
      } else {
        p += 1;
      }
    }
    return src.length;
  }
  // 字符/字节字面量：'a', '\n', '\'', b'x'（不误吞生命周期 'a）
  let charStart = -1;
  if (ch === "'") charStart = i;
  else if (!prevIsIdent && ch === "b" && next === "'") charStart = i + 1;
  if (charStart !== -1) {
    if (src[charStart + 1] === "\\") {
      let p = charStart + 3;
      while (p < src.length && src[p] !== "'" && src[p] !== "\n") {
        p += src[p] === "\\" ? 2 : 1;
      }
      if (src[p] === "'") return p + 1;
    } else if (
      src[charStart + 1] &&
      src[charStart + 1] !== "\n" &&
      src[charStart + 1] !== "'" &&
      src[charStart + 2] === "'"
    ) {
      return charStart + 3;
    }
  }
  return -1;
}

function skipWsAndComments(src, i) {
  let p = i;
  while (p < src.length) {
    if (/\s/.test(src[p])) {
      p += 1;
      continue;
    }
    if ((src[p] === "/" && src[p + 1] === "/") || (src[p] === "/" && src[p + 1] === "*")) {
      p = skipRustTriviaOrLiteral(src, p);
      continue;
    }
    break;
  }
  return p;
}

/** 将 Rust 注释与字符串/字符字面量剥离为等换行占位，防止 `"/*"` 吞代码或字面量误报。 */
export function stripRustTriviaAndLiterals(src) {
  let out = "";
  let i = 0;
  while (i < src.length) {
    const skipped = skipRustTriviaOrLiteral(src, i);
    if (skipped !== -1) {
      const seg = src.slice(i, skipped);
      const newlines = seg.replace(/[^\n]/g, "");
      if (src[i] === "/" && (src[i + 1] === "/" || src[i + 1] === "*")) {
        out += newlines || " ";
      } else if (src[i] === "'" || (src[i] === "b" && src[i + 1] === "'")) {
        out += `' '${newlines}`;
      } else {
        out += `""${newlines}`;
      }
      i = skipped;
      continue;
    }
    out += src[i];
    i += 1;
  }
  return out;
}

/**
 * 精准剥离 Rust 文件中的 `#[cfg(test)] mod xxx;` 与 `#[cfg(test)] mod xxx { ... }`，
 * 保留其后的全部生产代码（绝不截断，也不误吞顶层 `#[cfg(test)] use ...;`）。
 */
export function stripRustTestSection(content) {
  let out = "";
  let i = 0;
  while (i < content.length) {
    const skipped = skipRustTriviaOrLiteral(content, i);
    if (skipped !== -1) {
      out += content.slice(i, skipped);
      i = skipped;
      continue;
    }
    if (content[i] === "#" && content[i + 1] === "[") {
      const cfgMatch = content.slice(i).match(/^#\[\s*cfg\s*\(\s*test\s*\)\s*\]/);
      if (cfgMatch) {
        let p = skipWsAndComments(content, i + cfgMatch[0].length);
        // 跳过夹在 #[cfg(test)] 与 mod 之间的其他外部属性（如 #[allow(...)]、#[path = "..."]）
        while (content[p] === "#" && content[p + 1] === "[") {
          let bDepth = 1;
          p += 2;
          while (p < content.length && bDepth > 0) {
            const lit = skipRustTriviaOrLiteral(content, p);
            if (lit !== -1) {
              p = lit;
              continue;
            }
            if (content[p] === "[") bDepth += 1;
            else if (content[p] === "]") bDepth -= 1;
            p += 1;
          }
          p = skipWsAndComments(content, p);
        }
        const modMatch = content
          .slice(p)
          .match(/^(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\b/);
        if (modMatch) {
          p = skipWsAndComments(content, p + modMatch[0].length);
          if (content[p] === ";") {
            const end = p + 1;
            out += content.slice(i, end).replace(/[^\n]/g, "");
            i = end;
            continue;
          }
          if (content[p] === "{") {
            let depth = 1;
            p += 1;
            while (p < content.length && depth > 0) {
              const lit = skipRustTriviaOrLiteral(content, p);
              if (lit !== -1) {
                p = lit;
                continue;
              }
              if (content[p] === "{") depth += 1;
              else if (content[p] === "}") depth -= 1;
              p += 1;
            }
            out += content.slice(i, p).replace(/[^\n]/g, "");
            i = p;
            continue;
          }
        }
      }
    }
    out += content[i];
    i += 1;
  }
  return out;
}

/** 检查单份 Rust 生产源码的卫生红线。 */
export function checkRustHygieneSource(raw, relPath, fail) {
  const prod = stripRustTestSection(raw);
  const code = stripRustTriviaAndLiterals(prod);
  if (/\.unwrap\s*\(/.test(code)) {
    fail("rust-no-unwrap", `${relPath} 生产代码禁止使用 .unwrap()`);
  }
  if (/\.expect\s*\(/.test(code)) {
    fail("rust-no-expect", `${relPath} 生产代码禁止使用 .expect()`);
  }
  if (/\bpanic!\s*\(/.test(code)) {
    fail("rust-no-panic", `${relPath} 生产代码禁止使用 panic!()`);
  }
  if (/\b(?:todo!|unimplemented!|dbg!)\s*\(/.test(code)) {
    fail("rust-no-todo", `${relPath} 生产代码禁止使用 todo!()/unimplemented!()/dbg!()`);
  }
  if (/(?<!r#)\bunsafe\s*(?:\{|(?:(?:const|async|auto)\s+)*(?:extern\b|fn\b|impl\b|trait\b))/.test(code)) {
    fail("rust-no-unsafe", `${relPath} 生产代码禁止使用 unsafe`);
  }
  // 统一拦截外部/内部属性的 #[allow(...)] / #![allow(...)] / #[expect(...)] / #![expect(...)]
  let flaggedTooMany = false;
  let flaggedLintBypass = false;
  for (const m of code.matchAll(/#!?\[[^\]]*\b(?:allow|expect)\s*\(([^)]*)\)/g)) {
    const args = m[1];
    if (!flaggedTooMany && /\btoo_many_arguments\b/.test(args)) {
      flaggedTooMany = true;
      fail(
        "rust-no-too-many-args",
        `${relPath} 生产代码禁止使用 allow/expect(clippy::too_many_arguments)，请收敛为参数结构体`,
      );
    }
    if (!flaggedLintBypass && /\bclippy::(?:unwrap_used|expect_used|panic|all)\b/.test(args)) {
      flaggedLintBypass = true;
      fail(
        "rust-no-lint-bypass",
        `${relPath} 生产代码禁止通过 allow/expect 绕过 clippy::unwrap_used/expect_used/panic/all`,
      );
    }
  }
}

/** 将 Rust 分组 use 语句（如 `use crate::{storage, sessions::{self, Foo}};`）递归展开为扁平路径列表。 */
export function expandRustUseStatements(code) {
  const expanded = [];
  const expandTree = (prefix, tree) => {
    const clean = tree.trim().replace(/^::/, "");
    if (!clean) return;
    // 按顶层逗号拆分同级项
    const items = [];
    let depth = 0;
    let start = 0;
    for (let i = 0; i < clean.length; i += 1) {
      if (clean[i] === "{") depth += 1;
      else if (clean[i] === "}") depth -= 1;
      else if (clean[i] === "," && depth === 0) {
        items.push(clean.slice(start, i).trim());
        start = i + 1;
      }
    }
    items.push(clean.slice(start).trim());
    for (const item of items) {
      if (!item) continue;
      const braceIdx = item.indexOf("{");
      if (braceIdx !== -1 && item.endsWith("}")) {
        const head = item.slice(0, braceIdx).trim().replace(/::$/, "");
        const nextPrefix = head ? (prefix ? `${prefix}::${head}` : head) : prefix;
        expandTree(nextPrefix, item.slice(braceIdx + 1, -1));
      } else {
        const base = item.replace(/\s+as\s+[A-Za-z0-9_]+$/, "").trim();
        expanded.push(prefix ? `${prefix}::${base}` : base);
      }
    }
  };

  const useRe = /(?<!r#)\buse\s+/g;
  let m;
  while ((m = useRe.exec(code)) !== null) {
    let i = m.index + m[0].length;
    let depth = 0;
    while (i < code.length) {
      if (code[i] === "{") depth += 1;
      else if (code[i] === "}") depth -= 1;
      else if (code[i] === ";" && depth === 0) break;
      i += 1;
    }
    if (i >= code.length) break;
    expandTree("", code.slice(m.index + m[0].length, i));
    useRe.lastIndex = i + 1;
  }
  return expanded;
}

/** 校验单份 crates/server/src Rust 源码是否越层引用禁止模块或绕过 Store 调用 sqlx。 */
export function checkServerLayerSource(raw, relPath, rule, fail) {
  const code = stripRustTriviaAndLiterals(stripRustTestSection(raw));
  const usePaths = expandRustUseStatements(code);
  const checkText = `${code}\n${usePaths.join("\n")}`;
  for (const modName of rule.forbidModules) {
    const re = new RegExp(`(?:\\bcrate|\\bsuper|\\bmesh_server)::${modName}\\b`);
    if (re.test(checkText)) {
      fail("server-layer", `${relPath} 违反规则：${rule.desc}（命中 ${modName}）`);
    }
  }
  if (rule.forbidSqlx && (/\bsqlx::/.test(code) || usePaths.some((p) => /^sqlx(?:::|$)/.test(p)))) {
    fail("server-layer", `${relPath} 违反规则：${rule.desc}（命中 sqlx）`);
  }
}

// ---------- 轻量 TOML 解析器（覆盖表头、点分键、内联表、数组与基本字面量） ----------

function skipTomlWsAndComments(src, i) {
  let p = i;
  while (p < src.length) {
    if (/\s/.test(src[p])) {
      p += 1;
    } else if (src[p] === "#") {
      const nl = src.indexOf("\n", p + 1);
      p = nl === -1 ? src.length : nl + 1;
    } else {
      break;
    }
  }
  return p;
}

function readTomlString(src, i) {
  const q = src[i];
  const triple = src[i + 1] === q && src[i + 2] === q;
  if (triple) {
    let p = i + 3;
    let val = "";
    while (p < src.length) {
      if (q === '"' && src[p] === "\\") {
        val += src[p + 1] ?? "";
        p += 2;
      } else if (src[p] === q && src[p + 1] === q && src[p + 2] === q) {
        return { value: val, next: p + 3 };
      } else {
        val += src[p];
        p += 1;
      }
    }
    return { value: val, next: src.length };
  }
  let p = i + 1;
  let val = "";
  while (p < src.length) {
    if (q === '"' && src[p] === "\\") {
      val += src[p + 1] ?? "";
      p += 2;
    } else if (src[p] === q) {
      return { value: val, next: p + 1 };
    } else {
      val += src[p];
      p += 1;
    }
  }
  return { value: val, next: src.length };
}

function readTomlKeyPath(src, i, stopChars) {
  const segs = [];
  let p = i;
  while (p < src.length) {
    while (p < src.length && (src[p] === " " || src[p] === "\t")) p += 1;
    if (src[p] === '"' || src[p] === "'") {
      const res = readTomlString(src, p);
      segs.push(res.value);
      p = res.next;
    } else {
      const start = p;
      while (p < src.length && /[A-Za-z0-9_-]/.test(src[p])) p += 1;
      if (p === start) break;
      segs.push(src.slice(start, p));
    }
    while (p < src.length && (src[p] === " " || src[p] === "\t")) p += 1;
    if (src[p] === ".") {
      p += 1;
      continue;
    }
    if (stopChars.includes(src[p])) break;
    break;
  }
  return { segs, next: p };
}

function setTomlPath(target, segs, value) {
  let cur = target;
  for (let i = 0; i < segs.length - 1; i += 1) {
    const k = segs[i];
    if (typeof cur[k] !== "object" || cur[k] === null || Array.isArray(cur[k])) {
      cur[k] = Object.create(null);
    }
    cur = cur[k];
  }
  const last = segs[segs.length - 1];
  if (
    typeof value === "object" &&
    value !== null &&
    !Array.isArray(value) &&
    typeof cur[last] === "object" &&
    cur[last] !== null &&
    !Array.isArray(cur[last])
  ) {
    Object.assign(cur[last], value);
  } else {
    cur[last] = value;
  }
}

function readTomlValue(src, i) {
  let p = skipTomlWsAndComments(src, i);
  const ch = src[p];
  if (ch === '"' || ch === "'") return readTomlString(src, p);
  if (ch === "{") {
    const obj = Object.create(null);
    p += 1;
    while (p < src.length) {
      p = skipTomlWsAndComments(src, p);
      if (src[p] === "}") return { value: obj, next: p + 1 };
      const key = readTomlKeyPath(src, p, ["="]);
      p = skipTomlWsAndComments(src, key.next);
      if (src[p] !== "=") break;
      const val = readTomlValue(src, p + 1);
      if (key.segs.length > 0) setTomlPath(obj, key.segs, val.value);
      p = skipTomlWsAndComments(src, val.next);
      if (src[p] === ",") p += 1;
    }
    return { value: obj, next: p };
  }
  if (ch === "[") {
    const arr = [];
    p += 1;
    while (p < src.length) {
      p = skipTomlWsAndComments(src, p);
      if (src[p] === "]") return { value: arr, next: p + 1 };
      const val = readTomlValue(src, p);
      arr.push(val.value);
      p = skipTomlWsAndComments(src, val.next);
      if (src[p] === ",") p += 1;
    }
    return { value: arr, next: p };
  }
  const start = p;
  while (p < src.length && !/[\r\n#,\}\]]/.test(src[p])) p += 1;
  const raw = src.slice(start, p).trim();
  if (raw === "true") return { value: true, next: p };
  if (raw === "false") return { value: false, next: p };
  return { value: raw, next: p };
}

/** 轻量解析 Cargo.toml 为嵌套对象，支持表头、点分键、内联表与数组。 */
export function parseToml(src) {
  const root = Object.create(null);
  let curTable = root;
  let p = 0;
  while (p < src.length) {
    p = skipTomlWsAndComments(src, p);
    if (p >= src.length) break;
    if (src[p] === "[") {
      const isArrayTable = src[p + 1] === "[";
      p += isArrayTable ? 2 : 1;
      const key = readTomlKeyPath(src, p, ["]"]);
      p = key.next;
      if (src[p] === "]") p += 1;
      if (isArrayTable && src[p] === "]") p += 1;
      let target = root;
      for (const seg of key.segs) {
        if (typeof target[seg] !== "object" || target[seg] === null || Array.isArray(target[seg])) {
          target[seg] = Object.create(null);
        }
        target = target[seg];
      }
      curTable = target;
      continue;
    }
    const key = readTomlKeyPath(src, p, ["="]);
    p = key.next;
    while (p < src.length && (src[p] === " " || src[p] === "\t")) p += 1;
    if (src[p] !== "=") {
      const nl = src.indexOf("\n", p);
      p = nl === -1 ? src.length : nl + 1;
      continue;
    }
    const val = readTomlValue(src, p + 1);
    if (key.segs.length > 0) setTomlPath(curTable, key.segs, val.value);
    p = val.next;
  }
  return root;
}

/** 从 Cargo.toml 提取全部内部 `mesh-*` 真实包名依赖（覆盖别名 package、点分键、子表头、内联表与 target 依赖）。 */
export function parseCargoMeshDependencies(tomlText) {
  const doc = parseToml(tomlText);
  const depMaps = [];
  const collectSections = (container) => {
    if (!container || typeof container !== "object") return;
    for (const sec of ["dependencies", "dev-dependencies", "build-dependencies"]) {
      if (container[sec] && typeof container[sec] === "object" && !Array.isArray(container[sec])) {
        depMaps.push(container[sec]);
      }
    }
  };
  collectSections(doc);
  if (doc.target && typeof doc.target === "object") {
    for (const targetCfg of Object.values(doc.target)) {
      collectSections(targetCfg);
    }
  }
  const pkgs = new Set();
  for (const map of depMaps) {
    for (const [alias, spec] of Object.entries(map)) {
      const realPkg =
        typeof spec === "object" && spec !== null && typeof spec.package === "string"
          ? spec.package
          : alias;
      if (realPkg.startsWith("mesh-")) pkgs.add(realPkg);
    }
  }
  return [...pkgs];
}

/** 校验 Cargo.toml 是否声明 `[lints] workspace = true`（含点分键与内联表写法）。 */
export function hasWorkspaceLints(tomlText) {
  const doc = parseToml(tomlText);
  return doc.lints?.workspace === true;
}

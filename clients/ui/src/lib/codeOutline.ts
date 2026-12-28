// 零状态代码大纲与标识符提取工具：纯线性行扫描，支持主流编程语言符号提取与双击/选中词校验。

export type OutlineSymbolKind = "fn" | "class" | "type" | "const" | "heading" | "module";

export interface OutlineSymbol {
  name: string;
  kind: OutlineSymbolKind;
  line: number; // 1-based
  depth: number; // 0-2 缩进层级
  detail?: string;
}

const MAX_SCAN_LINES = 20_000;
const MAX_SYMBOLS = 400;
const MAX_JSON_SYMBOLS = 200;
const MAX_LINE_SCAN_LEN = 4096;
const MAX_IDENT_LEN = 120;

type OutlineLang =
  | "rust"
  | "typescript"
  | "javascript"
  | "python"
  | "c"
  | "cpp"
  | "objectivec"
  | "go"
  | "verilog"
  | "markdown"
  | "json"
  | "makefile"
  | "bash";

const LANG_GROUPS: ReadonlyArray<[OutlineLang, string]> = [
  ["rust", "rust rs"],
  ["typescript", "typescript ts tsx mts cts"],
  ["javascript", "javascript js jsx mjs cjs"],
  ["python", "python py pyi"],
  ["c", "c h"],
  ["cpp", "cpp c++ cc cxx hpp hh hxx cu cuh cuda"],
  ["objectivec", "objectivec objc objective-c m mm"],
  ["go", "go golang"],
  ["verilog", "verilog systemverilog v sv svh"],
  ["markdown", "markdown md mdx"],
  ["json", "json jsonc"],
  ["makefile", "makefile make mk mak gnumakefile bsdmakefile justfile"],
  ["bash", "bash sh shell zsh fish"],
];

const LANG_ALIASES: Record<string, OutlineLang> = (() => {
  const map = Object.create(null) as Record<string, OutlineLang>;
  for (const [lang, words] of LANG_GROUPS) {
    for (const w of words.split(" ")) map[w] = lang;
  }
  return map;
})();

const CONTROL_KEYWORDS = new Set(
  "if else for while do switch case catch try finally return throw new delete sizeof decltype alignof typeof await yield super function class get set static async export import using typedef namespace operator assert".split(
    " ",
  ),
);
const C_FN_QUALIFIERS = new Set(
  "static inline constexpr consteval virtual explicit extern friend __global__ __device__ __host__ __forceinline__ __noinline__".split(
    " ",
  ),
);

const clampDepth = (d: number): number => (d <= 0 ? 0 : d >= 2 ? 2 : 1);

function resolveLang(lang: string | null, filePath: string): OutlineLang | null {
  if (lang) {
    const key = lang.trim().toLowerCase();
    if (key in LANG_ALIASES) return LANG_ALIASES[key]!;
  }
  const slash = Math.max(filePath.lastIndexOf("/"), filePath.lastIndexOf("\\"));
  const base = (slash >= 0 ? filePath.slice(slash + 1) : filePath).toLowerCase();
  if (base in LANG_ALIASES) return LANG_ALIASES[base]!;
  const dot = base.lastIndexOf(".");
  if (dot >= 0 && dot < base.length - 1) {
    const ext = base.slice(dot + 1);
    if (ext in LANG_ALIASES) return LANG_ALIASES[ext]!;
  }
  return null;
}

function addSym(
  out: OutlineSymbol[],
  name: string,
  kind: OutlineSymbolKind,
  line: number,
  depth: number,
  detail?: string,
  cap = MAX_SYMBOLS,
): void {
  if (out.length >= cap) return;
  out.push({ name, kind, line, depth: clampDepth(depth), ...(detail ? { detail } : {}) });
}

/** 剥离单行中的字符串与注释并跨行跟踪块注释；保留 Rust 生命周期（如 'a）。 */
function stripLine(
  line: string,
  state: { inBlock: boolean },
  singleQuoteMode: "string" | "char" = "char",
): { code: string; braceDelta: number } {
  const n = Math.min(line.length, MAX_LINE_SCAN_LEN);
  let out = "";
  let braceDelta = 0;
  let quote = "";
  for (let i = 0; i < n; i += 1) {
    const ch = line[i]!;
    const next = i + 1 < n ? line[i + 1]! : "";
    if (state.inBlock) {
      if (ch === "*" && next === "/") {
        state.inBlock = false;
        out += " ";
        i += 1;
      }
      continue;
    }
    if (quote) {
      if (ch === "\\") i += 1;
      else if (ch === quote) {
        quote = "";
        out += ch;
      }
      continue;
    }
    if (ch === "/" && next === "/") break;
    if (ch === "/" && next === "*") {
      state.inBlock = true;
      out += " ";
      i += 1;
      continue;
    }
    if (ch === "'") {
      if (singleQuoteMode === "string") {
        quote = ch;
        out += ch;
      } else if (next === "\\" && i + 3 < n && line[i + 3] === "'") {
        out += "''";
        i += 3;
      } else if (next !== "'" && i + 2 < n && line[i + 2] === "'") {
        out += "''";
        i += 2;
      } else {
        out += ch;
      }
      continue;
    }
    if (ch === '"' || ch === "`") {
      quote = ch;
      out += ch;
      continue;
    }
    if (ch === "{") braceDelta += 1;
    else if (ch === "}") braceDelta -= 1;
    out += ch;
  }
  return { code: out, braceDelta };
}

const RUST_MOD_RE =
  /^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:const\s+)?(?:unsafe\s+)?(?:extern\s+(?:"[^"]*"\s+)?)?(?:default\s+)?(fn|struct|enum|trait|mod|type|const|static)\s+([A-Za-z_][A-Za-z0-9_]*)/;
const RUST_IMPL_RE = /^(?:unsafe\s+)?impl(?:\s*<[^>]*>)?\s+(.+?)(?:\s+where\b|\s*\{|\s*$)/;

function extractRust(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  const state = { inBlock: false };
  const scopes: number[] = [];
  let brace = 0;
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const { code, braceDelta } = stripLine(lines[i]!, state);
    const trimmed = code.trim();
    const curDepth = scopes.length;
    const direct = brace === 0 || (curDepth > 0 && brace === scopes[curDepth - 1]! + 1);
    if (direct && trimmed && !trimmed.startsWith("#[") && !trimmed.startsWith("#![")) {
      const implM = RUST_IMPL_RE.exec(trimmed);
      if (implM) {
        const header = implM[1]!.replace(/\{.*$/, "").trim();
        const forIdx = header.indexOf(" for ");
        const target = (forIdx >= 0 ? header.slice(forIdx + 5) : header).trim();
        const name = target.split(/[<,\s]/)[0] || header;
        addSym(
          out,
          name,
          "class",
          i + 1,
          curDepth,
          forIdx >= 0 ? header.slice(0, forIdx).trim() : undefined,
        );
        if (braceDelta > 0) scopes.push(brace);
      } else {
        const m = RUST_MOD_RE.exec(trimmed);
        if (m) {
          const kw = m[1]!;
          const kind: OutlineSymbolKind =
            kw === "fn"
              ? "fn"
              : kw === "mod"
                ? "module"
                : kw === "const" || kw === "static"
                  ? "const"
                  : "type";
          addSym(out, m[2]!, kind, i + 1, curDepth);
          if ((kw === "mod" || kw === "trait") && braceDelta > 0) scopes.push(brace);
        }
      }
    }
    brace = Math.max(0, brace + braceDelta);
    while (scopes.length > 0 && brace <= scopes[scopes.length - 1]!) scopes.pop();
  }
  return out;
}

const TS_DECL_RE =
  /^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(function\*?|class|interface|type|enum)\s+([A-Za-z_$][A-Za-z0-9_$]*)/;
const TS_ARROW_RE =
  /^(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=]+)?=\s*(?:async\s*)?(?:\([^)]*\)|[A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=>]+)?=>/;
const TS_FUNC_EXPR_RE =
  /^(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=]+)?=\s*(?:async\s+)?function\b/;
const TS_METHOD_RE =
  /^(?:(?:public|private|protected|static|readonly|override|async|abstract|get|set)\s+)*([A-Za-z_$][A-Za-z0-9_$]*)\s*(?:<[^>]*>)?\s*\([^)]*\)\s*(?::[^{;]+)?\{/;

function extractTsJs(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  const state = { inBlock: false };
  const classBraces: number[] = [];
  let brace = 0;
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const { code, braceDelta } = stripLine(lines[i]!, state, "string");
    const trimmed = code.trim();
    const depth = classBraces.length;
    if (trimmed) {
      const dm = TS_DECL_RE.exec(trimmed);
      if (dm) {
        const kw = dm[1]!;
        addSym(
          out,
          dm[2]!,
          kw.startsWith("function") ? "fn" : kw === "class" ? "class" : "type",
          i + 1,
          depth,
        );
        if (kw === "class" && braceDelta > 0) classBraces.push(brace);
      } else if (depth > 0 && brace === classBraces[depth - 1]! + 1) {
        const mm = TS_METHOD_RE.exec(trimmed);
        if (mm && !CONTROL_KEYWORDS.has(mm[1]!)) addSym(out, mm[1]!, "fn", i + 1, depth);
      } else if (brace === 0) {
        const am = TS_ARROW_RE.exec(trimmed) ?? TS_FUNC_EXPR_RE.exec(trimmed);
        if (am) addSym(out, am[1]!, "fn", i + 1, 0);
      }
    }
    brace = Math.max(0, brace + braceDelta);
    while (classBraces.length > 0 && brace <= classBraces[classBraces.length - 1]!)
      classBraces.pop();
  }
  return out;
}

const PY_DEF_RE = /^(\s*)(?:async\s+)?(def|class)\s+([A-Za-z_][A-Za-z0-9_]*)\b/;

function extractPython(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  let tripleQuote: string | null = null;
  const indents: number[] = [];
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const raw = lines[i]!.slice(0, MAX_LINE_SCAN_LEN);
    const trimmed = raw.trim();
    if (tripleQuote) {
      if (raw.includes(tripleQuote)) tripleQuote = null;
      continue;
    }
    if (!trimmed || trimmed.startsWith("#")) continue;
    const m = PY_DEF_RE.exec(raw);
    if (m) {
      const indent = m[1]!.replace(/\t/g, "    ").length;
      while (indents.length > 0 && indent <= indents[indents.length - 1]!) indents.pop();
      addSym(out, m[3]!, m[2] === "class" ? "class" : "fn", i + 1, indents.length);
      indents.push(indent);
    } else {
      const qIdx = trimmed.indexOf('"""') >= 0 ? trimmed.indexOf('"""') : trimmed.indexOf("'''");
      if (qIdx >= 0) {
        const delim = trimmed.slice(qIdx, qIdx + 3);
        if (!trimmed.slice(qIdx + 3).includes(delim)) tripleQuote = delim;
      }
    }
  }
  return out;
}

const C_TYPE_RE =
  /^(?:typedef\s+)?(?:final\s+)?(class|struct|enum(?:\s+class)?|namespace)\s+([A-Za-z_][A-Za-z0-9_]*)/;
const OBJC_TYPE_RE = /^@(interface|implementation|protocol)\s+([A-Za-z_][A-Za-z0-9_]*)/;
const OBJC_METHOD_RE = /^([+-])\s*\([^)]*\)\s*([A-Za-z_][A-Za-z0-9_]*)/;
const C_FN_TAIL_RE = /([A-Za-z_][A-Za-z0-9_:~]*)\s*$/;

/** 线性解析 C/C++/CUDA 函数定义名（规避嵌套量词正则回溯，并排除控制流语句）。 */
function matchCFuncName(trimmed: string): string | null {
  const openIdx = trimmed.indexOf("(");
  const closeIdx = trimmed.lastIndexOf(")");
  if (openIdx <= 0 || closeIdx < openIdx) return null;
  const after = trimmed.slice(closeIdx + 1).trim();
  if (
    after.includes(";") ||
    (after && !/^(?:const|noexcept|override|final|\s)*(?:\{|$)/.test(after))
  )
    return null;
  const head = trimmed.slice(0, openIdx).trimEnd();
  if (!head || head.includes("=")) return null;
  const tailM = C_FN_TAIL_RE.exec(head);
  if (!tailM) return null;
  const rawName = tailM[1]!;
  const prefixTokens = head.slice(0, tailM.index).trim().split(/\s+/).filter(Boolean);
  const leaf = rawName.includes("::") ? rawName.slice(rawName.lastIndexOf("::") + 2) : rawName;
  if (prefixTokens.length === 0 || CONTROL_KEYWORDS.has(leaf) || CONTROL_KEYWORDS.has(rawName))
    return null;
  const nonQual = prefixTokens.filter((t) => !C_FN_QUALIFIERS.has(t));
  return nonQual.length > 0 && !CONTROL_KEYWORDS.has(nonQual[nonQual.length - 1]!) ? rawName : null;
}

function extractCLike(lines: readonly string[], limit: number, isObjc: boolean): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  const state = { inBlock: false };
  const scopes: number[] = [];
  let brace = 0;
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const { code, braceDelta } = stripLine(lines[i]!, state);
    const trimmed = code.trim();
    if (trimmed && !trimmed.startsWith("#")) {
      const ot = isObjc ? OBJC_TYPE_RE.exec(trimmed) : null;
      const om = isObjc && !ot ? OBJC_METHOD_RE.exec(trimmed) : null;
      const tm = !ot && !om && !trimmed.startsWith("@end") ? C_TYPE_RE.exec(trimmed) : null;
      if (ot) {
        addSym(out, ot[2]!, ot[1] === "protocol" ? "type" : "class", i + 1, 0);
      } else if (om) {
        addSym(out, `${om[1]}${om[2]}`, "fn", i + 1, 1);
      } else if (tm && !trimmed.endsWith(";")) {
        const kw = tm[1]!;
        addSym(
          out,
          tm[2]!,
          kw === "namespace" ? "module" : kw === "class" ? "class" : "type",
          i + 1,
          scopes.length,
        );
        if (braceDelta > 0) scopes.push(brace);
      } else if (
        (brace === 0 || (scopes.length > 0 && brace === scopes[scopes.length - 1]! + 1)) &&
        !trimmed.endsWith(";") &&
        !trimmed.startsWith("return ")
      ) {
        const rawName = matchCFuncName(trimmed);
        if (rawName) addSym(out, rawName, "fn", i + 1, rawName.includes("::") ? 1 : scopes.length);
      }
    }
    brace = Math.max(0, brace + braceDelta);
    while (scopes.length > 0 && brace <= scopes[scopes.length - 1]!) scopes.pop();
  }
  return out;
}

const GO_FUNC_RE = /^func\s+(?:\(([^)]*)\)\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*[([[]/;
const GO_TYPE_RE = /^type\s+([A-Za-z_][A-Za-z0-9_]*)\s+(struct|interface|\S+)/;

function extractGo(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  const state = { inBlock: false };
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const trimmed = stripLine(lines[i]!, state).code.trim();
    if (!trimmed) continue;
    const fm = GO_FUNC_RE.exec(trimmed);
    if (fm) {
      const recv = fm[1]?.trim();
      addSym(out, fm[2]!, "fn", i + 1, recv ? 1 : 0, recv ? `(${recv})` : undefined);
    } else {
      const tm = GO_TYPE_RE.exec(trimmed);
      if (tm) {
        addSym(
          out,
          tm[1]!,
          "type",
          i + 1,
          0,
          tm[2] === "struct" || tm[2] === "interface" ? tm[2] : undefined,
        );
      }
    }
  }
  return out;
}

const SV_DECL_RE =
  /^(?:(?:virtual|protected|local|static|automatic|extern|pure)\s+)*(module|interface|package|class|function|task)\s+(?:(?:automatic|static)\s+)?(?:[A-Za-z_][A-Za-z0-9_$:]*\s+)?(?:\[[^\]]*\]\s*)?([A-Za-z_][A-Za-z0-9_$]*)/;
const SV_END_RE = /^end(module|interface|package|class)\b/;

function extractVerilog(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  const state = { inBlock: false };
  const scopes: string[] = [];
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const trimmed = stripLine(lines[i]!, state).code.trim();
    if (!trimmed) continue;
    if (SV_END_RE.test(trimmed)) {
      scopes.pop();
      continue;
    }
    const m = SV_DECL_RE.exec(trimmed);
    if (m) {
      const kw = m[1]!;
      addSym(
        out,
        m[2]!,
        kw === "function" || kw === "task" ? "fn" : kw === "class" ? "class" : "module",
        i + 1,
        scopes.length,
      );
      if (kw !== "function" && kw !== "task") scopes.push(kw);
    }
  }
  return out;
}

const MD_FENCE_RE = /^ {0,3}(`{3,}|~{3,})/;
const MD_HEADING_RE = /^ {0,3}(#{1,4})\s+(.+?)\s*$/;

function extractMarkdown(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  let fenceChar = "";
  let fenceLen = 0;
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const line = lines[i]!;
    const fm = MD_FENCE_RE.exec(line);
    if (fm) {
      const marker = fm[1]!;
      if (!fenceChar) {
        fenceChar = marker[0]!;
        fenceLen = marker.length;
      } else if (
        marker[0] === fenceChar &&
        marker.length >= fenceLen &&
        !line.slice(fm[0].length).trim()
      ) {
        fenceChar = "";
        fenceLen = 0;
      }
      continue;
    }
    if (fenceChar) continue;
    const hm = MD_HEADING_RE.exec(line);
    if (hm) {
      const level = hm[1]!.length;
      const text = hm[2]!.replace(/\s+#+\s*$/, "").trim();
      if (text) addSym(out, text, "heading", i + 1, level - 1, `H${level}`);
    }
  }
  return out;
}

const JSON_KEY_RE = /^(\s*)"((?:\\.|[^"\\])*)"\s*:/;

function extractJson(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  const state = { inBlock: false };
  const stack: Array<"obj" | "arr"> = [];
  for (let i = 0; i < limit && out.length < MAX_JSON_SYMBOLS; i += 1) {
    const { code } = stripLine(lines[i]!, state);
    if (!code.trim()) continue;
    if (stack[stack.length - 1] === "obj" && (stack.length === 1 || stack.length === 2)) {
      const km = JSON_KEY_RE.exec(lines[i]!.slice(0, MAX_LINE_SCAN_LEN));
      if (km)
        addSym(
          out,
          km[2]!.replace(/\\"/g, '"').replace(/\\\\/g, "\\"),
          "const",
          i + 1,
          stack.length - 1,
          undefined,
          MAX_JSON_SYMBOLS,
        );
    }
    let inStr = false;
    for (let j = 0; j < code.length; j += 1) {
      const ch = code[j]!;
      if (inStr) {
        if (ch === "\\") j += 1;
        else if (ch === '"') inStr = false;
      } else if (ch === '"') inStr = true;
      else if (ch === "{") stack.push("obj");
      else if (ch === "[") stack.push("arr");
      else if (ch === "}" || ch === "]") stack.pop();
    }
  }
  return out;
}

const MAKE_TARGET_RE = /^([A-Za-z0-9_./%-]+)\s*:(?![=:])/;
const SHELL_FN_RE =
  /^(?:function\s+([A-Za-z_][A-Za-z0-9_-]*)(?:\s*\(\s*\))?|([A-Za-z_][A-Za-z0-9_-]*)\s*\(\s*\))/;

function extractMakefile(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const raw = lines[i]!.slice(0, MAX_LINE_SCAN_LEN);
    if (!raw || raw[0] === "\t" || raw.startsWith("#")) continue;
    const m = MAKE_TARGET_RE.exec(raw);
    if (m && m[1] !== ".PHONY" && !m[1]!.includes("$")) addSym(out, m[1]!, "module", i + 1, 0);
  }
  return out;
}

function extractBash(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const trimmed = lines[i]!.slice(0, MAX_LINE_SCAN_LEN).trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    const m = SHELL_FN_RE.exec(trimmed);
    const name = m?.[1] ?? m?.[2];
    if (name && !CONTROL_KEYWORDS.has(name)) addSym(out, name, "fn", i + 1, 0);
  }
  return out;
}

/** 从代码行数组提取符号大纲（纯函数，上限 20,000 行 / 400 条符号，JSON 200 条）。 */
export function extractCodeOutline(
  lines: readonly string[],
  lang: string | null,
  filePath: string,
): OutlineSymbol[] {
  const resolved = resolveLang(lang, filePath);
  if (!resolved || lines.length === 0) return [];
  const limit = Math.min(lines.length, MAX_SCAN_LINES);
  const dispatch: Record<OutlineLang, () => OutlineSymbol[]> = {
    rust: () => extractRust(lines, limit),
    typescript: () => extractTsJs(lines, limit),
    javascript: () => extractTsJs(lines, limit),
    python: () => extractPython(lines, limit),
    c: () => extractCLike(lines, limit, false),
    cpp: () => extractCLike(lines, limit, false),
    objectivec: () => extractCLike(lines, limit, true),
    go: () => extractGo(lines, limit),
    verilog: () => extractVerilog(lines, limit),
    markdown: () => extractMarkdown(lines, limit),
    json: () => extractJson(lines, limit),
    makefile: () => extractMakefile(lines, limit),
    bash: () => extractBash(lines, limit),
  };
  return dispatch[resolved]();
}

const IDENT_CHAR_RE = /[A-Za-z0-9_]/;
const VALID_IDENT_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;
const validateIdent = (raw: string): string | null =>
  raw.length >= 2 && raw.length <= MAX_IDENT_LEN && VALID_IDENT_RE.test(raw) ? raw : null;

/** 从双击/光标偏移位置提取合法编程标识符（拒绝纯数字、单字符与超长串）。 */
export function extractIdentifierAt(lineText: string, charOffset: number): string | null {
  if (!lineText || !Number.isFinite(charOffset)) return null;
  let anchor = Math.max(0, Math.min(lineText.length, Math.floor(charOffset)));
  if (anchor >= lineText.length || !IDENT_CHAR_RE.test(lineText[anchor]!)) {
    if (anchor > 0 && IDENT_CHAR_RE.test(lineText[anchor - 1]!)) anchor -= 1;
    else return null;
  }
  let start = anchor;
  let end = anchor + 1;
  while (start > 0 && IDENT_CHAR_RE.test(lineText[start - 1]!)) start -= 1;
  while (end < lineText.length && IDENT_CHAR_RE.test(lineText[end]!)) end += 1;
  return end - start > MAX_IDENT_LEN ? null : validateIdent(lineText.slice(start, end));
}

/** 从选中文本中提取合法编程标识符（拒绝纯数字、单字符、空白及超长串）。 */
export function extractIdentifierFromSelection(selectedText: string): string | null {
  return selectedText ? validateIdent(selectedText.trim()) : null;
}

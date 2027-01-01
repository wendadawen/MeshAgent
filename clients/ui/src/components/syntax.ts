// 代码语法高亮单一真源：首屏仅静态注册 15 种核心高频语言，其余 50+ 冷门语言按需动态加载并通知代码块轻量刷新。

import { useEffect, useSyncExternalStore } from "react";
import bash from "highlight.js/lib/languages/bash";
import c from "highlight.js/lib/languages/c";
import cpp from "highlight.js/lib/languages/cpp";
import css from "highlight.js/lib/languages/css";
import diff from "highlight.js/lib/languages/diff";
import go from "highlight.js/lib/languages/go";
import javascript from "highlight.js/lib/languages/javascript";
import json from "highlight.js/lib/languages/json";
import markdown from "highlight.js/lib/languages/markdown";
import python from "highlight.js/lib/languages/python";
import rust from "highlight.js/lib/languages/rust";
import sql from "highlight.js/lib/languages/sql";
import typescript from "highlight.js/lib/languages/typescript";
import xml from "highlight.js/lib/languages/xml";
import yaml from "highlight.js/lib/languages/yaml";
import { createLowlight, type LanguageFn } from "lowlight";
import { LANG_ALIAS_MAP, SYNTAX_ALIASES } from "./syntaxVocab";

type LazyLangModule = { default: LanguageFn };

const CORE_LANGUAGES: Record<string, LanguageFn> = {
  bash,
  c,
  cpp,
  css,
  diff,
  go,
  javascript,
  json,
  markdown,
  python,
  rust,
  sql,
  typescript,
  xml,
  yaml,
};

/** 冷门与领域语言按需加载表（全量使用静态字面量 import 以通过构建分块与架构守卫）。 */
const LAZY_LANGUAGE_LOADERS: Readonly<Record<string, () => Promise<LazyLangModule>>> = {
  arduino: () => import("highlight.js/lib/languages/arduino"),
  armasm: () => import("highlight.js/lib/languages/armasm"),
  awk: () => import("highlight.js/lib/languages/awk"),
  clojure: () => import("highlight.js/lib/languages/clojure"),
  cmake: () => import("highlight.js/lib/languages/cmake"),
  csharp: () => import("highlight.js/lib/languages/csharp"),
  dart: () => import("highlight.js/lib/languages/dart"),
  dockerfile: () => import("highlight.js/lib/languages/dockerfile"),
  dos: () => import("highlight.js/lib/languages/dos"),
  elixir: () => import("highlight.js/lib/languages/elixir"),
  erlang: () => import("highlight.js/lib/languages/erlang"),
  fortran: () => import("highlight.js/lib/languages/fortran"),
  glsl: () => import("highlight.js/lib/languages/glsl"),
  gradle: () => import("highlight.js/lib/languages/gradle"),
  graphql: () => import("highlight.js/lib/languages/graphql"),
  groovy: () => import("highlight.js/lib/languages/groovy"),
  haskell: () => import("highlight.js/lib/languages/haskell"),
  http: () => import("highlight.js/lib/languages/http"),
  ini: () => import("highlight.js/lib/languages/ini"),
  java: () => import("highlight.js/lib/languages/java"),
  julia: () => import("highlight.js/lib/languages/julia"),
  kotlin: () => import("highlight.js/lib/languages/kotlin"),
  latex: () => import("highlight.js/lib/languages/latex"),
  less: () => import("highlight.js/lib/languages/less"),
  llvm: () => import("highlight.js/lib/languages/llvm"),
  lua: () => import("highlight.js/lib/languages/lua"),
  makefile: () => import("highlight.js/lib/languages/makefile"),
  nginx: () => import("highlight.js/lib/languages/nginx"),
  nix: () => import("highlight.js/lib/languages/nix"),
  objectivec: () => import("highlight.js/lib/languages/objectivec"),
  ocaml: () => import("highlight.js/lib/languages/ocaml"),
  perl: () => import("highlight.js/lib/languages/perl"),
  php: () => import("highlight.js/lib/languages/php"),
  "php-template": () => import("highlight.js/lib/languages/php-template"),
  plaintext: () => import("highlight.js/lib/languages/plaintext"),
  powershell: () => import("highlight.js/lib/languages/powershell"),
  properties: () => import("highlight.js/lib/languages/properties"),
  protobuf: () => import("highlight.js/lib/languages/protobuf"),
  "python-repl": () => import("highlight.js/lib/languages/python-repl"),
  r: () => import("highlight.js/lib/languages/r"),
  ruby: () => import("highlight.js/lib/languages/ruby"),
  scala: () => import("highlight.js/lib/languages/scala"),
  scss: () => import("highlight.js/lib/languages/scss"),
  shell: () => import("highlight.js/lib/languages/shell"),
  swift: () => import("highlight.js/lib/languages/swift"),
  thrift: () => import("highlight.js/lib/languages/thrift"),
  vbnet: () => import("highlight.js/lib/languages/vbnet"),
  verilog: () => import("highlight.js/lib/languages/verilog"),
  vhdl: () => import("highlight.js/lib/languages/vhdl"),
  vim: () => import("highlight.js/lib/languages/vim"),
  wasm: () => import("highlight.js/lib/languages/wasm"),
  x86asm: () => import("highlight.js/lib/languages/x86asm"),
};

/** 补充 highlight.js 内置别名到规范语言名的静态反查表，供懒加载前置解析。 */
const BUILTIN_ALIASES: Readonly<Record<string, string>> = {
  sh: "bash",
  console: "bash",
  html: "xml",
  htm: "xml",
  yml: "yaml",
  md: "markdown",
  mkd: "markdown",
  golang: "go",
  patch: "diff",
  pl: "perl",
  erl: "erlang",
  hs: "haskell",
  ml: "ocaml",
  clj: "clojure",
  f: "fortran",
  f90: "fortran",
  f95: "fortran",
  vb: "vbnet",
  gql: "graphql",
  objc: "objectivec",
  "obj-c": "objectivec",
  docker: "dockerfile",
  "cmake.in": "cmake",
  pycon: "python-repl",
};

export const SYNTAX_LANGUAGES: Record<string, LanguageFn> = { ...CORE_LANGUAGES };
export const syntaxLowlight = createLowlight(SYNTAX_LANGUAGES);
for (const canonical of Object.keys(CORE_LANGUAGES)) {
  const aliases = SYNTAX_ALIASES[canonical];
  if (aliases && aliases.length > 0) syntaxLowlight.registerAlias(canonical, aliases);
}

const inFlightLoads = new Map<string, Promise<boolean>>();
const syntaxListeners = new Set<() => void>();

function notifySyntaxReady() {
  for (const fn of [...syntaxListeners]) fn();
}

function subscribeSyntax(listener: () => void): () => void {
  syntaxListeners.add(listener);
  return () => {
    syntaxListeners.delete(listener);
  };
}

export function resolveCanonicalLanguage(lang: string): string {
  const lower = lang.trim().toLowerCase();
  if (!lower) return "";
  return LANG_ALIAS_MAP[lower] ?? BUILTIN_ALIASES[lower] ?? lower;
}

export function isSyntaxLanguageReady(lang: string): boolean {
  const clean = lang.trim().toLowerCase();
  if (!clean) return false;
  if (syntaxLowlight.registered(clean)) return true;
  const canonical = resolveCanonicalLanguage(clean);
  return canonical ? syntaxLowlight.registered(canonical) : false;
}

export function canLazyLoadLanguage(lang: string): boolean {
  const canonical = resolveCanonicalLanguage(lang);
  return Boolean(canonical && Object.hasOwn(LAZY_LANGUAGE_LOADERS, canonical));
}

/** 按需动态加载冷门语言语法并注册到全局 `syntaxLowlight`（幂等去重）。 */
export function ensureSyntaxLanguage(lang: string): Promise<boolean> {
  const canonical = resolveCanonicalLanguage(lang);
  if (!canonical) return Promise.resolve(false);
  if (syntaxLowlight.registered(canonical)) return Promise.resolve(true);
  const loader = Object.hasOwn(LAZY_LANGUAGE_LOADERS, canonical)
    ? LAZY_LANGUAGE_LOADERS[canonical]
    : undefined;
  if (!loader) return Promise.resolve(false);
  const existing = inFlightLoads.get(canonical);
  if (existing) return existing;
  const task = loader()
    .then((mod) => {
      const fn = mod.default;
      SYNTAX_LANGUAGES[canonical] = fn;
      syntaxLowlight.register(canonical, fn);
      const aliases = SYNTAX_ALIASES[canonical];
      if (aliases && aliases.length > 0) syntaxLowlight.registerAlias(canonical, aliases);
      inFlightLoads.delete(canonical);
      notifySyntaxReady();
      return true;
    })
    .catch(() => {
      inFlightLoads.delete(canonical);
      return false;
    });
  inFlightLoads.set(canonical, task);
  return task;
}

/** 订阅单个语言是否已注册就绪；若为冷门未加载语言则自动触发懒加载并在就绪后仅刷新当前调用方。 */
export function useSyntaxLanguage(lang: string | null | undefined): boolean {
  const canonical = lang ? resolveCanonicalLanguage(lang) : "";
  const needsLazy = Boolean(canonical && Object.hasOwn(LAZY_LANGUAGE_LOADERS, canonical));
  const ready = useSyncExternalStore(
    subscribeSyntax,
    () => !canonical || !needsLazy || syntaxLowlight.registered(canonical),
    () => !canonical || !needsLazy || syntaxLowlight.registered(canonical),
  );
  useEffect(() => {
    if (canonical && needsLazy && !ready) void ensureSyntaxLanguage(canonical);
  }, [canonical, needsLazy, ready]);
  return ready;
}

/** 订阅一组语言是否全部加载就绪；仅当存在未加载的冷门语言时触发按需加载并轻刷新。 */
export function useSyntaxLanguages(langs: readonly string[]): boolean {
  const pending = langs.filter((lang) => {
    const c = resolveCanonicalLanguage(lang);
    return Boolean(c && Object.hasOwn(LAZY_LANGUAGE_LOADERS, c) && !syntaxLowlight.registered(c));
  });
  const pendingKey = pending.join("\0");
  const allReady = useSyncExternalStore(
    subscribeSyntax,
    () => {
      for (const lang of langs) {
        const c = resolveCanonicalLanguage(lang);
        if (c && Object.hasOwn(LAZY_LANGUAGE_LOADERS, c) && !syntaxLowlight.registered(c)) {
          return false;
        }
      }
      return true;
    },
    () => true,
  );
  useEffect(() => {
    if (!pendingKey) return;
    for (const lang of pendingKey.split("\0")) {
      if (lang) void ensureSyntaxLanguage(lang);
    }
  }, [pendingKey]);
  return allReady;
}

const FENCE_LANG_RE = /^[ \t]*(?:>[ \t]*)*(?:`{3,}|~{3,})[ \t]*([a-zA-Z0-9_+#.-]+)/gm;

/** 提取 Markdown 文本中所有围栏代码块的语言标签（去重）。 */
export function extractFenceLanguages(markdown: string): string[] {
  if (!markdown.includes("```") && !markdown.includes("~~~")) return [];
  const seen = new Set<string>();
  FENCE_LANG_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = FENCE_LANG_RE.exec(markdown)) !== null) {
    const raw = (m[1] ?? "").toLowerCase();
    if (raw && raw !== "mermaid" && raw !== "carousel" && raw !== "text" && raw !== "plaintext") {
      seen.add(raw);
    }
  }
  return seen.size > 0 ? [...seen] : [];
}

function expandLangMap(groups: Readonly<Record<string, string>>): Readonly<Record<string, string>> {
  const out: Record<string, string> = {};
  for (const [lang, tokens] of Object.entries(groups)) {
    for (const token of tokens.split(" ")) {
      if (token) out[token] = lang;
    }
  }
  return out;
}

/** 明确不做内容猜测的纯文本后缀，防止日志或说明文档误高亮。 */
const PLAIN_TEXT_EXTS = new Set(["txt", "log", "out", "csv", "tsv", "text"]);

/** 区分大小写的无后缀特殊文件名，避免小写普通脚本（如 scripts/build）被误判为 Bazel 构建文件。 */
const CASE_SENSITIVE_BASENAME_LANG = expandLangMap({
  python: "BUILD WORKSPACE SConstruct SConscript",
  ruby: "Rakefile Gemfile Podfile Vagrantfile Fastfile",
  bash: "PKGBUILD",
});

const EXACT_BASENAME_LANG = expandLangMap({
  cmake: "cmakelists.txt",
  dockerfile: "dockerfile containerfile",
  makefile: "makefile gnumakefile bsdmakefile justfile",
  python: "build.bazel workspace.bazel",
  ini: "cargo.lock poetry.lock pip.conf .editorconfig .gitconfig .npmrc .yarnrc",
  bash: ".env .bashrc .bash_profile .zshrc .zprofile .profile",
  json: ".eslintrc .prettierrc .babelrc",
  yaml: ".clang-format .clang-tidy",
  nginx: "nginx.conf",
  vim: ".vimrc _vimrc",
});

const EXT_TO_LANG = expandLangMap({
  c: "c",
  cpp: "h cc cpp cxx c++ hpp hh hxx h++ ipp tpp inl ixx cppm xpu xh cu cuh hip cl metal sycl npu mlu kpu ascend mm",
  objectivec: "m",
  rust: "rs zig",
  typescript: "ts tsx mts cts",
  javascript: "js jsx mjs cjs sol",
  python: "py pyi pyx pxd pyw mojo bzl bazel star",
  go: "go",
  java: "java",
  kotlin: "kt kts",
  scala: "scala sc sbt",
  groovy: "groovy",
  gradle: "gradle",
  csharp: "cs",
  vbnet: "vb",
  swift: "swift",
  dart: "dart",
  ruby: "rb",
  php: "php",
  lua: "lua",
  perl: "pl pm",
  r: "r rmd",
  julia: "jl",
  elixir: "ex exs",
  erlang: "erl hrl",
  haskell: "hs",
  ocaml: "ml mli",
  clojure: "clj cljs cljc edn",
  fortran: "f f90 f95 for",
  bash: "sh bash zsh fish ksh csh env",
  powershell: "ps1 psm1 psd1",
  dos: "bat cmd",
  awk: "awk",
  cmake: "cmake",
  makefile: "mk mak ninja",
  dockerfile: "dockerfile",
  nginx: "nginx",
  nix: "nix",
  vim: "vim",
  glsl: "glsl vert frag comp geom tesc tese hlsl wgsl",
  llvm: "ll mlir td",
  x86asm: "ptx asm nasm s",
  armasm: "arm",
  verilog: "v sv svh",
  vhdl: "vhd vhdl",
  wasm: "wasm wat",
  protobuf: "proto",
  thrift: "thrift",
  graphql: "graphql gql",
  sql: "sql",
  http: "http rest",
  css: "css",
  scss: "scss",
  less: "less",
  xml: "html htm xhtml xml svg vue svelte astro plist xaml csproj fsproj vbproj props targets",
  json: "json jsonc json5 jsonl ndjson webmanifest",
  yaml: "yaml yml",
  ini: "toml ini cfg conf hcl tf tfvars",
  properties: "properties",
  markdown: "md markdown mdx",
  latex: "tex sty cls bib",
  diff: "diff patch",
});

const SHEBANG_PATTERNS: ReadonlyArray<readonly [RegExp, string]> = [
  [/\bpython[\d.]*\b/i, "python"],
  [/\b(?:bash|sh|zsh|dash|ksh|ash)\b/i, "bash"],
  [/\b(?:node|deno|bun)\b/i, "javascript"],
  [/\bruby\b/i, "ruby"],
  [/\bperl\b/i, "perl"],
  [/\blua\b/i, "lua"],
  [/\bphp\b/i, "php"],
  [/\bawk\b/i, "awk"],
  [/\bpwsh\b/i, "powershell"],
];

const CPP_CONTENT_CUE =
  /^\s*(?:#\s*(?:include\s*[<"]|pragma\b|ifndef\b|define\s+\w+)|namespace\s+\w+|template\s*<|__(?:global|device|host)__\b)/m;

function detectFromContent(content: string): string | null {
  const sample = content.slice(0, 2048);
  const firstLine = sample.split("\n", 1)[0] ?? "";
  if (firstLine.startsWith("#!")) {
    for (const [re, lang] of SHEBANG_PATTERNS) {
      if (re.test(firstLine)) return lang;
    }
  }
  if (CPP_CONTENT_CUE.test(sample)) return "cpp";
  return null;
}

/** 按文件名、后缀、Shebang 与 C/C++ 特征兜底解析语法高亮语言标识。 */
export function detectCodeLanguage(path: string, content?: string): string | null {
  const rawBase = path.split(/[\\/]/).pop() ?? "";
  if (!rawBase) return content ? detectFromContent(content) : null;

  if (Object.hasOwn(CASE_SENSITIVE_BASENAME_LANG, rawBase)) {
    return CASE_SENSITIVE_BASENAME_LANG[rawBase] ?? null;
  }

  const base = rawBase.toLowerCase();
  if (Object.hasOwn(EXACT_BASENAME_LANG, base)) {
    return EXACT_BASENAME_LANG[base] ?? null;
  }
  if (
    base.startsWith("dockerfile.") ||
    base.startsWith("containerfile.") ||
    base.endsWith(".dockerfile")
  ) {
    return "dockerfile";
  }
  if (base.startsWith(".env.")) return "bash";

  const dot = base.lastIndexOf(".");
  const ext = dot > 0 ? base.slice(dot + 1) : "";
  if (ext) {
    if (Object.hasOwn(EXT_TO_LANG, ext)) return EXT_TO_LANG[ext] ?? null;
    if (PLAIN_TEXT_EXTS.has(ext)) return null;
  }

  return content ? detectFromContent(content) : null;
}

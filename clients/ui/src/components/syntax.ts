// 代码语法高亮单一真源：注册全量常用与系统/AI/GPU 领域语言、方言别名，并按文件名、后缀、Shebang 与内容兜底识别语言。

import armasm from "highlight.js/lib/languages/armasm";
import awk from "highlight.js/lib/languages/awk";
import clojure from "highlight.js/lib/languages/clojure";
import cmake from "highlight.js/lib/languages/cmake";
import dart from "highlight.js/lib/languages/dart";
import dockerfile from "highlight.js/lib/languages/dockerfile";
import dos from "highlight.js/lib/languages/dos";
import elixir from "highlight.js/lib/languages/elixir";
import erlang from "highlight.js/lib/languages/erlang";
import fortran from "highlight.js/lib/languages/fortran";
import glsl from "highlight.js/lib/languages/glsl";
import gradle from "highlight.js/lib/languages/gradle";
import groovy from "highlight.js/lib/languages/groovy";
import haskell from "highlight.js/lib/languages/haskell";
import http from "highlight.js/lib/languages/http";
import julia from "highlight.js/lib/languages/julia";
import latex from "highlight.js/lib/languages/latex";
import llvm from "highlight.js/lib/languages/llvm";
import nginx from "highlight.js/lib/languages/nginx";
import nix from "highlight.js/lib/languages/nix";
import ocaml from "highlight.js/lib/languages/ocaml";
import powershell from "highlight.js/lib/languages/powershell";
import properties from "highlight.js/lib/languages/properties";
import protobuf from "highlight.js/lib/languages/protobuf";
import scala from "highlight.js/lib/languages/scala";
import thrift from "highlight.js/lib/languages/thrift";
import verilog from "highlight.js/lib/languages/verilog";
import vhdl from "highlight.js/lib/languages/vhdl";
import vim from "highlight.js/lib/languages/vim";
import x86asm from "highlight.js/lib/languages/x86asm";
import { common, createLowlight, type LanguageFn } from "lowlight";

export const SYNTAX_LANGUAGES: Record<string, LanguageFn> = {
  ...common,
  armasm,
  awk,
  clojure,
  cmake,
  dart,
  dockerfile,
  dos,
  elixir,
  erlang,
  fortran,
  glsl,
  gradle,
  groovy,
  haskell,
  http,
  julia,
  latex,
  llvm,
  nginx,
  nix,
  ocaml,
  powershell,
  properties,
  protobuf,
  scala,
  thrift,
  verilog,
  vhdl,
  vim,
  x86asm,
};

/** 供文件预览与 Markdown 代码块共用的方言别名映射（覆盖 XPU/CUDA/HIP/Metal/Triton/MLIR/PTX/TOML 等）。 */
export const SYNTAX_ALIASES: Record<string, string[]> = {
  cpp: [
    "xpu",
    "xh",
    "cuda",
    "cu",
    "cuh",
    "hip",
    "opencl",
    "cl",
    "metal",
    "sycl",
    "npu",
    "mlu",
    "kpu",
    "ascend",
    "mm",
    "cxx",
    "hxx",
    "hh",
    "ipp",
    "tpp",
    "inl",
    "ixx",
    "cppm",
  ],
  python: [
    "triton",
    "mojo",
    "cython",
    "pyx",
    "pxd",
    "pyi",
    "pyw",
    "bzl",
    "bazel",
    "star",
    "starlark",
  ],
  glsl: ["wgsl", "hlsl", "vert", "frag", "comp", "geom", "tesc", "tese", "shader"],
  llvm: ["mlir", "tablegen", "td", "ll"],
  x86asm: ["ptx", "asm", "nasm", "s"],
  armasm: ["arm", "aarch64"],
  ini: ["toml", "cfg", "conf", "editorconfig", "gitconfig", "hcl", "tf", "tfvars"],
  json: ["jsonc", "json5", "jsonl", "ndjson", "webmanifest"],
  xml: [
    "vue",
    "svelte",
    "astro",
    "plist",
    "xaml",
    "xhtml",
    "svg",
    "csproj",
    "fsproj",
    "vbproj",
    "props",
    "targets",
    "pom",
  ],
  bash: ["zsh", "fish", "ksh", "csh", "dotenv", "env"],
  dockerfile: ["containerfile"],
  makefile: ["just", "justfile", "mk", "mak", "ninja"],
  protobuf: ["proto"],
  verilog: ["systemverilog", "sv", "svh"],
  vhdl: ["vhd"],
  latex: ["tex", "sty", "cls", "bib"],
  powershell: ["ps1", "psm1", "psd1", "pwsh"],
  dos: ["bat", "cmd"],
  rust: ["zig"],
  javascript: ["mjs", "cjs", "jsx", "sol"],
  typescript: ["mts", "cts", "tsx"],
};

export const syntaxLowlight = createLowlight(SYNTAX_LANGUAGES);
syntaxLowlight.registerAlias(SYNTAX_ALIASES);

/** 明确不做内容猜测的纯文本后缀，防止日志或说明文档误高亮。 */
const PLAIN_TEXT_EXTS = new Set(["txt", "log", "out", "csv", "tsv", "text"]);

/** 区分大小写的无后缀特殊文件名，避免小写普通脚本（如 scripts/build）被误判为 Bazel 构建文件。 */
const CASE_SENSITIVE_BASENAME_LANG: Record<string, string> = {
  BUILD: "python",
  WORKSPACE: "python",
  SConstruct: "python",
  SConscript: "python",
  Rakefile: "ruby",
  Gemfile: "ruby",
  Podfile: "ruby",
  Vagrantfile: "ruby",
  Fastfile: "ruby",
  PKGBUILD: "bash",
};

const EXACT_BASENAME_LANG: Record<string, string> = {
  "cmakelists.txt": "cmake",
  dockerfile: "dockerfile",
  containerfile: "dockerfile",
  makefile: "makefile",
  gnumakefile: "makefile",
  bsdmakefile: "makefile",
  justfile: "makefile",
  "build.bazel": "python",
  "workspace.bazel": "python",
  "cargo.lock": "ini",
  "poetry.lock": "ini",
  "pip.conf": "ini",
  ".editorconfig": "ini",
  ".gitconfig": "ini",
  ".npmrc": "ini",
  ".yarnrc": "ini",
  ".env": "bash",
  ".bashrc": "bash",
  ".bash_profile": "bash",
  ".zshrc": "bash",
  ".zprofile": "bash",
  ".profile": "bash",
  ".eslintrc": "json",
  ".prettierrc": "json",
  ".babelrc": "json",
  ".clang-format": "yaml",
  ".clang-tidy": "yaml",
  "nginx.conf": "nginx",
  ".vimrc": "vim",
  _vimrc: "vim",
};

const EXT_TO_LANG: Record<string, string> = {
  // 系统、GPU / AI 加速器核函数与 C/C++ 方言（.h 归入 cpp 以同时覆盖 C 与 C++ 头文件）
  c: "c",
  h: "cpp",
  cc: "cpp",
  cpp: "cpp",
  cxx: "cpp",
  "c++": "cpp",
  hpp: "cpp",
  hh: "cpp",
  hxx: "cpp",
  "h++": "cpp",
  ipp: "cpp",
  tpp: "cpp",
  inl: "cpp",
  ixx: "cpp",
  cppm: "cpp",
  xpu: "cpp",
  xh: "cpp",
  cu: "cpp",
  cuh: "cpp",
  hip: "cpp",
  cl: "cpp",
  metal: "cpp",
  sycl: "cpp",
  npu: "cpp",
  mlu: "cpp",
  kpu: "cpp",
  ascend: "cpp",
  mm: "cpp",
  m: "objectivec",
  // 主流应用与脚本语言
  rs: "rust",
  zig: "rust",
  ts: "typescript",
  tsx: "typescript",
  mts: "typescript",
  cts: "typescript",
  js: "javascript",
  jsx: "javascript",
  mjs: "javascript",
  cjs: "javascript",
  sol: "javascript",
  py: "python",
  pyi: "python",
  pyx: "python",
  pxd: "python",
  pyw: "python",
  mojo: "python",
  bzl: "python",
  bazel: "python",
  star: "python",
  go: "go",
  java: "java",
  kt: "kotlin",
  kts: "kotlin",
  scala: "scala",
  sc: "scala",
  sbt: "scala",
  groovy: "groovy",
  gradle: "gradle",
  cs: "csharp",
  vb: "vbnet",
  swift: "swift",
  dart: "dart",
  rb: "ruby",
  php: "php",
  lua: "lua",
  pl: "perl",
  pm: "perl",
  r: "r",
  rmd: "r",
  jl: "julia",
  ex: "elixir",
  exs: "elixir",
  erl: "erlang",
  hrl: "erlang",
  hs: "haskell",
  ml: "ocaml",
  mli: "ocaml",
  clj: "clojure",
  cljs: "clojure",
  cljc: "clojure",
  edn: "clojure",
  f: "fortran",
  f90: "fortran",
  f95: "fortran",
  for: "fortran",
  // Shell、构建与运维配置
  sh: "bash",
  bash: "bash",
  zsh: "bash",
  fish: "bash",
  ksh: "bash",
  csh: "bash",
  env: "bash",
  ps1: "powershell",
  psm1: "powershell",
  psd1: "powershell",
  bat: "dos",
  cmd: "dos",
  awk: "awk",
  cmake: "cmake",
  mk: "makefile",
  mak: "makefile",
  ninja: "makefile",
  dockerfile: "dockerfile",
  nginx: "nginx",
  nix: "nix",
  vim: "vim",
  // 着色器、汇编、IR 与硬件描述
  glsl: "glsl",
  vert: "glsl",
  frag: "glsl",
  comp: "glsl",
  geom: "glsl",
  tesc: "glsl",
  tese: "glsl",
  hlsl: "glsl",
  wgsl: "glsl",
  ll: "llvm",
  mlir: "llvm",
  td: "llvm",
  ptx: "x86asm",
  asm: "x86asm",
  nasm: "x86asm",
  s: "x86asm",
  arm: "armasm",
  v: "verilog",
  sv: "verilog",
  svh: "verilog",
  vhd: "vhdl",
  vhdl: "vhdl",
  wasm: "wasm",
  wat: "wasm",
  // 接口、数据、样式与文档
  proto: "protobuf",
  thrift: "thrift",
  graphql: "graphql",
  gql: "graphql",
  sql: "sql",
  http: "http",
  rest: "http",
  css: "css",
  scss: "scss",
  less: "less",
  html: "xml",
  htm: "xml",
  xhtml: "xml",
  xml: "xml",
  svg: "xml",
  vue: "xml",
  svelte: "xml",
  astro: "xml",
  plist: "xml",
  xaml: "xml",
  csproj: "xml",
  fsproj: "xml",
  vbproj: "xml",
  props: "xml",
  targets: "xml",
  json: "json",
  jsonc: "json",
  json5: "json",
  jsonl: "json",
  ndjson: "json",
  webmanifest: "json",
  yaml: "yaml",
  yml: "yaml",
  toml: "ini",
  ini: "ini",
  cfg: "ini",
  conf: "ini",
  hcl: "ini",
  tf: "ini",
  tfvars: "ini",
  properties: "properties",
  md: "markdown",
  markdown: "markdown",
  mdx: "markdown",
  tex: "latex",
  sty: "latex",
  cls: "latex",
  bib: "latex",
  diff: "diff",
  patch: "diff",
};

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

  const exactCase = CASE_SENSITIVE_BASENAME_LANG[rawBase];
  if (exactCase) return exactCase;

  const base = rawBase.toLowerCase();
  const exact = EXACT_BASENAME_LANG[base];
  if (exact) return exact;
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
    const byExt = EXT_TO_LANG[ext];
    if (byExt) return byExt;
    if (PLAIN_TEXT_EXTS.has(ext)) return null;
  }

  return content ? detectFromContent(content) : null;
}

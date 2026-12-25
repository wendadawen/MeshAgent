// 语法高亮语义增强与方言别名的单一真源词表（由 SYNTAX_ALIASES 自动派生 LANG_ALIAS_MAP，消除双表分叉）。

const words = (s: string): ReadonlySet<string> => new Set(s.split(" "));

export const CODE_SEMANTIC_LANGS = words(
  "python rust typescript javascript cpp c java go kotlin swift csharp scala dart groovy ruby php elixir julia glsl verilog vhdl lua perl",
);

export const BRACKET_ONLY_LANGS = words("json");

export const TWO_SPACE_LANGS = words(
  "javascript typescript json yaml xml html css scss less ruby elixir lua nix haskell",
);

export const SELF_WORDS: Record<string, ReadonlySet<string>> = {
  python: words("self cls"),
  rust: words("self Self super"),
  ruby: words("self"),
  elixir: words("self"),
};

export const THIS_SUPER_LANGS = words(
  "javascript typescript java cpp c csharp dart kotlin scala swift groovy php",
);
export const THIS_SUPER_SET = words("this super");

export const BUILTIN_TYPES: Record<string, ReadonlySet<string>> = {
  python: words(
    "int float str bytes bool list dict tuple set frozenset object type complex bytearray memoryview range slice Any Optional Union Sequence Mapping MutableMapping Iterable Iterator Callable Final Literal Protocol TypeVar Generic ClassVar Annotated Self Never NoReturn Exception BaseException ValueError TypeError RuntimeError KeyError IndexError AttributeError NotImplementedError OSError",
  ),
  rust: words(
    "u8 u16 u32 u64 u128 usize i8 i16 i32 i64 i128 isize f32 f64 bool char str String Vec Option Result Box Arc Rc Cell RefCell Mutex RwLock HashMap HashSet BTreeMap BTreeSet Path PathBuf Pin Future Cow",
  ),
  typescript: words(
    "string number boolean void never unknown any bigint symbol object Promise Record Array ReadonlyArray Map Set WeakMap WeakSet Partial Required Pick Omit Readonly ReturnType Parameters Error",
  ),
  javascript: words("Promise Array Map Set WeakMap WeakSet Error RegExp"),
  cpp: words(
    "void bool char short int long float double size_t ssize_t ptrdiff_t int8_t int16_t int32_t int64_t uint8_t uint16_t uint32_t uint64_t uintptr_t intptr_t half bfloat16 __nv_bfloat16 dim3 cudaStream_t cudaError_t string vector map unordered_map set pair tuple optional variant span unique_ptr shared_ptr weak_ptr array",
  ),
  c: words(
    "void bool char short int long float double size_t ssize_t ptrdiff_t int8_t int16_t int32_t int64_t uint8_t uint16_t uint32_t uint64_t uintptr_t",
  ),
  go: words(
    "bool byte rune string error any int int8 int16 int32 int64 uint uint8 uint16 uint32 uint64 uintptr float32 float64 complex64 complex128",
  ),
};

export const CONTROL_WORDS = words(
  "if elif else for while return yield await assert del except raise with match case switch catch sizeof typeof decltype alignof static_assert and or not in is lambda from import as new delete throw",
);

export const SKIP_HLJS_CLASSES = words(
  "hljs-comment hljs-string hljs-regexp hljs-number hljs-literal hljs-quote hljs-doctag hljs-meta hljs-title hljs-keyword hljs-built_in hljs-type hljs-symbol hljs-template-tag hljs-tag hljs-attr hljs-attribute hljs-name hljs-selector-tag hljs-selector-class hljs-selector-id hljs-section",
);

/** 供文件预览、Markdown 代码块与语义增强共用的唯一方言别名表（覆盖 XPU/CUDA/HIP/Metal/Triton/MLIR/PTX/TOML 等）。 */
export const SYNTAX_ALIASES: Record<string, string[]> = {
  cpp: [
    "cc",
    "cxx",
    "c++",
    "h",
    "hh",
    "hpp",
    "hxx",
    "h++",
    "ipp",
    "tpp",
    "inl",
    "ixx",
    "cppm",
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
  ],
  python: [
    "py",
    "pyi",
    "pyw",
    "pyx",
    "pxd",
    "triton",
    "mojo",
    "cython",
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
  rust: ["rs", "zig"],
  javascript: ["js", "mjs", "cjs", "jsx", "sol"],
  typescript: ["ts", "mts", "cts", "tsx"],
  csharp: ["cs"],
  kotlin: ["kt", "kts"],
  ruby: ["rb"],
  elixir: ["ex", "exs"],
  julia: ["jl"],
};

/** 由 `SYNTAX_ALIASES` 单源自动反演的别名 → 规范语言映射。 */
export const LANG_ALIAS_MAP: Readonly<Record<string, string>> = Object.freeze(
  Object.fromEntries(
    Object.entries(SYNTAX_ALIASES).flatMap(([canonical, aliases]) =>
      aliases.map((alias) => [alias.toLowerCase(), canonical] as const),
    ),
  ),
);

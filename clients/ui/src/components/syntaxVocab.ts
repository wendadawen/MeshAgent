// 语法高亮语义增强用的语言词表与别名表（紧凑单源，供 syntaxEnhance.ts 消费）。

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

export const LANG_ALIAS_MAP: Record<string, string> = {
  py: "python",
  pyi: "python",
  pyw: "python",
  pyx: "python",
  triton: "python",
  mojo: "python",
  ts: "typescript",
  tsx: "typescript",
  mts: "typescript",
  cts: "typescript",
  js: "javascript",
  jsx: "javascript",
  mjs: "javascript",
  cjs: "javascript",
  rs: "rust",
  cc: "cpp",
  cxx: "cpp",
  hpp: "cpp",
  hxx: "cpp",
  hh: "cpp",
  cu: "cpp",
  cuh: "cpp",
  cuda: "cpp",
  xpu: "cpp",
  xh: "cpp",
  hip: "cpp",
  metal: "cpp",
  h: "c",
  cs: "csharp",
  kt: "kotlin",
  kts: "kotlin",
  rb: "ruby",
  ex: "elixir",
  exs: "elixir",
  jl: "julia",
  jsonc: "json",
  json5: "json",
};

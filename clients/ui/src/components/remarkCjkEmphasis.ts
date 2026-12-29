// CJK 友好强调定界 remark 插件：修正 CommonMark 在「汉字 + ** + 全角标点」处的左右边界误判。
//
// 纯词法层扩展（仅作用于 `*` 序列并委托给 micromark 内置 attention 解析器），
// 绝不向正文插入零宽空格，避免污染复制文本、搜索结果或代码块/公式内容。

interface MicromarkPoint {
  offset: number;
}

interface MicromarkToken {
  type: string;
  start: MicromarkPoint;
  end: MicromarkPoint;
  _open?: boolean;
  _close?: boolean;
}

type MicromarkEvent = ["enter" | "exit", MicromarkToken, MicromarkContext];

interface MicromarkConstruct {
  name?: string;
  add?: "before" | "after";
  tokenize?: (
    this: MicromarkContext,
    effects: MicromarkEffects,
    ok: MicromarkState,
    nok?: MicromarkState,
  ) => MicromarkState;
  resolveAll?: (events: MicromarkEvent[], context: MicromarkContext) => MicromarkEvent[];
}

interface MicromarkEffects {
  enter(type: string): MicromarkToken;
  exit(type: string): MicromarkToken;
  consume(code: number | null): void;
  check(construct: MicromarkConstruct, ok: MicromarkState, nok?: MicromarkState): MicromarkState;
}

type MicromarkState = (code: number | null) => MicromarkState | undefined;

interface MicromarkContext {
  previous: number | null;
  events?: MicromarkEvent[];
  parser: {
    constructs: {
      attentionMarkers: { null: number[] };
      insideSpan: { null: MicromarkConstruct[] };
    };
  };
}

interface MicromarkExtension {
  text?: Record<number, MicromarkConstruct>;
}

interface RemarkDataBucket {
  micromarkExtensions?: MicromarkExtension[];
}

interface RemarkProcessorLike {
  data(): object;
}

const ASTERISK = 42;
const DOT = 46;
const SLASH = 47;
const BACKSLASH = 92;
const UNDERSCORE = 95;
const TILDE = 126;

function isAsciiPathExtStart(code: number | null): boolean {
  if (code === null) return false;
  return (
    code === UNDERSCORE ||
    (code >= 48 && code <= 57) ||
    (code >= 65 && code <= 90) ||
    (code >= 97 && code <= 122)
  );
}

const dotThenIdentCheck: MicromarkConstruct = {
  tokenize(effects, ok, nok) {
    return (code) => {
      if (code !== DOT) return nok ? nok(code) : ok(code);
      effects.enter("data");
      effects.consume(code);
      return (next) => {
        effects.exit("data");
        return isAsciiPathExtStart(next) ? ok(next) : nok ? nok(next) : ok(next);
      };
    };
  },
};
const CJK_RE = /[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}]/u;
const UNICODE_PUNCT_RE = /[\p{P}\p{S}]/u;

function isWhitespaceOrEof(code: number | null): boolean {
  if (code === null || code < 0) return true;
  return (
    code === 9 ||
    code === 10 ||
    code === 12 ||
    code === 13 ||
    code === 32 ||
    code === 160 ||
    code === 0x3000
  );
}

function classify(code: number | null): 0 | 1 | 2 {
  if (isWhitespaceOrEof(code)) return 1;
  const c = code as number;
  // ASCII 快路径：避免每个 `*` 定界符前后都分配单字符并执行 Unicode 属性正则。
  if (c < 128) {
    if ((c >= 48 && c <= 57) || (c >= 65 && c <= 90) || (c >= 97 && c <= 122)) return 0;
    return 2;
  }
  if (c >= 0x4e00 && c <= 0x9fff) return 0;
  if (
    (c >= 0x3000 && c <= 0x303f) ||
    (c >= 0xff01 && c <= 0xff60) ||
    (c >= 0xffe0 && c <= 0xffe6) ||
    (c >= 0x2018 && c <= 0x201f) ||
    c === 0x2026 ||
    c === 0x2014
  ) {
    return 2;
  }
  const ch = String.fromCodePoint(c);
  if (UNICODE_PUNCT_RE.test(ch)) return 2;
  return 0;
}

function isCjkIdeograph(code: number | null): boolean {
  if (code === null || code < 0) return false;
  if (code >= 0x4e00 && code <= 0x9fff) return true;
  if (code < 0x3040) return false;
  return CJK_RE.test(String.fromCodePoint(code));
}

function isCjkPunct(code: number | null): boolean {
  if (code === null || code < 0x2014) return false;
  return (
    (code >= 0x3000 && code <= 0x303f) ||
    (code >= 0xff01 && code <= 0xff60) ||
    (code >= 0xffe0 && code <= 0xffe6) ||
    (code >= 0x2018 && code <= 0x201f) ||
    code === 0x2026 ||
    code === 0x2014
  );
}

const cjkAsteriskAttention: MicromarkConstruct = {
  name: "cjkAttention",
  add: "before",
  tokenize(effects, ok) {
    const attentionMarkers = this.parser.constructs.attentionMarkers.null;
    const previous = this.previous;
    const before = classify(previous);

    const inside: MicromarkState = (code) => {
      if (code === ASTERISK) {
        effects.consume(code);
        return inside;
      }
      const token = effects.exit("attentionSequence");
      const after = classify(code);
      const cjkOpenBoost = after === 2 && (isCjkIdeograph(previous) || isCjkPunct(code));
      const cjkCloseBoost = before === 2 && (isCjkIdeograph(code) || isCjkPunct(previous));

      const open =
        after === 0 ||
        (after === 2 && before !== 0) ||
        cjkOpenBoost ||
        (code !== null &&
          attentionMarkers.includes(code) &&
          code !== ASTERISK &&
          code !== UNDERSCORE);
      const close =
        before === 0 ||
        (before === 2 && after !== 0) ||
        cjkCloseBoost ||
        (previous !== null &&
          attentionMarkers.includes(previous) &&
          previous !== ASTERISK &&
          previous !== UNDERSCORE);

      token._open = open;
      token._close = close;
      return ok(code);
    };

    return (code) => {
      effects.enter("attentionSequence");
      return inside(code);
    };
  },
  resolveAll(events, context) {
    const builtin = context.parser.constructs.insideSpan.null.find(
      (item) => item.name === "attention" && typeof item.resolveAll === "function",
    );
    return builtin?.resolveAll ? builtin.resolveAll(events, context) : events;
  },
};

const cjkTildeStrikethrough: MicromarkConstruct = {
  name: "cjkStrikethrough",
  add: "before",
  tokenize(effects, ok, nok) {
    const previous = this.previous;
    const events = this.events ?? [];
    const before = classify(previous);
    let size = 0;

    const more: MicromarkState = (code) => {
      if (code === TILDE) {
        if (size >= 2) return nok ? nok(code) : ok(code);
        effects.consume(code);
        size += 1;
        return more;
      }
      if (size !== 2) return nok ? nok(code) : ok(code);
      const token = effects.exit("strikethroughSequenceTemporary");
      const after = classify(code);
      const cjkOpenBoost = after === 2 && (isCjkIdeograph(previous) || isCjkPunct(code));
      const cjkCloseBoost = before === 2 && (isCjkIdeograph(code) || isCjkPunct(previous));
      token._open = after === 0 || (after === 2 && before !== 0) || cjkOpenBoost;
      token._close = before === 0 || (before === 2 && after !== 0) || cjkCloseBoost;
      return ok(code);
    };

    return (code) => {
      const lastType = events[events.length - 1]?.[1].type;
      if (previous === TILDE && lastType !== "characterEscape") {
        return nok ? nok(code) : ok(code);
      }
      effects.enter("strikethroughSequenceTemporary");
      return more(code);
    };
  },
  resolveAll(events, context) {
    const builtin = context.parser.constructs.insideSpan.null.find(
      (item) => item.name === "strikethrough" && typeof item.resolveAll === "function",
    );
    return builtin?.resolveAll ? builtin.resolveAll(events, context) : events;
  },
};

/** 保护路径与代码魔术名中的 `_`/`__`（如 `pkg/__init__.py`、`__pycache__/`、`self.__dict__`），避免误解析成加粗/斜体。 */
const pathSafeUnderscoreAttention: MicromarkConstruct = {
  name: "pathSafeUnderscore",
  add: "before",
  tokenize(effects, ok) {
    const attentionMarkers = this.parser.constructs.attentionMarkers.null;
    const previous = this.previous;
    const before = classify(previous);

    const inside: MicromarkState = (code) => {
      if (code === UNDERSCORE) {
        effects.consume(code);
        return inside;
      }
      const token = effects.exit("attentionSequence");
      const after = classify(code);
      const open =
        after === 0 ||
        (after === 2 && before !== 0) ||
        (code !== null &&
          attentionMarkers.includes(code) &&
          code !== ASTERISK &&
          code !== UNDERSCORE);
      const close =
        before === 0 ||
        (before === 2 && after !== 0) ||
        (previous !== null &&
          attentionMarkers.includes(previous) &&
          previous !== ASTERISK &&
          previous !== UNDERSCORE);
      token._open =
        Boolean(open && (before !== 0 || !close)) &&
        previous !== SLASH &&
        previous !== BACKSLASH &&
        previous !== DOT;
      const canCloseBase =
        Boolean(close && (after !== 0 || !open)) && code !== SLASH && code !== BACKSLASH;
      if (canCloseBase && code === DOT) {
        return effects.check(
          dotThenIdentCheck,
          (next) => {
            token._close = false;
            return ok(next);
          },
          (next) => {
            token._close = true;
            return ok(next);
          },
        )(code);
      }
      token._close = canCloseBase;
      return ok(code);
    };

    return (code) => {
      effects.enter("attentionSequence");
      return inside(code);
    };
  },
  resolveAll(events, context) {
    const builtin = context.parser.constructs.insideSpan.null.find(
      (item) => item.name === "attention" && typeof item.resolveAll === "function",
    );
    return builtin?.resolveAll ? builtin.resolveAll(events, context) : events;
  },
};

const cjkAttentionExtension: MicromarkExtension = {
  text: {
    [ASTERISK]: cjkAsteriskAttention,
    [UNDERSCORE]: pathSafeUnderscoreAttention,
    [TILDE]: cjkTildeStrikethrough,
  },
};

/** 挂载到 `remarkPlugins`，修复中文紧邻 `**`/`*`/`~~` 错配并保护路径/魔术名中的 `_`/`__`。 */
export function remarkCjkEmphasis(this: RemarkProcessorLike): void {
  const data = this.data() as RemarkDataBucket;
  const list = (data.micromarkExtensions ??= []);
  list.push(cjkAttentionExtension);
}

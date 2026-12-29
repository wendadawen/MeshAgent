// 复用 TypeScript Scanner 的 JS/TS 注释剥离与字符串字面量区间提取辅助。

const REGEX_PREV_KEYWORDS = new Set([
  "return",
  "throw",
  "case",
  "default",
  "typeof",
  "void",
  "delete",
  "in",
  "instanceof",
  "new",
  "of",
  "await",
  "yield",
  "else",
  "do",
]);
const COND_KEYWORDS = new Set(["if", "while", "for", "with"]);
const EXPR_BRACE_PREV_KEYWORDS = new Set([
  "return",
  "throw",
  "case",
  "yield",
  "await",
  "new",
  "in",
  "of",
  "typeof",
  "void",
  "delete",
]);

function makeRegexPrevKinds(ts) {
  const K = ts.SyntaxKind;
  return new Set([
    K.OpenParenToken,
    K.OpenBracketToken,
    K.OpenBraceToken,
    K.CommaToken,
    K.SemicolonToken,
    K.ColonToken,
    K.QuestionToken,
    K.EqualsToken,
    K.PlusEqualsToken,
    K.MinusEqualsToken,
    K.AsteriskEqualsToken,
    K.SlashEqualsToken,
    K.PercentEqualsToken,
    K.AsteriskAsteriskEqualsToken,
    K.LessThanLessThanEqualsToken,
    K.GreaterThanGreaterThanEqualsToken,
    K.GreaterThanGreaterThanGreaterThanEqualsToken,
    K.AmpersandEqualsToken,
    K.BarEqualsToken,
    K.CaretEqualsToken,
    K.AmpersandAmpersandEqualsToken,
    K.BarBarEqualsToken,
    K.QuestionQuestionEqualsToken,
    K.EqualsGreaterThanToken,
    K.EqualsEqualsToken,
    K.EqualsEqualsEqualsToken,
    K.ExclamationEqualsToken,
    K.ExclamationEqualsEqualsToken,
    K.LessThanToken,
    K.GreaterThanToken,
    K.LessThanEqualsToken,
    K.GreaterThanEqualsToken,
    K.PlusToken,
    K.MinusToken,
    K.AsteriskToken,
    K.PercentToken,
    K.AsteriskAsteriskToken,
    K.LessThanLessThanToken,
    K.GreaterThanGreaterThanToken,
    K.GreaterThanGreaterThanGreaterThanToken,
    K.AmpersandToken,
    K.BarToken,
    K.CaretToken,
    K.AmpersandAmpersandToken,
    K.BarBarToken,
    K.QuestionQuestionToken,
    K.ExclamationToken,
    K.TildeToken,
    K.DotDotDotToken,
  ]);
}

/** 剥离 JS/TS 注释并可选收集真实字符串/模板区间（精准区分属性除号、正则、条件圆括号、块花括号与模板嵌套）。 */
export function stripJsComments(ts, src, outStrRanges = null) {
  const K = ts.SyntaxKind;
  const regexPrevKinds = makeRegexPrevKinds(ts);
  const scanner = ts.createScanner(
    ts.ScriptTarget.Latest,
    false,
    ts.LanguageVariant.Standard,
    src,
  );
  const tplDepth = [];
  const parenStack = [];
  const braceStack = [];
  let regexAllowed = true;
  let prevDot = false;
  let prevKind = K.Unknown;
  let prevText = "";
  let out = "";
  const recordStr = (tok) => {
    if (
      outStrRanges &&
      (tok === K.StringLiteral ||
        tok === K.NoSubstitutionTemplateLiteral ||
        tok === K.TemplateHead ||
        tok === K.TemplateMiddle ||
        tok === K.TemplateTail)
    ) {
      outStrRanges.push({
        start: out.length,
        end: out.length + scanner.getTokenText().length,
        text: scanner.getTokenValue(),
      });
    }
  };
  for (;;) {
    let tok = scanner.scan();
    if (tok === K.EndOfFileToken) break;
    if (tok === K.SingleLineCommentTrivia || tok === K.MultiLineCommentTrivia) {
      out += scanner.getTokenText().replace(/[^\n]/g, " ");
      continue;
    }
    if ((tok === K.SlashToken || tok === K.SlashEqualsToken) && regexAllowed) {
      tok = scanner.reScanSlashToken();
    } else if (
      tok === K.CloseBraceToken &&
      tplDepth.length > 0 &&
      tplDepth[tplDepth.length - 1] === 0
    ) {
      tok = scanner.reScanTemplateToken(false);
      if (tok === K.TemplateTail) tplDepth.pop();
      recordStr(tok);
      const text = scanner.getTokenText();
      out += text;
      regexAllowed = tok === K.TemplateMiddle;
      prevDot = false;
      prevKind = tok;
      prevText = text;
      continue;
    } else if (tok === K.TemplateHead) {
      tplDepth.push(0);
      recordStr(tok);
      const text = scanner.getTokenText();
      out += text;
      regexAllowed = true;
      prevDot = false;
      prevKind = tok;
      prevText = text;
      continue;
    }
    recordStr(tok);
    const text = scanner.getTokenText();
    out += text;
    if (tok === K.WhitespaceTrivia || tok === K.NewLineTrivia) continue;
    if (tok === K.OpenParenToken) {
      parenStack.push(!prevDot && COND_KEYWORDS.has(prevText));
      regexAllowed = true;
    } else if (tok === K.CloseParenToken) {
      regexAllowed = parenStack.pop() ?? false;
    } else if (tok === K.OpenBraceToken) {
      if (tplDepth.length > 0) tplDepth[tplDepth.length - 1] += 1;
      const isExpr =
        (regexPrevKinds.has(prevKind) &&
          prevKind !== K.OpenBraceToken &&
          prevKind !== K.SemicolonToken &&
          prevKind !== K.ColonToken) ||
        (!prevDot && EXPR_BRACE_PREV_KEYWORDS.has(prevText));
      braceStack.push(isExpr);
      regexAllowed = true;
    } else if (tok === K.CloseBraceToken) {
      if (tplDepth.length > 0) tplDepth[tplDepth.length - 1] -= 1;
      regexAllowed = !(braceStack.pop() ?? false);
    } else {
      regexAllowed =
        regexPrevKinds.has(tok) || (!prevDot && REGEX_PREV_KEYWORDS.has(text));
    }
    prevDot = tok === K.DotToken || tok === K.QuestionDotToken;
    prevKind = tok;
    prevText = text;
  }
  return out;
}

export function unescapeStr(body) {
  return body.replace(
    /\\(\\|u\{([0-9a-fA-F]+)\}|u([0-9a-fA-F]{4})|x([0-9a-fA-F]{2})|.)/g,
    (m, g1, uBrace, u4, x2) => {
      if (g1 === "\\") return "\\";
      if (uBrace || u4 || x2) {
        const cp = Number.parseInt(uBrace ?? u4 ?? x2, 16);
        return Number.isFinite(cp) && cp <= 0x10ffff
          ? String.fromCodePoint(cp)
          : m;
      }
      return g1 === "n" ? "\n" : g1 === "r" ? "\r" : g1 === "t" ? "\t" : g1;
    },
  );
}

export function joinStringLiterals(code, isRust) {
  let out = "";
  const re = isRust
    ? /r(#*)"([\s\S]*?)"\1|"((?:\\.|[^"\\])*)"/g
    : /"((?:\\.|[^"\\])*)"|'((?:\\.|[^'\\])*)'/g;
  for (const m of code.matchAll(re)) {
    out += isRust ? (m[2] ?? unescapeStr(m[3])) : unescapeStr(m[1] ?? m[2]);
  }
  return out;
}

// 外部 MCP 启动参数与环境变量解析/序列化工具（与服务端 gateway/mcp.rs 校验规则对齐）。

const ENV_KEY_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;
const MAX_ENV_KEY_LEN = 128;

/** 与服务端 FORBIDDEN_ENV_KEYS 一致，提交前拦截动态链接器注入。 */
const FORBIDDEN_MCP_ENV = new Set([
  "LD_PRELOAD",
  "LD_LIBRARY_PATH",
  "LD_AUDIT",
  "DYLD_INSERT_LIBRARIES",
  "DYLD_LIBRARY_PATH",
  "DYLD_FRAMEWORK_PATH",
  "DYLD_FORCE_FLAT_NAMESPACE",
]);

/** 支持单双引号与反斜杠转义的参数解析；引号外仅转义空白/引号/反斜杠、双引号内仅转义 `\"` 与 `\\`，保留 Windows 路径与正则并拦截末尾孤立反斜杠与空字节。 */
export function parseShellArgs(raw: string): { args: string[]; error: string | null } {
  if (raw.includes("\0")) return { args: [], error: "参数不能包含空字节" };
  const args: string[] = [];
  let cur = "";
  let inToken = false;
  let quote: '"' | "'" | null = null;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (ch === undefined) break;
    if (quote) {
      const next = raw[i + 1];
      if (ch === "\\" && quote === '"' && (next === '"' || next === "\\")) {
        cur += next;
        i += 1;
      } else if (ch === quote) {
        quote = null;
      } else {
        cur += ch;
      }
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      inToken = true;
    } else if (ch === "\\") {
      const next = raw[i + 1];
      if (next === undefined) {
        return { args: [], error: "参数末尾存在未转义的反斜杠" };
      }
      if (/\s/.test(next) || next === '"' || next === "'" || next === "\\") {
        cur += next;
        i += 1;
      } else {
        cur += ch;
      }
      inToken = true;
    } else if (/\s/.test(ch)) {
      if (inToken) {
        args.push(cur);
        cur = "";
        inToken = false;
      }
    } else {
      cur += ch;
      inToken = true;
    }
  }
  if (quote) return { args: [], error: "参数存在未闭合的引号" };
  if (inToken) args.push(cur);
  return { args, error: null };
}

export function formatShellArgs(args: string[]): string {
  return args
    .map((arg) =>
      /[\s"'\\]/.test(arg) || arg === "" ? `"${arg.replace(/([\\"])/g, "\\$1")}"` : arg,
    )
    .join(" ");
}

export function parseEnvLines(
  raw: string,
  opts?: { caseInsensitive?: boolean },
): { entries: [string, string][]; error: string | null } {
  const entries: [string, string][] = [];
  const seen = new Set<string>();
  const lines = raw.split(/\r?\n/);
  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx] ?? "";
    if (!line.trim()) continue;
    const eq = line.indexOf("=");
    if (eq <= 0) {
      return { entries: [], error: `第 ${idx + 1} 行环境变量格式错误，请使用 KEY=VALUE` };
    }
    const k = line.slice(0, eq).trim();
    const v = line.slice(eq + 1);
    if (k.length > MAX_ENV_KEY_LEN) {
      return {
        entries: [],
        error: `第 ${idx + 1} 行环境变量名「${k}」长度不能超过 ${MAX_ENV_KEY_LEN} 个字符`,
      };
    }
    if (!ENV_KEY_RE.test(k)) {
      return { entries: [], error: `第 ${idx + 1} 行环境变量名「${k}」无效` };
    }
    if (FORBIDDEN_MCP_ENV.has(k.toUpperCase())) {
      return {
        entries: [],
        error: `第 ${idx + 1} 行不允许配置受限环境变量「${k}」`,
      };
    }
    if (v.includes("\0")) {
      return {
        entries: [],
        error: `第 ${idx + 1} 行环境变量「${k}」的值不能包含空字节`,
      };
    }
    const canonical = opts?.caseInsensitive ? k.toUpperCase() : k;
    if (seen.has(canonical)) {
      return {
        entries: [],
        error: `第 ${idx + 1} 行环境变量名「${k}」重复`,
      };
    }
    seen.add(canonical);
    entries.push([k, v]);
  }
  return { entries, error: null };
}

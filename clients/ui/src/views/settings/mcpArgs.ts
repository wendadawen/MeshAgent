// 外部 MCP 启动参数与环境变量解析/序列化工具（从 MorePages.tsx 拆出以保持单文件精简）。

const ENV_KEY_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;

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

/** 支持单双引号与反斜杠转义的参数解析；双引号内仅转义 `\"` 与 `\\`（与 `formatShellArgs` 对称），不破坏 Windows 路径与正则。 */
export function parseShellArgs(raw: string): { args: string[]; error: string | null } {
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
    } else if (ch === "\\" && i + 1 < raw.length) {
      cur += raw[i + 1];
      i += 1;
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

export function parseEnvLines(raw: string): { entries: [string, string][]; error: string | null } {
  const entries: [string, string][] = [];
  const lines = raw.split("\n");
  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx] ?? "";
    if (!line.trim()) continue;
    const eq = line.indexOf("=");
    if (eq <= 0) {
      return { entries: [], error: `第 ${idx + 1} 行环境变量格式错误，请使用 KEY=VALUE` };
    }
    const k = line.slice(0, eq).trim();
    const v = line.slice(eq + 1);
    if (!ENV_KEY_RE.test(k)) {
      return { entries: [], error: `第 ${idx + 1} 行环境变量名「${k}」无效` };
    }
    if (FORBIDDEN_MCP_ENV.has(k.toUpperCase())) {
      return {
        entries: [],
        error: `第 ${idx + 1} 行不允许配置受限环境变量「${k}」`,
      };
    }
    entries.push([k, v]);
  }
  return { entries, error: null };
}

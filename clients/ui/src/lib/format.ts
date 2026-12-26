// 零状态纯格式化工具：字节、时间、时长、Token、路径、文件行号引用、版本号、安全 URL 校验与协议领域展示函数。

import type { ModelInfo, ProviderKind, Session, SessionStatus } from "../protocol";

const pad2 = (n: number) => String(n).padStart(2, "0");

function toValidDate(ts: number): Date | null {
  if (!Number.isFinite(ts)) return null;
  const d = new Date(ts);
  return Number.isNaN(d.getTime()) ? null : d;
}

/** 按本地自然日计算相差天数（经 setUTCFullYear 消除夏令时与公元 0..99 年 1900 偏移）。 */
function calendarDaysAgo(d: Date, n: Date): number {
  const utcD = new Date(0);
  utcD.setUTCFullYear(d.getFullYear(), d.getMonth(), d.getDate());
  const utcN = new Date(0);
  utcN.setUTCFullYear(n.getFullYear(), n.getMonth(), n.getDate());
  return Math.round((utcN.getTime() - utcD.getTime()) / 86_400_000);
}

export function clock(ts: number): string {
  const d = toValidDate(ts);
  if (!d) return "—";
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

export function fullTime(ts: number): string {
  const d = toValidDate(ts);
  if (!d) return "—";
  const year = String(d.getFullYear()).padStart(4, "0");
  return `${year}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

/** 「刚刚 / 3 分钟前 / 2 小时前 / 昨天 19:28 / 4 天前」 */
export function relAgo(ts: number, now: number): string {
  const d = toValidDate(ts);
  const n = toValidDate(now);
  if (!d || !n) return "—";
  const s = (now - ts) / 1000;
  if (!Number.isFinite(s) || s < 45) return "刚刚";
  // 59m30s 起直接进位为「1 小时前」，避免输出「60 分钟前」。
  if (s < 3570) return `${Math.max(1, Math.round(s / 60))} 分钟前`;
  if (s < 86400) return `${Math.max(1, Math.floor(s / 3600))} 小时前`;
  const daysAgo = calendarDaysAgo(d, n);
  if (daysAgo <= 0) return `${Math.max(1, Math.floor(s / 3600))} 小时前`;
  if (daysAgo === 1) return `昨天 ${clock(ts)}`;
  return `${daysAgo} 天前`;
}

const MAX_TIMEOUT_DELAY_MS = 2_147_483_647;
const MONTH_MS = 30 * 86_400_000;

/** 按 UTF-16 码元上限安全截断字符串：若末位落在高代理区（0xD800..0xDBFF）则回退 1 位，避免劈断代理对。 */
export function sliceUtf16Safe(text: string, maxUnits: number): string {
  if (maxUnits <= 0) return "";
  if (text.length <= maxUnits) return text;
  const last = text.charCodeAt(maxUnits - 1);
  return last >= 0xd800 && last <= 0xdbff ? text.slice(0, maxUnits - 1) : text.slice(0, maxUnits);
}

/** 计算 `relAgo(ts, now)` 下一次真正发生文案跳变所需的毫秒数，非有限时间戳返回 null，封顶 32 位定时上限。 */
export function nextRelAgoDelayMs(ts: number, now: number): number | null {
  const d = toValidDate(ts);
  const n = toValidDate(now);
  if (!d || !n) return null;
  const rawAge = now - ts;
  if (!Number.isFinite(rawAge)) return null;
  if (rawAge >= 86_400_000) {
    // 跨日后文案按本地自然日跳变，精确定位到下一个本地零点。
    const nextMidnight = new Date(n.getFullYear(), n.getMonth(), n.getDate() + 1).getTime();
    return Math.min(MAX_TIMEOUT_DELAY_MS, Math.max(50, nextMidnight - now + 50));
  }
  let nextBoundary: number;
  if (rawAge < 45_000) {
    nextBoundary = 45_000;
  } else if (rawAge < 3_570_000) {
    const curMin = Math.max(1, Math.round(rawAge / 60_000));
    nextBoundary = Math.min(3_570_000, (curMin + 0.5) * 60_000);
  } else {
    const curHour = Math.max(1, Math.floor(rawAge / 3_600_000));
    nextBoundary = (curHour + 1) * 3_600_000;
  }
  return Math.min(MAX_TIMEOUT_DELAY_MS, Math.max(50, nextBoundary - rawAge + 50));
}

/** 侧栏行尾：「刚刚 / 3 分钟 / 2 小时 / 昨天 / 4 天 / 2 个月」 */
export function relShort(ts: number, now: number): string {
  const d = toValidDate(ts);
  const n = toValidDate(now);
  if (!d || !n) return "—";
  const s = (now - ts) / 1000;
  if (!Number.isFinite(s) || s < 60) return "刚刚";
  if (s < 3600) return `${Math.floor(s / 60)} 分钟`;
  if (s < 86400) return `${Math.floor(s / 3600)} 小时`;
  const daysAgo = calendarDaysAgo(d, n);
  if (daysAgo <= 0) return `${Math.max(1, Math.floor(s / 3600))} 小时`;
  if (daysAgo === 1) return "昨天";
  if (daysAgo < 30) return `${daysAgo} 天`;
  return `${Math.floor(daysAgo / 30)} 个月`;
}

/** 极简紧凑相对时间：「<1m / 3m / 2h / 4d / 2mo」 */
export function relCompact(ts: number, now: number): string {
  if (!toValidDate(ts) || !toValidDate(now)) return "—";
  const diff = now - ts;
  if (!Number.isFinite(diff)) return "—";
  const s = Math.max(0, diff / 1000);
  if (s < 60) return "<1m";
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  if (s < 86400 * 30) return `${Math.floor(s / 86400)}d`;
  return `${Math.floor(s / (86400 * 30))}mo`;
}

/** 计算 `relCompact(ts, now)` 下一次跳变所需毫秒数，非有限时间戳返回 null，封顶 32 位定时上限。 */
export function nextRelCompactDelayMs(ts: number, now: number): number | null {
  if (!toValidDate(ts) || !toValidDate(now)) return null;
  const rawAge = now - ts;
  if (!Number.isFinite(rawAge)) return null;
  let nextBoundary: number;
  if (rawAge < 60_000) {
    nextBoundary = 60_000;
  } else if (rawAge < 3_600_000) {
    nextBoundary = (Math.floor(rawAge / 60_000) + 1) * 60_000;
  } else if (rawAge < 86_400_000) {
    nextBoundary = (Math.floor(rawAge / 3_600_000) + 1) * 3_600_000;
  } else if (rawAge < MONTH_MS) {
    nextBoundary = (Math.floor(rawAge / 86_400_000) + 1) * 86_400_000;
  } else {
    nextBoundary = (Math.floor(rawAge / MONTH_MS) + 1) * MONTH_MS;
  }
  return Math.min(MAX_TIMEOUT_DELAY_MS, Math.max(50, nextBoundary - rawAge + 50));
}

/** 「42 秒 / 2 分 06 秒 / 1 小时 5 分」 */
export function duration(ms: number): string {
  const s = Number.isFinite(ms) ? Math.max(0, Math.round(ms / 1000)) : 0;
  if (s < 60) return `${s} 秒`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} 分 ${pad2(s % 60)} 秒`;
  return `${Math.floor(m / 60)} 小时 ${m % 60} 分`;
}

/** 极简紧凑耗时：「850ms / 12s / 4m14s / 1h02m」 */
export function compactDuration(ms: number): string {
  const totalMs = Number.isFinite(ms) ? Math.max(0, Math.round(ms)) : 0;
  if (totalMs < 1000) return `${totalMs}ms`;
  const s = Math.round(totalMs / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m${pad2(s % 60)}s`;
  const h = Math.floor(m / 60);
  if (h >= 24 * 365) return `${Math.floor(h / (24 * 365))}y+`;
  return `${h}h${pad2(m % 60)}m`;
}

/** 实时计时「2:37」 */
export function tick(ms: number): string {
  const s = Number.isFinite(ms) ? Math.max(0, Math.floor(ms / 1000)) : 0;
  return `${Math.floor(s / 60)}:${pad2(s % 60)}`;
}

/** 工具耗时「8.4s / 3m 12s」 */
export function toolDuration(ms: number): string {
  if (!Number.isFinite(ms)) return "0.0s";
  const safeMs = Math.max(0, ms);
  // 先按四舍五入后的十分之一秒判定阈值，杜绝 "60.0s" 与 "1m 60s"。
  const tenths = Math.round(safeMs / 100);
  if (tenths < 600) return `${(tenths / 10).toFixed(1)}s`;
  const totalSecs = Math.round(safeMs / 1000);
  return `${Math.floor(totalSecs / 60)}m ${totalSecs % 60}s`;
}

/** 「今天 20:27 / 昨天 19:28 / 12 月 3 日 09:10」 */
export function dayLabel(ts: number, now: number): string {
  const d = toValidDate(ts);
  const n = toValidDate(now);
  if (!d || !n) return "—";
  const y = new Date(n.getFullYear(), n.getMonth(), n.getDate() - 1);
  const same = (a: Date, b: Date) =>
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate();
  const day = same(d, n)
    ? "今天"
    : same(d, y)
      ? "昨天"
      : `${d.getMonth() + 1} 月 ${d.getDate()} 日`;
  return `${day} ${clock(ts)}`;
}

/** 仅今天/昨天分隔线会在本地次日零点跳变；更早日期永不变化，返回 null 零定时器开销。 */
export function nextDayLabelDelayMs(ts: number, now: number): number | null {
  const d = toValidDate(ts);
  const n = toValidDate(now);
  if (!d || !n) return null;
  const yesterdayStart = new Date(n.getFullYear(), n.getMonth(), n.getDate() - 1).getTime();
  if (ts < yesterdayStart) return null;
  const nextMidnight = new Date(n.getFullYear(), n.getMonth(), n.getDate() + 1).getTime();
  return Math.min(MAX_TIMEOUT_DELAY_MS, Math.max(1000, nextMidnight - now + 50));
}

/** token 数「18.4k / 1.25M」 */
export function tokens(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0";
  const v = Math.round(n);
  if (v < 1000) return String(v);
  // 先按 0.1k 舍入边界判断，避免输出 "1000.0k"。
  if (v < 999_950) return `${(v / 1000).toFixed(1)}k`;
  if (v >= 1e15) return "≥1P";
  return `${(v / 1e6).toFixed(2).replace(/\.0+$|(\.\d*[1-9])0+$/, "$1")}M`;
}

/** 距额度重置的友好倒计时（如「2 小时 20 分后重置」「5 天 18 小时后重置」）。 */
export function formatResetIn(resetsAt: number | null, now: number): string | null {
  if (resetsAt === null || !toValidDate(resetsAt) || !toValidDate(now)) return null;
  const diffMs = resetsAt - now;
  if (!Number.isFinite(diffMs) || diffMs <= 0) return null;
  if (diffMs <= 60_000) return "即将重置";
  const totalMins = Math.floor(diffMs / 60_000);
  const days = Math.floor(totalMins / (60 * 24));
  const hours = Math.floor((totalMins % (60 * 24)) / 60);
  const mins = totalMins % 60;
  if (days > 0) return hours > 0 ? `${days} 天 ${hours} 小时后重置` : `${days} 天后重置`;
  if (hours > 0) return mins > 0 ? `${hours} 小时 ${mins} 分后重置` : `${hours} 小时后重置`;
  return `${mins} 分钟后重置`;
}

/** 上下文上限「256k / 1M」 */
export function limit(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0";
  const rounded = Math.round(n);
  if (rounded < 1000) return String(rounded);
  const k = Math.round(n / 1000);
  return k >= 1000 ? `${Math.round(n / 1e5) / 10}M` : `${k}k`;
}

export function homePath(path: string): string {
  const norm = path.replace(/\\/g, "/");
  return norm
    .replace(/^\/(?:Users|home)\/(?![.]{1,2}(?:\/|$))[^/]+/, "~")
    .replace(/^[A-Za-z]:\/users\/(?![.]{1,2}(?:\/|$))[^/]+/i, "~");
}

/** 长路径只留末尾 n 段：「…/sessions/abc/workspace」 */
export function tailPath(path: string, n = 2): string {
  const raw = homePath(path);
  if (!raw) return "";
  const isUnc = raw.startsWith("//");
  const collapsed = isUnc ? `//${raw.slice(2).replace(/\/+/g, "/")}` : raw.replace(/\/+/g, "/");
  const trimmed = collapsed.replace(/\/+$/, "");
  const norm = trimmed
    ? /^[A-Za-z]:$/.test(trimmed) && collapsed.includes("/")
      ? `${trimmed}/`
      : trimmed
    : isUnc
      ? "//"
      : "/";
  if (n === Number.POSITIVE_INFINITY) return norm;
  const count = Number.isFinite(n) ? Math.max(1, Math.floor(n)) : 2;
  const body = isUnc ? norm.slice(2) : norm;
  const seg = body.split("/");
  return seg.length > count + 1 ? `…/${seg.slice(-count).join("/")}` : norm;
}

export function baseName(path: string): string {
  const trimmed = path.replace(/[/\\]+$/, "");
  if (!trimmed) return path.includes("\\") ? "\\" : "/";
  if (/^[A-Za-z]:$/.test(trimmed)) return path.includes("\\") ? `${trimmed}\\` : `${trimmed}/`;
  const parts = trimmed.split(/[/\\]/);
  return parts[parts.length - 1] || trimmed;
}

const BIDI_DISPLAY_RE = /[\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;
const BIDI_STRIP_RE = /[\u061c\u200b-\u200f\u202a-\u202e\u2060\u2066-\u2069\ufeff]/g;

/** 将 BiDi 方向控制字符转义为 `[U+XXXX]` 可见标记，配合 `<bdi>` 隔离渲染（V50-720）。 */
export function safeBidiText(text: string): string {
  return text.replace(
    BIDI_DISPLAY_RE,
    (ch) => `[U+${(ch.codePointAt(0) ?? 0).toString(16).toUpperCase().padStart(4, "0")}]`,
  );
}

/** 归一化官方额度百分比：非有限值转为 null，其余钳位到 [0, 100]（V50-514）。 */
export function normalizeQuotaPercent(value: number | null | undefined): number | null {
  if (typeof value !== "number" || !Number.isFinite(value)) return null;
  return Math.min(100, Math.max(0, value));
}

/** 构造插入聊天输入框的工作区文件引用（剥离 BiDi 与换行，含可选行号范围）。 */
export function formatFileMention(path: string, line?: number, endLine?: number): string {
  const safePath = path.replace(BIDI_STRIP_RE, "").replace(/[\r\n]+/g, " ");
  const start = line !== undefined && Number.isFinite(line) ? Math.floor(line) : 0;
  if (start <= 0) return `@${safePath}`;
  if (endLine !== undefined && Number.isFinite(endLine) && Math.floor(endLine) > start) {
    return `@${safePath}:L${start}-L${Math.floor(endLine)}`;
  }
  return `@${safePath}:L${start}`;
}

const SEMVER_RE =
  /^[vV]?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;

/** 比较两个语义化版本号（遵循 SemVer 2.0 规则，BigInt 防精度丢失），前者更新返回正数，非法串返回 NaN。 */
export function compareSemver(a: string, b: string): number {
  const parse = (raw: string) => {
    const m = SEMVER_RE.exec(raw.trim());
    if (!m) return null;
    return {
      core: [BigInt(m[1]!), BigInt(m[2]!), BigInt(m[3]!)] as const,
      pre: m[4] ? m[4].split(".") : [],
    };
  };
  const pa = parse(a);
  const pb = parse(b);
  if (!pa || !pb) return Number.NaN;
  for (let i = 0; i < 3; i += 1) {
    if (pa.core[i]! !== pb.core[i]!) return pa.core[i]! < pb.core[i]! ? -1 : 1;
  }
  if (pa.pre.length === 0 && pb.pre.length === 0) return 0;
  if (pa.pre.length === 0) return 1;
  if (pb.pre.length === 0) return -1;
  const preLen = Math.max(pa.pre.length, pb.pre.length);
  for (let i = 0; i < preLen; i += 1) {
    const ai = pa.pre[i];
    const bi = pb.pre[i];
    if (ai === undefined) return -1;
    if (bi === undefined) return 1;
    if (ai === bi) continue;
    const aNum = /^\d+$/.test(ai);
    const bNum = /^\d+$/.test(bi);
    if (aNum && bNum) {
      const ba = BigInt(ai);
      const bb = BigInt(bi);
      if (ba !== bb) return ba < bb ? -1 : 1;
      continue;
    }
    if (aNum !== bNum) return aNum ? -1 : 1;
    return ai < bi ? -1 : 1;
  }
  return 0;
}

const UNSAFE_URL_CHAR_RE = /[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069]/;

/** 校验并解析安全的外部 HTTP(S) URL（阻断控制/BiDi 字符、首尾空白控制符、空/实凭证与非法主机名）。 */
export function parseSafeHttpUrl(raw: string): URL | null {
  if (!raw || UNSAFE_URL_CHAR_RE.test(raw)) return null;
  const clean = raw.trim();
  if (!clean) return null;
  const schemeEnd = clean.indexOf("://");
  if (schemeEnd !== -1) {
    const after = clean.slice(schemeEnd + 3);
    const pathIdx = after.search(/[/?#\\]/);
    const authority = pathIdx === -1 ? after : after.slice(0, pathIdx);
    if (authority.includes("@")) return null;
  }
  try {
    const u = new URL(clean);
    if (!/^https?:$/.test(u.protocol) || u.username || u.password) return null;
    if (u.hostname.endsWith("..")) return null;
    const host = u.hostname.replace(/\.$/, "").trim();
    if (!host || host.startsWith(".") || host.includes("..")) return null;
    return u;
  } catch {
    return null;
  }
}

/** 格式化缓存读写摘要（长格式用于会话信息，短格式用于回合详情，step 用于逐次推理单元格）。 */
export function formatCacheSummary(
  read: number,
  write: number,
  style: "long" | "short" | "step" = "short",
): string | null {
  const safeRead = Number.isFinite(read) && Math.round(read) > 0 ? read : 0;
  const safeWrite = Number.isFinite(write) && Math.round(write) > 0 ? write : 0;
  if (safeRead <= 0 && safeWrite <= 0) return null;
  const labels =
    style === "long"
      ? (["命中 ", "写入 "] as const)
      : style === "step"
        ? (["缓 ", "写 "] as const)
        : (["读 ", "写 "] as const);
  if (safeRead > 0 && safeWrite > 0) {
    return `${labels[0]}${tokens(safeRead)} · ${labels[1]}${tokens(safeWrite)}`;
  }
  if (safeRead > 0) return style === "short" ? tokens(safeRead) : `${labels[0]}${tokens(safeRead)}`;
  return `${labels[1]}${tokens(safeWrite)}`;
}

/** 「v2.4.1」或保留预发布后缀「v1.2.3-beta.1」，非版本号原文返回。 */
export function version(raw: string | null): string {
  const clean = raw?.trim();
  if (!clean) return "未知版本";
  const matched = clean.match(/\d+(?:\.\d+)+(?:-[0-9A-Za-z.-]+)?/)?.[0];
  if (matched) return `v${matched}`;
  if (/^[vV]\d/.test(clean)) return `v${clean.slice(1)}`;
  return clean;
}

/** 格式化文件与日志字节数（B / KB / MB）。 */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes)) return "0 B";
  const b = Math.round(Math.max(0, bytes));
  if (b < 1024) return `${b} B`;
  // 先按 0.1 KB 舍入后再判进位，避免出现 "1024.0 KB"。
  const kb = Math.round((b / 1024) * 10) / 10;
  if (kb < 1024) return `${kb.toFixed(1)} KB`;
  return `${(b / (1024 * 1024)).toFixed(1)} MB`;
}

/** 内存占用「142 MB / 1.2 GB」 */
export function memorySize(bytes: number | null): string {
  if (bytes === null || !Number.isFinite(bytes) || bytes <= 0) return "—";
  const mb = bytes / (1024 * 1024);
  const roundedMb = Math.round(mb);
  if (roundedMb >= 1024) return `${(mb / 1024).toFixed(1)} GB`;
  const kb = Math.max(1, Math.round(bytes / 1024));
  if (kb >= 1024) return `${Math.max(1, roundedMb)} MB`;
  return `${kb} KB`;
}

/** 上下文窗口档位展示标签（如 `200k` → `200K`，`1m` → `1M`）。 */
export function formatContextTier(tier: string | null | undefined): string {
  return tier ? tier.trim().toUpperCase() : "";
}

const CJK_CHAR_RE = /[\u3040-\u30FF\u3400-\u4DBF\u4E00-\u9FFF\uAC00-\uD7AF]/;

/** 流式吐字阶段的轻量 token 估算（中文约 1.5 字/tok，其余字符约 4 字符/tok）。 */
export function estimateTokens(text: string): number {
  if (!text) return 0;
  let cjk = 0;
  let other = 0;
  for (const ch of text) {
    if (CJK_CHAR_RE.test(ch)) cjk += 1;
    else other += 1;
  }
  return cjk / 1.5 + other / 4;
}

/** 格式化生成速率：「~58t/s」（流式估算）或「62t/s」（驱动精确上报）。 */
export function formatTokRate(rate: number, estimated: boolean): string {
  const safe = Number.isFinite(rate) ? Math.max(0, rate) : 0;
  const prefix = estimated ? "~" : "";
  const num = safe >= 9.95 ? String(Math.round(safe)) : safe.toFixed(1);
  return `${prefix}${num}t/s`;
}

/** 窄屏断点媒体查询（与样式层保持单一真源）。 */
export const NARROW_MEDIA_QUERY = "(max-width: 959px)";

/** 当前视口是否处于窄屏布局。 */
export function isNarrowViewport(): boolean {
  return typeof window !== "undefined" && Boolean(window.matchMedia?.(NARROW_MEDIA_QUERY)?.matches);
}

/** 规范化中继地址展示与同步值：去首尾空白、剥离内嵌凭证/查询口令/#fragment（反斜杠亦终止 authority）并收掉末尾斜杠。 */
export function normalizeRelayUrl(raw: string | null | undefined): string {
  const trimmed = (raw ?? "").trim();
  if (!trimmed) return "";
  const noQueryHash = trimmed.split(/[?#]/)[0] ?? "";
  const schemeEnd = noQueryHash.indexOf("://");
  let cleaned = noQueryHash;
  if (schemeEnd !== -1) {
    const afterScheme = schemeEnd + 3;
    const after = noQueryHash.slice(afterScheme);
    const pathStart = after.search(/[/\\]/);
    const authority = pathStart === -1 ? after : after.slice(0, pathStart);
    if (!authority) return "";
    const atIdx = authority.lastIndexOf("@");
    if (atIdx !== -1) {
      const rest = pathStart === -1 ? "" : after.slice(pathStart);
      cleaned = `${noQueryHash.slice(0, afterScheme)}${authority.slice(atIdx + 1)}${rest}`;
    }
  }
  return cleaned.replace(/\/+$/, "");
}

/** 归一化非空标识字符串，非字符串或纯空白返回 undefined。 */
export function cleanId(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

/** Hub 对未命名会话存空标题，界面统一显示占位文字。 */
export function titleOf(session: Pick<Session, "title"> | null | undefined): string {
  return session?.title?.trim() || "新会话";
}

export const VENDOR_NAME: Record<ProviderKind, string> = {
  agy: "Antigravity",
  codex: "Codex",
  claude: "Claude Code",
  mock: "Mock",
};

/** 格式化常驻 CLI 进程的闲置时长与距自动休眠倒计时，供会话信息弹层与后台进程卡片共用。 */
export function idleCountdownText(
  status: SessionStatus,
  lastActiveAt: number,
  now: number,
  idleMinutes: number | null,
  style?: "dot" | "compact",
): string {
  if (status === "running" || status === "waiting_approval") {
    return "运行中";
  }
  const rawIdle = Number.isFinite(now) && Number.isFinite(lastActiveAt) ? now - lastActiveAt : 0;
  const idleMs = Number.isFinite(rawIdle) ? Math.max(0, rawIdle) : 0;
  const compact = style === "compact";
  const elapsed = compact ? compactDuration(idleMs) : duration(idleMs);
  const base = compact ? elapsed : `闲置 ${elapsed}`;
  if (!idleMinutes || !Number.isFinite(idleMinutes) || idleMinutes <= 0) return base;
  const budgetMs = idleMinutes * 60_000;
  if (!Number.isFinite(budgetMs)) return base;
  const remainRaw = budgetMs - idleMs;
  const remainMs = Number.isFinite(remainRaw) ? Math.max(0, remainRaw) : 0;
  if (remainMs === 0) return `${base} · 即将休眠`;
  return compact
    ? `${base} · ${compactDuration(remainMs)} 后休眠`
    : `${base} · 距休眠 ${duration(remainMs)}`;
}

/** 「示例模型 · 256K · medium · Fast」 */
export function modelLabel(
  models: ModelInfo[],
  id: string,
  effort: string | null,
  fast: boolean,
  thinking = false,
  contextTier?: string | null,
): string {
  const parts = [models.find((m) => m.id === id)?.label ?? id];
  const cleanTier = formatContextTier(contextTier);
  if (cleanTier) parts.push(cleanTier);
  if (effort) parts.push(effort);
  if (thinking) parts.push("Thinking");
  if (fast) parts.push("Fast");
  return parts.join(" · ");
}

/** Hub 记录的实际参数「demo-model-a · 256k · medium · fast」转为展示名。 */
export function describeModel(models: ModelInfo[], raw: string): string {
  const [id = raw, ...rest] = raw.split(" · ");
  const tier = rest.find((p) => /^\d+[km]$/i.test(p)) ?? null;
  const lowerSet = new Set(rest.map((p) => p.toLowerCase()));
  const effort =
    rest.find((p) => {
      const low = p.toLowerCase();
      return low !== "fast" && low !== "thinking" && p !== tier;
    }) ?? null;
  return modelLabel(models, id, effort, lowerSet.has("fast"), lowerSet.has("thinking"), tier);
}

/** 驱动下发的参数「demo-model-a · 256K · medium · fast」 */
export function modelParams(
  id: string,
  effort: string | null,
  fast: boolean,
  thinking = false,
  contextTier?: string | null,
): string {
  return [
    id,
    contextTier ? formatContextTier(contextTier) : null,
    effort,
    thinking ? "thinking" : null,
    fast ? "fast" : null,
  ]
    .filter(Boolean)
    .join(" · ");
}

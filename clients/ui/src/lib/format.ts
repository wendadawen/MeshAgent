// 零状态纯格式化工具：字节、时间、时长、Token、路径、文件行号引用、版本号、安全 URL 校验与协议领域展示函数。

import type { ModelInfo, ProviderKind, Session, SessionStatus } from "../protocol";

const pad2 = (n: number) => String(n).padStart(2, "0");

export function clock(ts: number): string {
  const d = new Date(ts);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

export function fullTime(ts: number): string {
  const d = new Date(ts);
  return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${clock(ts)}:${pad2(d.getSeconds())}`;
}

/** 「刚刚 / 3 分钟前 / 2 小时前 / 昨天 19:28 / 4 天前」 */
export function relAgo(ts: number, now: number): string {
  const s = (now - ts) / 1000;
  if (s < 45) return "刚刚";
  if (s < 3600) return `${Math.max(1, Math.round(s / 60))} 分钟前`;
  if (s < 86400) return `${Math.floor(s / 3600)} 小时前`;
  if (s < 172800) return `昨天 ${clock(ts)}`;
  return `${Math.floor(s / 86400)} 天前`;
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
  const rawAge = now - ts;
  if (!Number.isFinite(rawAge)) return null;
  let nextBoundary: number;
  if (rawAge < 45_000) {
    nextBoundary = 45_000;
  } else if (rawAge < 3_600_000) {
    const curMin = Math.max(1, Math.round(rawAge / 60_000));
    nextBoundary = Math.min(3_600_000, (curMin + 0.5) * 60_000);
  } else if (rawAge < 86_400_000) {
    nextBoundary = (Math.floor(rawAge / 3_600_000) + 1) * 3_600_000;
  } else if (rawAge < 172_800_000) {
    nextBoundary = 172_800_000;
  } else {
    nextBoundary = (Math.floor(rawAge / 86_400_000) + 1) * 86_400_000;
  }
  return Math.min(MAX_TIMEOUT_DELAY_MS, Math.max(50, nextBoundary - rawAge + 50));
}

/** 侧栏行尾：「刚刚 / 3 分钟 / 2 小时 / 昨天 / 4 天 / 2 个月」 */
export function relShort(ts: number, now: number): string {
  const s = (now - ts) / 1000;
  if (s < 60) return "刚刚";
  if (s < 3600) return `${Math.floor(s / 60)} 分钟`;
  if (s < 86400) return `${Math.floor(s / 3600)} 小时`;
  if (s < 172800) return "昨天";
  if (s < 86400 * 30) return `${Math.floor(s / 86400)} 天`;
  return `${Math.floor(s / 86400 / 30)} 个月`;
}

/** 极简紧凑相对时间：「<1m / 3m / 2h / 4d / 2mo」 */
export function relCompact(ts: number, now: number): string {
  const s = Math.max(0, (now - ts) / 1000);
  if (s < 60) return "<1m";
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  if (s < 86400 * 30) return `${Math.floor(s / 86400)}d`;
  return `${Math.floor(s / (86400 * 30))}mo`;
}

/** 计算 `relCompact(ts, now)` 下一次跳变所需毫秒数，非有限时间戳返回 null，封顶 32 位定时上限。 */
export function nextRelCompactDelayMs(ts: number, now: number): number | null {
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
  const s = Math.max(0, Math.round(ms / 1000));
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
  return `${h}h${pad2(m % 60)}m`;
}

/** 实时计时「2:37」 */
export function tick(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(s / 60)}:${pad2(s % 60)}`;
}

/** 工具耗时「8.4s / 3m 12s」 */
export function toolDuration(ms: number): string {
  const s = ms / 1000;
  return s < 60 ? `${s.toFixed(1)}s` : `${Math.floor(s / 60)}m ${Math.round(s % 60)}s`;
}

/** 「今天 20:27 / 昨天 19:28 / 12 月 3 日 09:10」 */
export function dayLabel(ts: number, now: number): string {
  const d = new Date(ts);
  const n = new Date(now);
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
  const n = new Date(now);
  const yesterdayStart = new Date(n.getFullYear(), n.getMonth(), n.getDate() - 1).getTime();
  if (ts < yesterdayStart) return null;
  const nextMidnight = new Date(n.getFullYear(), n.getMonth(), n.getDate() + 1).getTime();
  return Math.max(1000, nextMidnight - now + 50);
}

/** token 数「18.4k / 1.25M」 */
export function tokens(n: number): string {
  if (n < 1000) return String(n);
  return n >= 1e6 ? `${(n / 1e6).toFixed(2).replace(/\.?0+$/, "")}M` : `${(n / 1000).toFixed(1)}k`;
}

/** 距额度重置的友好倒计时（如「2 小时 20 分后重置」「5 天 18 小时后重置」）。 */
export function formatResetIn(resetsAt: number | null, now: number): string | null {
  if (resetsAt === null || !Number.isFinite(resetsAt)) return null;
  const diffMs = resetsAt - now;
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
  return n >= 1e6 ? `${Math.round(n / 1e5) / 10}M` : `${Math.round(n / 1000)}k`;
}

export function homePath(path: string): string {
  const norm = path.replace(/\\/g, "/");
  return norm.replace(/^\/(?:Users|home)\/[^/]+/, "~").replace(/^[A-Za-z]:\/Users\/[^/]+/, "~");
}

/** 长路径只留末尾 n 段：「…/sessions/abc/workspace」 */
export function tailPath(path: string, n = 2): string {
  const norm = homePath(path);
  const seg = norm.split("/");
  return seg.length > n + 1 ? `…/${seg.slice(-n).join("/")}` : norm;
}

export function baseName(path: string): string {
  const parts = path.replace(/[/\\]+$/, "").split(/[/\\]/);
  return parts[parts.length - 1] || path;
}

/** 构造插入聊天输入框的工作区文件引用（含可选行号范围）。 */
export function formatFileMention(path: string, line?: number, endLine?: number): string {
  if (!line || line <= 0) return `@${path}`;
  if (endLine && endLine > line) return `@${path}:L${line}-L${endLine}`;
  return `@${path}:L${line}`;
}

/** 比较两个语义化版本号（如 `"0.3.3"` 与 `"0.3.2"`），前者更新返回正数。 */
export function compareSemver(a: string, b: string): number {
  const parse = (raw: string) =>
    (raw.trim().replace(/^[vV]/, "").split(/[-+]/)[0] ?? "")
      .split(".")
      .map((part) => Number.parseInt(part, 10) || 0);
  const pa = parse(a);
  const pb = parse(b);
  const len = Math.max(pa.length, pb.length);
  for (let i = 0; i < len; i += 1) {
    const diff = (pa[i] ?? 0) - (pb[i] ?? 0);
    if (diff !== 0) return diff;
  }
  return 0;
}

/** 校验并解析安全的外部 HTTP(S) URL（阻断控制字符、内嵌凭证与空主机名）。 */
export function parseSafeHttpUrl(raw: string): URL | null {
  const clean = raw.trim();
  if (!clean || /[\u0000-\u001f\u007f]/.test(clean)) return null;
  try {
    const u = new URL(clean);
    const bad = !/^https?:$/.test(u.protocol) || u.username || u.password;
    return bad || !u.hostname.replace(/\.$/, "").trim() ? null : u;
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
  if (read <= 0 && write <= 0) return null;
  const labels =
    style === "long"
      ? (["命中 ", "写入 "] as const)
      : style === "step"
        ? (["缓 ", "写 "] as const)
        : (["读 ", "写 "] as const);
  if (read > 0 && write > 0) return `${labels[0]}${tokens(read)} · ${labels[1]}${tokens(write)}`;
  if (read > 0) return style === "short" ? tokens(read) : `${labels[0]}${tokens(read)}`;
  return `${labels[1]}${tokens(write)}`;
}

/** 「v2.4.1」：只取版本号部分。 */
export function version(raw: string | null): string {
  if (!raw) return "未知版本";
  const v = raw.match(/\d+(\.\d+)+/)?.[0] ?? raw;
  return v.startsWith("v") ? v : `v${v}`;
}

/** 格式化文件与日志字节数（B / KB / MB）。 */
export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/** 内存占用「142 MB / 1.2 GB」 */
export function memorySize(bytes: number | null): string {
  if (bytes === null || bytes <= 0) return "—";
  const mb = bytes / (1024 * 1024);
  if (mb >= 1024) return `${(mb / 1024).toFixed(1)} GB`;
  if (mb >= 1) return `${Math.round(mb)} MB`;
  return `${Math.max(1, Math.round(bytes / 1024))} KB`;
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
  const prefix = estimated ? "~" : "";
  const num = rate >= 10 ? String(Math.round(rate)) : rate.toFixed(1);
  return `${prefix}${num}t/s`;
}

/** 窄屏断点媒体查询（与样式层保持单一真源）。 */
export const NARROW_MEDIA_QUERY = "(max-width: 959px)";

/** 当前视口是否处于窄屏布局。 */
export function isNarrowViewport(): boolean {
  return typeof window !== "undefined" && Boolean(window.matchMedia?.(NARROW_MEDIA_QUERY).matches);
}

/** 规范化中继地址展示与同步值：去首尾空白、剥离查询口令并收掉末尾斜杠。 */
export function normalizeRelayUrl(raw: string | null | undefined): string {
  return (raw ?? "").trim().split("?")[0]?.replace(/\/+$/, "") ?? "";
}

/** 归一化非空标识字符串，非字符串或纯空白返回 undefined。 */
export function cleanId(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

/** Hub 对未命名会话存空标题，界面统一显示占位文字。 */
export function titleOf(session: Pick<Session, "title"> | null | undefined): string {
  return session?.title || "新会话";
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
  const idleMs = Math.max(0, now - lastActiveAt);
  const compact = style === "compact";
  const elapsed = compact ? compactDuration(idleMs) : duration(idleMs);
  const base = compact ? elapsed : `闲置 ${elapsed}`;
  if (!idleMinutes || idleMinutes <= 0) return base;
  const remainMs = Math.max(0, idleMinutes * 60_000 - idleMs);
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
  if (contextTier) parts.push(formatContextTier(contextTier));
  if (effort) parts.push(effort);
  if (thinking) parts.push("Thinking");
  if (fast) parts.push("Fast");
  return parts.join(" · ");
}

/** Hub 记录的实际参数「demo-model-a · 256k · medium · fast」转为展示名。 */
export function describeModel(models: ModelInfo[], raw: string): string {
  const [id = raw, ...rest] = raw.split(" · ");
  const tier = rest.find((p) => /^\d+[km]$/i.test(p)) ?? null;
  const effort = rest.find((p) => p !== "fast" && p !== "thinking" && p !== tier) ?? null;
  return modelLabel(models, id, effort, rest.includes("fast"), rest.includes("thinking"), tier);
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

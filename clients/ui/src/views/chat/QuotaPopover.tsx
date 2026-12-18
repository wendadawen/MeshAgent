// 官方额度区块：内嵌于会话信息弹层，优先按结构化 scope/id 归类并支持消耗节奏与 stale 轻提示。

import { Icon, VendorMark } from "../../components/Icon";
import { QuotaBuckets } from "../../components/QuotaBuckets";
import { Button, Tag } from "../../components/controls";
import { clock, formatResetIn, VENDOR_NAME } from "../../state/format";
import { useMesh } from "../../state/store";
import type { ProviderKind, ProviderQuota, QuotaBucket } from "../../state/types";
import { openSettings } from "../../state/ui";
import { useNow } from "../hooks";
import { useQuotaLoader } from "./useQuotaLoader";
import styles from "./QuotaPopover.module.css";

export interface SessionQuotaSummary {
  remaining: number;
  shortTag: string;
  resetsAt: number | null;
  /** 当前模型池归零但同厂商其他模型池或其他厂商仍有余量，避免误报「全站没额度」。 */
  hasOtherAvailable: boolean;
}

function modelPoolFor(provider: ProviderKind, model: string): string | null {
  const lower = model.toLowerCase();
  if (provider === "agy") {
    return lower.includes("claude") || lower.includes("gpt") || /\bo[134]\b/.test(lower)
      ? "claude_gpt"
      : "gemini";
  }
  if (provider === "claude") {
    if (lower.includes("sonnet")) return "sonnet";
    if (lower.includes("opus")) return "opus";
  }
  return null;
}

function matchesModelPool(provider: ProviderKind, model: string, bucket: QuotaBucket): boolean {
  const target = modelPoolFor(provider, model);
  if (bucket.scope) {
    if (provider === "agy") return bucket.scope === target;
    return bucket.scope === "global" || (target !== null && bucket.scope === target);
  }
  // 兼容未下发结构化 scope 的旧版 Hub。
  const lower = bucket.label.toLowerCase();
  if (provider === "agy") {
    return target === "claude_gpt"
      ? lower.includes("claude") || lower.includes("gpt")
      : lower.includes("gemini");
  }
  if (provider === "claude") {
    if (lower.includes("sonnet")) return target === "sonnet";
    if (lower.includes("opus")) return target === "opus";
  }
  return true;
}

function shortQuotaTag(bucket: QuotaBucket): string {
  switch (bucket.scope) {
    case "gemini":
      return "Gemini";
    case "claude_gpt":
      return "Claude / GPT";
    case "sonnet":
      return "Sonnet";
    case "opus":
      return "Opus";
    case "api":
      return "API";
    default:
      break;
  }
  const id = bucket.id ?? "";
  if (id === "five_hour" || id.endsWith("_5h")) return "5h";
  if (id === "seven_day" || id.endsWith("_7d")) return "7d";
  if (bucket.window_duration_mins === 300) return "5h";
  if (bucket.window_duration_mins === 10_080) return "7d";
  // 仅当旧版 Hub 缺少结构化字段时兜底解析文案。
  const label = bucket.label;
  const lower = label.toLowerCase();
  if (lower.includes("gemini")) return "Gemini";
  if (lower.includes("claude")) return "Claude";
  if (lower.includes("gpt")) return "GPT";
  if (label.includes("5 小时")) return "5h";
  if (label.includes("7 天")) return "7d";
  return label.split("·")[0]?.trim() || label;
}

/** 基于窗口总时长与剩余时间推算消耗节奏是否明显偏快（克制阈值防刚开窗误报）。 */
export function isBurnPaceFast(bucket: QuotaBucket, nowMs: number): boolean {
  if (
    bucket.remaining_percent === null ||
    bucket.resets_at === null ||
    !bucket.window_duration_mins ||
    bucket.window_duration_mins <= 0
  ) {
    return false;
  }
  const windowMs = bucket.window_duration_mins * 60_000;
  const remainingMs = bucket.resets_at - nowMs;
  if (remainingMs <= 0 || remainingMs >= windowMs) return false;
  const elapsedRatio = (windowMs - remainingMs) / windowMs;
  const usedRatio = (100 - bucket.remaining_percent) / 100;
  return elapsedRatio >= 0.05 && usedRatio >= 0.15 && usedRatio - elapsedRatio >= 0.18;
}

function pickMinRemaining(buckets: QuotaBucket[]): QuotaBucket | null {
  let best: QuotaBucket | null = null;
  for (const b of buckets) {
    if (b.remaining_percent === null) continue;
    if (!best || b.remaining_percent < (best.remaining_percent ?? 101)) {
      best = b;
    }
  }
  return best;
}

function bucketIdentity(b: QuotaBucket): string {
  return b.id ?? b.label;
}

function pickProviderPrimaryBucket(
  provider: ProviderKind,
  model: string,
  official: QuotaBucket[],
): QuotaBucket | null {
  if (official.length === 0) return null;
  if (provider === "agy" || provider === "claude") {
    const matched = official.filter((b) => matchesModelPool(provider, model, b));
    if (matched.length > 0) return pickMinRemaining(matched);
  }
  return pickMinRemaining(official);
}

/** 解析当前会话（厂商 + 模型）真正受约束的剩余额度快照；不拿无关模型池的 0% 误报。 */
export function resolveSessionQuota(
  quotas: ProviderQuota[],
  provider: ProviderKind,
  model: string,
): SessionQuotaSummary | null {
  const item = quotas.find((q) => q.provider === provider);
  if (!item) return null;
  const official = item.buckets.filter((b) => b.remaining_percent !== null);
  const picked = pickProviderPrimaryBucket(provider, model, official);
  if (!picked || picked.remaining_percent === null) return null;

  const pickedKey = bucketIdentity(picked);
  const hasOtherAvailable = quotas.some((q) =>
    q.buckets.some(
      (b) =>
        b.remaining_percent !== null &&
        b.remaining_percent > 0 &&
        !(q.provider === provider && bucketIdentity(b) === pickedKey),
    ),
  );
  return {
    remaining: picked.remaining_percent,
    shortTag: shortQuotaTag(picked),
    resetsAt: picked.resets_at,
    hasOtherAvailable,
  };
}

function fallbackSummary(q: ProviderQuota): string {
  if (q.stale && !q.logged_in) {
    return q.checked_at ? `同步失败 · 上次 ${clock(q.checked_at)}` : "同步失败，暂未获取";
  }
  if (!q.logged_in) return "未登录";
  return q.provider === "claude" ? "对话后获取" : "暂无官方数据";
}

export function QuotaPopover(props: {
  currentProvider: ProviderKind;
  currentModel: string;
  onClose?: () => void;
}) {
  const quotas = useMesh((s) => s.quotas);
  const { online, loading, reload } = useQuotaLoader({ onlyWhenEmpty: true });
  const now = useNow(30_000);

  const raw = quotas.filter((q) => q.provider !== "mock" || quotas.length === 1);
  // 优先展示当前会话厂商、已登录或保留了 stale 缓存的厂商；全部未登录时回退原始列表。
  const visible = raw.filter((q) => q.provider === props.currentProvider || q.logged_in || q.stale);
  const list = [...(visible.length > 0 ? visible : raw)].sort((a, b) =>
    a.provider === props.currentProvider ? -1 : b.provider === props.currentProvider ? 1 : 0,
  );

  return (
    <section className={styles.wrap} aria-label="官方额度">
      <div className={styles.head}>
        <span className={styles.headTitle}>官方额度</span>
        <Button size="xs" disabled={!online || loading} onClick={() => void reload()}>
          <Icon name="refresh" size={12} spin={loading} />
          {loading ? "刷新中…" : "刷新"}
        </Button>
      </div>
      {list.length === 0 ? (
        <div className={styles.empty}>{loading ? "读取中…" : "暂无额度数据"}</div>
      ) : (
        <div className={styles.list}>
          {list.map((q) => {
            const rawOfficial = q.buckets.filter((b) => b.remaining_percent !== null);
            const active = q.provider === props.currentProvider;
            const official =
              active && (q.provider === "agy" || q.provider === "claude")
                ? [...rawOfficial].sort((a, b) => {
                    const am = matchesModelPool(q.provider, props.currentModel, a) ? 0 : 1;
                    const bm = matchesModelPool(q.provider, props.currentModel, b) ? 0 : 1;
                    return am - bm;
                  })
                : rawOfficial;
            return (
              <div
                key={q.provider}
                className={active ? `${styles.item} ${styles.itemCur}` : styles.item}
              >
                <div className={styles.itemHead}>
                  <VendorMark kind={q.provider} size="mark" />
                  <span className={styles.vendor}>{VENDOR_NAME[q.provider]}</span>
                  {active ? <Tag accent>当前</Tag> : null}
                  {q.plan_label &&
                  q.plan_label.trim().toLowerCase() !== VENDOR_NAME[q.provider].toLowerCase() ? (
                    <Tag>{q.plan_label}</Tag>
                  ) : null}
                  {q.stale && q.logged_in ? (
                    <span className={styles.staleHint}>
                      {q.checked_at ? `上次 ${clock(q.checked_at)}` : "上次同步"}
                    </span>
                  ) : null}
                </div>
                {official.length > 0 ? (
                  <QuotaBuckets
                    variant="compact"
                    zeroAt={5}
                    lowAt={20}
                    items={official.map((b) => ({
                      key: bucketIdentity(b),
                      label: b.label,
                      remainingPercent: b.remaining_percent,
                      resetText: formatResetIn(b.resets_at, now),
                      paceWarn: isBurnPaceFast(b, now),
                    }))}
                  />
                ) : (
                  <div className={styles.fallback}>{fallbackSummary(q)}</div>
                )}
              </div>
            );
          })}
        </div>
      )}
      <button
        type="button"
        className={styles.foot}
        onClick={() => {
          props.onClose?.();
          openSettings("usage");
        }}
      >
        <span>查看官方额度</span>
        <Icon name="chevR" size={13} />
      </button>
    </section>
  );
}

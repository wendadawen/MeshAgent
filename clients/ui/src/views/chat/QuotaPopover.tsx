// 对话顶栏「实时额度」原地弹层：按当前模型精准匹配所属额度池，点击不离页即可对比全部厂商。

import { useEffect, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, ProgressBar, Tag } from "../../components/controls";
import { formatResetIn, tokens, VENDOR_NAME } from "../../state/format";
import { refreshQuotas } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import type { ProviderKind, ProviderQuota, QuotaBucket } from "../../state/types";
import { openSettings } from "../../state/ui";
import { useNow } from "../hooks";
import styles from "./QuotaPopover.module.css";

export interface SessionQuotaSummary {
  remaining: number;
  label: string;
  shortTag: string;
  resetsAt: number | null;
  /** 当前模型池归零但同厂商其他模型池或其他厂商仍有余量，避免误报「全站没额度」。 */
  hasOtherAvailable: boolean;
}

function isClaudeOrGptModel(model: string): boolean {
  const lower = model.toLowerCase();
  return lower.includes("claude") || lower.includes("gpt") || /\bo[134]\b/.test(lower);
}

function matchesAgyModelPool(model: string, label: string): boolean {
  const lower = label.toLowerCase();
  if (isClaudeOrGptModel(model)) {
    return lower.includes("claude") || lower.includes("gpt");
  }
  return lower.includes("gemini");
}

function shortQuotaTag(label: string): string {
  const lower = label.toLowerCase();
  if (lower.includes("gemini")) return "Gemini";
  if (lower.includes("claude")) return "Claude";
  if (lower.includes("gpt")) return "GPT";
  if (label.includes("按量")) return "按量";
  if (label.includes("套餐") || label.includes("账期")) return "套餐";
  if (lower.includes("auto")) return "Auto";
  if (lower.includes("api")) return "API";
  if (label.includes("5 小时")) return "5h";
  if (label.includes("7 天")) return "7d";
  return label.split("·")[0]?.trim() || label;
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

function pickProviderPrimaryBucket(
  provider: ProviderKind,
  model: string,
  official: QuotaBucket[],
): QuotaBucket | null {
  if (official.length === 0) return null;
  if (provider === "agy") {
    const matched = official.filter((b) => matchesAgyModelPool(model, b.label));
    if (matched.length > 0) return pickMinRemaining(matched);
  }
  if (provider === "cursor") {
    const plan = official.find((b) => b.label.includes("套餐") || b.label.includes("账期"));
    const onDemand = official.find((b) => b.label.includes("按量"));
    if (plan) {
      if ((plan.remaining_percent ?? 0) > 0) return plan;
      if (onDemand && (onDemand.remaining_percent ?? 0) > 0) return onDemand;
      return plan;
    }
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
  const official = item.buckets.filter(
    (b) => b.source === "official" && b.remaining_percent !== null,
  );
  const picked = pickProviderPrimaryBucket(provider, model, official);
  if (!picked || picked.remaining_percent === null) return null;

  const hasOtherAvailable = quotas.some((q) =>
    q.buckets.some(
      (b) =>
        b.source === "official" &&
        b.remaining_percent !== null &&
        b.remaining_percent > 0 &&
        !(q.provider === provider && b.label === picked.label),
    ),
  );
  return {
    remaining: picked.remaining_percent,
    label: picked.label,
    shortTag: shortQuotaTag(picked.label),
    resetsAt: picked.resets_at,
    hasOtherAvailable,
  };
}

function pctTone(rem: number): string | undefined {
  if (rem <= 5) return styles.pctZero;
  if (rem <= 20) return styles.pctLow;
  return styles.pct;
}

function fallbackSummary(q: ProviderQuota): string {
  if (!q.logged_in) return "本机 CLI 未登录";
  const b7 = q.buckets.find((b) => b.source === "local_stats" && b.window === "days7");
  if (b7 && b7.turns > 0) {
    const tok = b7.has_token_usage ? ` · ${tokens(b7.input_tokens + b7.output_tokens)} tokens` : "";
    return `近 7 天 ${b7.turns} 轮${tok}`;
  }
  return q.provider === "claude" ? "发送一轮对话后自动捕获限额" : "暂无官方百分比额度";
}

export function QuotaPopover(props: {
  currentProvider: ProviderKind;
  currentModel: string;
  onClose: () => void;
}) {
  const quotas = useMesh((s) => s.quotas);
  const online = useMesh((s) => s.connection.state === "connected");
  const [loading, setLoading] = useState(false);
  const now = useNow(30_000);

  const reload = async () => {
    if (!online || loading) return;
    setLoading(true);
    try {
      await refreshQuotas();
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    if (online && quotas.length === 0) void reload();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [online]);

  const raw = quotas.filter((q) => q.provider !== "mock" || quotas.length === 1);
  // 当前会话使用的厂商置顶显示，方便余光与横向对比。
  const list = [...raw].sort((a, b) =>
    a.provider === props.currentProvider ? -1 : b.provider === props.currentProvider ? 1 : 0,
  );

  return (
    <div className={styles.wrap}>
      <div className={styles.head}>
        <span className={styles.headTitle}>实时额度</span>
        <Button size="xs" disabled={!online || loading} onClick={() => void reload()}>
          <Icon name="refresh" size={12} spin={loading} />
          {loading ? "刷新中…" : "刷新"}
        </Button>
      </div>
      {list.length === 0 ? (
        <div className={styles.empty}>
          {loading ? "正在读取各 Agent 官方额度…" : "暂无额度数据"}
        </div>
      ) : (
        <div className={styles.list}>
          {list.map((q) => {
            const rawOfficial = q.buckets.filter(
              (b) => b.source === "official" && b.remaining_percent !== null,
            );
            const active = q.provider === props.currentProvider;
            const official =
              active && q.provider === "agy"
                ? [...rawOfficial].sort((a, b) => {
                    const am = matchesAgyModelPool(props.currentModel, a.label) ? 0 : 1;
                    const bm = matchesAgyModelPool(props.currentModel, b.label) ? 0 : 1;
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
                </div>
                {official.length > 0 ? (
                  <div className={styles.buckets}>
                    {official.map((b) => {
                      const rem = b.remaining_percent ?? 0;
                      const reset = formatResetIn(b.resets_at, now);
                      return (
                        <div key={b.label} className={styles.bucket}>
                          <div className={styles.bucketRow}>
                            <span className={styles.bucketLabel} title={b.label}>
                              {b.label}
                            </span>
                            <span className={styles.bucketMeta}>
                              <span className={pctTone(rem)}>剩余 {rem}%</span>
                            </span>
                          </div>
                          <ProgressBar percent={rem} variant="meter" tone="remaining" warnAt={20} />
                          {reset ? <div className={styles.reset}>{reset}</div> : null}
                        </div>
                      );
                    })}
                  </div>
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
          props.onClose();
          openSettings("usage");
        }}
      >
        <span>查看完整用量统计</span>
        <Icon name="chevR" size={13} />
      </button>
    </div>
  );
}

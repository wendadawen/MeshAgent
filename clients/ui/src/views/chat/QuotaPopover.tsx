// 对话顶栏「实时额度」原地弹层：不离开当前对话即可横向对比各厂商官方剩余百分比与重置倒计时。

import { useEffect, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, ProgressBar, Tag } from "../../components/controls";
import { formatResetIn, tokens, VENDOR_NAME } from "../../state/format";
import { refreshQuotas } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import type { ProviderKind, ProviderQuota } from "../../state/types";
import { openSettings } from "../../state/ui";
import { useNow } from "../hooks";
import styles from "./QuotaPopover.module.css";

/** 提取指定厂商最紧迫窗口（剩余百分比最低）的官方额度快照，供顶栏胶囊展示。 */
export function primaryQuotaRemaining(
  quotas: ProviderQuota[],
  provider: ProviderKind,
): { remaining: number; label: string; resetsAt: number | null } | null {
  const item = quotas.find((q) => q.provider === provider);
  if (!item) return null;
  let best: { remaining: number; label: string; resetsAt: number | null } | null = null;
  for (const b of item.buckets) {
    if (b.source !== "official" || b.remaining_percent === null) continue;
    if (!best || b.remaining_percent < best.remaining) {
      best = { remaining: b.remaining_percent, label: b.label, resetsAt: b.resets_at };
    }
  }
  return best;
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

export function QuotaPopover(props: { currentProvider: ProviderKind; onClose: () => void }) {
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
            const official = q.buckets.filter(
              (b) => b.source === "official" && b.remaining_percent !== null,
            );
            const active = q.provider === props.currentProvider;
            return (
              <div
                key={q.provider}
                className={active ? `${styles.item} ${styles.itemCur}` : styles.item}
              >
                <div className={styles.itemHead}>
                  <VendorMark kind={q.provider} size="mark" />
                  <span className={styles.vendor}>{VENDOR_NAME[q.provider]}</span>
                  {active ? <Tag accent>当前</Tag> : null}
                  {q.plan_label ? <Tag>{q.plan_label}</Tag> : null}
                </div>
                {official.length > 0 ? (
                  <div className={styles.buckets}>
                    {official.map((b) => {
                      const rem = b.remaining_percent ?? 0;
                      const reset = formatResetIn(b.resets_at, now);
                      return (
                        <div key={b.label} className={styles.bucket}>
                          <div className={styles.bucketRow}>
                            <span className={styles.bucketLabel}>{b.label}</span>
                            <span className={styles.bucketMeta}>
                              <span className={pctTone(rem)}>剩余 {rem}%</span>
                              {reset ? <span className={styles.reset}>{reset}</span> : null}
                            </span>
                          </div>
                          <ProgressBar
                            percent={Math.max(0, 100 - rem)}
                            variant="meter"
                            warnAt={80}
                          />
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

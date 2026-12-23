// 官方额度明细弹层：按当前会话厂商置顶并按结构化 scope/id 归类，支持消耗节奏与 stale 轻提示。

import { Icon, VendorMark } from "../../components/Icon";
import { QuotaBuckets } from "../../components/QuotaBuckets";
import { Button, Tag } from "../../components/controls";
import { clock, formatResetIn, VENDOR_NAME } from "../../state/format";
import { useMesh } from "../../state/store";
import type { ProviderKind, ProviderQuota, QuotaBucket } from "../../state/types";
import { useNow } from "../hooks";
import { useQuotaLoader } from "./useQuotaLoader";
import styles from "./QuotaPopover.module.css";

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
  if (!bucket.scope) return false;
  if (provider === "agy") return bucket.scope === target;
  return bucket.scope === "global" || (target !== null && bucket.scope === target);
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

function bucketIdentity(b: QuotaBucket): string {
  return b.id ?? b.label;
}

function fallbackSummary(q: ProviderQuota): string {
  if (q.stale && !q.logged_in) {
    return q.checked_at ? `同步失败 · 上次 ${clock(q.checked_at)}` : "同步失败，暂未获取";
  }
  if (!q.logged_in) return "未登录";
  return q.provider === "claude" ? "首轮对话后同步" : "暂无官方额度";
}

function QuotaPopoverContent(props: {
  currentProvider: ProviderKind;
  currentModel: string;
  online: boolean;
  loading: boolean;
  onReload: () => void | Promise<unknown>;
  hideMobileTitle?: boolean;
}) {
  const quotas = useMesh((s) => s.quotas);
  const now = useNow(30_000);

  const raw = quotas.filter((q) => q.provider !== "mock" || quotas.length === 1);
  const list = [...raw].sort((a, b) =>
    a.provider === props.currentProvider ? -1 : b.provider === props.currentProvider ? 1 : 0,
  );

  return (
    <section className={styles.wrap} aria-label="官方额度">
      <div
        className={
          props.hideMobileTitle ? `${styles.head} ${styles.headHideMobileTitle}` : styles.head
        }
      >
        <span className={styles.headTitle}>官方额度</span>
        <Button
          size="xs"
          disabled={!props.online || props.loading}
          onClick={() => void props.onReload()}
        >
          <Icon name="refresh" size={12} spin={props.loading} />
          {props.loading ? "刷新中…" : "刷新"}
        </Button>
      </div>
      {list.length === 0 ? (
        <div className={styles.empty}>
          {props.loading ? "正在读取各 Agent 官方额度…" : "暂无额度数据"}
        </div>
      ) : (
        <div className={styles.list}>
          {list.map((q) => {
            const active = q.provider === props.currentProvider;
            const buckets =
              active && (q.provider === "agy" || q.provider === "claude")
                ? [...q.buckets].sort((a, b) => {
                    const am = matchesModelPool(q.provider, props.currentModel, a) ? 0 : 1;
                    const bm = matchesModelPool(q.provider, props.currentModel, b) ? 0 : 1;
                    return am - bm;
                  })
                : q.buckets;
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
                {buckets.length > 0 ? (
                  <QuotaBuckets
                    zeroAt={5}
                    lowAt={20}
                    items={buckets.map((b, idx) => ({
                      key: `${bucketIdentity(b)}:${idx}`,
                      label: b.label,
                      remainingPercent: b.remaining_percent,
                      resetText: formatResetIn(b.resets_at, now),
                      detail: b.detail ?? null,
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
    </section>
  );
}

function StandaloneQuotaPopover(props: {
  currentProvider: ProviderKind;
  currentModel: string;
  hideMobileTitle?: boolean;
}) {
  const { online, loading, reload } = useQuotaLoader({ onlyWhenEmpty: true });
  return (
    <QuotaPopoverContent
      currentProvider={props.currentProvider}
      currentModel={props.currentModel}
      online={online}
      loading={loading}
      onReload={reload}
      hideMobileTitle={props.hideMobileTitle}
    />
  );
}

export function QuotaPopover(props: {
  currentProvider: ProviderKind;
  currentModel: string;
  online?: boolean;
  loading?: boolean;
  onReload?: () => void | Promise<unknown>;
  hideMobileTitle?: boolean;
}) {
  if (props.onReload !== undefined) {
    return (
      <QuotaPopoverContent
        currentProvider={props.currentProvider}
        currentModel={props.currentModel}
        online={props.online ?? false}
        loading={props.loading ?? false}
        onReload={props.onReload}
        hideMobileTitle={props.hideMobileTitle}
      />
    );
  }
  return (
    <StandaloneQuotaPopover
      currentProvider={props.currentProvider}
      currentModel={props.currentModel}
      hideMobileTitle={props.hideMobileTitle}
    />
  );
}

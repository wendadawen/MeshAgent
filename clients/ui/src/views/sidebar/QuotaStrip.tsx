// 官方额度总览卡、明细弹层与共享加载钩子（内聚单源，去重并发拉取与离线/切 Hub 代际重置）。

import {
  memo,
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, ProgressBar, Tag } from "../../components/controls";
import { Popover, useNarrowSheet } from "../../components/overlays";
import { clock, formatResetIn, normalizeQuotaPercent, VENDOR_NAME } from "../../lib/format";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { refreshQuotas } from "../../state/hubActions";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ProviderKind, ProviderQuota, QuotaBucket } from "../../state/types";
import { useDismiss, useNow } from "../hooks";
import styles from "./QuotaPopover.module.css";

let sharedSeq = 0;
let sharedLoading = false;
let inFlight: { promise: Promise<void>; hubId: string | null; epoch: number } | null = null;
const loaderListeners = new Set<() => void>();

function emitLoading(next: boolean) {
  if (sharedLoading === next) return;
  sharedLoading = next;
  for (const listener of loaderListeners) listener();
}

function resetSharedLoader() {
  sharedSeq += 1;
  inFlight = null;
  emitLoading(false);
}

function subscribeLoading(listener: () => void) {
  loaderListeners.add(listener);
  return () => {
    loaderListeners.delete(listener);
  };
}

function getLoadingSnapshot() {
  return sharedLoading;
}

function runSharedReload(): Promise<void> {
  const state = useMesh.getState();
  if (state.connection.state !== "connected") return Promise.resolve();
  const hubId = state.hubId;
  const epoch = currentHubEpoch();
  if (inFlight && inFlight.hubId === hubId && inFlight.epoch === epoch) {
    return inFlight.promise;
  }
  const seq = (sharedSeq += 1);
  emitLoading(true);
  const promise = Promise.resolve(refreshQuotas()).finally(() => {
    if (sharedSeq !== seq) return;
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) {
      inFlight = null;
      emitLoading(false);
      return;
    }
    inFlight = null;
    emitLoading(false);
  });
  inFlight = { promise, hubId, epoch };
  return promise;
}

export function useQuotaLoader(options: { onlyWhenEmpty: boolean }) {
  const { onlyWhenEmpty } = options;
  const hubId = useMesh((s) => s.hubId);
  const online = useMesh((s) => s.connection.state === "connected");
  const loading = useSyncExternalStore(subscribeLoading, getLoadingSnapshot);
  const reload = useCallback(() => runSharedReload(), []);

  useEffect(() => {
    if (!online) {
      resetSharedLoader();
      return;
    }
    if (inFlight && inFlight.hubId !== hubId) {
      resetSharedLoader();
    }
    if (!onlyWhenEmpty || useMesh.getState().quotas.length === 0) {
      void runSharedReload();
    }
  }, [hubId, online, onlyWhenEmpty]);

  return { online, loading, reload };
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

function fallbackSummary(q: ProviderQuota): string {
  if (q.stale && !q.logged_in) {
    return q.checked_at ? `同步失败 · 上次 ${clock(q.checked_at)}` : "同步失败，暂未获取";
  }
  if (!q.logged_in) return "未登录";
  return q.provider === "claude" ? "首轮对话后同步" : "暂无官方额度";
}

interface QuotaBucketItem {
  key: string;
  label: string;
  remainingPercent: number | null;
  resetText: string | null;
  detail?: string | null;
  paceWarn?: boolean;
}

function pctClass(rem: number, zeroAt: number, lowAt: number): string | undefined {
  if (rem <= zeroAt) return styles.pctZero;
  if (rem <= lowAt) return styles.pctLow;
  return styles.pct;
}

export function QuotaBuckets(props: { items: QuotaBucketItem[]; zeroAt: number; lowAt: number }) {
  return (
    <div className={styles.compact}>
      {props.items.map((item) => {
        const rem = normalizeQuotaPercent(item.remainingPercent);
        return (
          <div key={item.key} className={styles.compactItem}>
            <div className={styles.compactRow}>
              <span className={styles.compactLabel} title={item.label}>
                {item.label}
              </span>
              <span className={styles.compactMeta}>
                {item.paceWarn && rem !== null && rem > 0 ? (
                  <span className={styles.paceWarn}>偏快</span>
                ) : null}
                {rem !== null ? (
                  <span className={pctClass(rem, props.zeroAt, props.lowAt)}>剩余 {rem}%</span>
                ) : (
                  <span className={styles.na}>暂不适用</span>
                )}
              </span>
            </div>
            {rem !== null ? (
              <ProgressBar
                percent={rem}
                variant="meter"
                tone="remaining"
                warnAt={props.lowAt}
                errAt={props.zeroAt}
              />
            ) : null}
            {item.detail ? <div className={styles.detail}>{item.detail}</div> : null}
            {item.resetText ? <div className={styles.reset}>{item.resetText}</div> : null}
          </div>
        );
      })}
    </div>
  );
}

export function QuotaPopover(props: {
  currentProvider: ProviderKind;
  currentModel: string;
  hideMobileTitle?: boolean;
}) {
  const quotas = useMesh((s) => s.quotas);
  const { online, loading, reload } = useQuotaLoader({ onlyWhenEmpty: true });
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
                      key: `${b.id ?? b.label}:${idx}`,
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

const MAIN_PROVIDERS: readonly ProviderKind[] = ["codex", "agy", "claude"];
const WEEK_DURATION_MINS = 10_080;
const FIVE_HOUR_DURATION_MINS = 300;
const WEEKLY_ID_RE = /(?:^|[_-])(?:7d|seven_day|weekly)(?:$|[_-])/i;
const WEEKLY_LABEL_RE = /(?:7\s*天|周额度|每周|weekly|\b7d\b)/i;
const FIVE_HOUR_ID_RE = /(?:^|[_-])(?:5h|five_hour)(?:$|[_-])/i;
const FIVE_HOUR_LABEL_RE = /(?:5\s*小时|five\s*hour|\b5h\b)/i;

function isWeeklyBucket(b: QuotaBucket): boolean {
  if (b.window_duration_mins != null) return b.window_duration_mins === WEEK_DURATION_MINS;
  if (b.id && WEEKLY_ID_RE.test(b.id)) return true;
  return WEEKLY_LABEL_RE.test(b.label);
}

function isFiveHourBucket(b: QuotaBucket): boolean {
  if (b.window_duration_mins != null) return b.window_duration_mins === FIVE_HOUR_DURATION_MINS;
  if (b.id && FIVE_HOUR_ID_RE.test(b.id)) return true;
  return FIVE_HOUR_LABEL_RE.test(b.label);
}

function pickStripBuckets(buckets: readonly QuotaBucket[]): readonly QuotaBucket[] {
  const weekly = buckets.filter((b) => b.remaining_percent !== null && isWeeklyBucket(b));
  if (weekly.length > 0) return weekly;
  return buckets.filter(
    (b) =>
      b.remaining_percent !== null &&
      !isFiveHourBucket(b) &&
      b.id !== "monthly_spend" &&
      (b.window_duration_mins == null || b.window_duration_mins > FIVE_HOUR_DURATION_MINS),
  );
}

interface StripEntry {
  provider: ProviderKind;
  remaining: number | null;
  label: string;
}

/** 一家厂商在总览里显示的剩余百分比：有总额度看总额度，只有互相独立的模型池时看剩余最多的一池。 */
function stripRemaining(buckets: readonly QuotaBucket[]): number | null {
  const byScope = new Map<string, number>();
  for (const b of pickStripBuckets(buckets)) {
    const pct = normalizeQuotaPercent(b.remaining_percent);
    if (pct === null) continue;
    const scope = b.scope ?? "global";
    byScope.set(scope, Math.min(pct, byScope.get(scope) ?? 100));
  }
  if (byScope.size === 0) return null;
  return byScope.get("global") ?? Math.max(...byScope.values());
}

/** 提炼三家主厂商（Codex / Antigravity / Claude）的周额度剩余（排除 5 小时窗口）。 */
export function summarizeQuotaStrip(quotas: readonly ProviderQuota[]): StripEntry[] {
  const onlyMock = quotas.length === 1 && quotas[0]?.provider === "mock";
  const targets: readonly ProviderKind[] = onlyMock ? ["mock"] : MAIN_PROVIDERS;
  return targets.map((provider) => {
    const q = quotas.find((x) => x.provider === provider);
    return {
      provider,
      remaining: q && (q.logged_in || q.stale) ? stripRemaining(q.buckets) : null,
      label: VENDOR_NAME[provider],
    };
  });
}

function QuotaStripPopoverBody() {
  const active = useActiveSession();
  const fallbackProvider = useMesh((s) => s.providers.find((p) => p.available)?.kind ?? "codex");
  return (
    <QuotaPopover
      currentProvider={active?.provider ?? fallbackProvider}
      currentModel={active?.model ?? ""}
      hideMobileTitle
    />
  );
}

export const QuotaStrip = memo(function QuotaStrip() {
  const hubId = useMesh((s) => s.hubId);
  const quotas = useMesh((s) => s.quotas);
  const { online } = useQuotaLoader({ onlyWhenEmpty: true });
  const visible = online || quotas.length > 0;
  const [open, setOpen] = useState(false);
  const asSheet = useNarrowSheet(open);
  const popId = useId();
  const anchorRef = useRef<HTMLDivElement>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss(anchorRef, open && visible, close);

  useEffect(() => {
    setOpen(false);
  }, [hubId]);

  useEffect(() => {
    if (!visible) setOpen(false);
  }, [visible]);

  const entries = useMemo(() => summarizeQuotaStrip(quotas), [quotas]);
  if (!visible) return null;

  return (
    <div ref={anchorRef} className={styles.stripWrap}>
      <div className={styles.card}>
        <button
          type="button"
          className={open ? `${styles.trigger} ${styles.triggerOn}` : styles.trigger}
          aria-expanded={open}
          aria-haspopup="dialog"
          aria-controls={open ? popId : undefined}
          title="查看三家厂商官方剩余额度明细"
          onClick={() => setOpen((v) => !v)}
        >
          <span className={styles.grid}>
            {entries.map((entry) => {
              const toneCls =
                entry.remaining === null
                  ? styles.pctMuted
                  : entry.remaining <= 5
                    ? styles.pctErr
                    : entry.remaining <= 20
                      ? styles.pctWarn
                      : styles.stripPct;
              return (
                <span
                  key={entry.provider}
                  className={styles.cell}
                  title={
                    entry.remaining !== null
                      ? `${entry.label} 周额度剩余 ${entry.remaining}%`
                      : `${entry.label} 暂无周额度`
                  }
                >
                  <span className={styles.cellTop}>
                    <VendorMark kind={entry.provider} />
                    <span className={toneCls}>
                      {entry.remaining !== null ? `${entry.remaining}%` : "—"}
                    </span>
                  </span>
                  <span className={styles.meterWrap}>
                    <ProgressBar
                      percent={entry.remaining ?? 0}
                      variant="thin"
                      warnAt={20}
                      tone="remaining"
                    />
                  </span>
                </span>
              );
            })}
          </span>
        </button>
      </div>
      {open ? (
        <Popover
          placement="below-start"
          mobileSheet
          sheetTitle="官方额度"
          onDismiss={close}
          className={styles.pop}
        >
          <div
            id={popId}
            role={asSheet ? undefined : "dialog"}
            aria-label={asSheet ? undefined : "官方额度"}
          >
            <QuotaStripPopoverBody />
          </div>
        </Popover>
      ) : null}
    </div>
  );
});

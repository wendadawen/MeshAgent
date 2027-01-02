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
import { IconButton, ProgressBar } from "../../components/controls";
import { Popover, useNarrowSheet } from "../../components/overlays";
import {
  clock,
  dayLabel,
  formatResetIn,
  normalizeQuotaPercent,
  relCompact,
  VENDOR_NAME,
} from "../../lib/format";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { refreshQuotas } from "../../state/hubActions";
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

const ZERO_AT = 5;
const LOW_AT = 20;

/** 只在所选 Agent 额度低于 20% 时露出的一行小字；数据由常驻的侧栏额度条拉取。 */
export function LowQuota(props: { provider: ProviderKind }) {
  const quota = providerQuota(useMesh((s) => s.quotas.find((q) => q.provider === props.provider)));
  const low = quota !== null && quota.remaining < LOW_AT;
  const now = useNow(low ? 30_000 : null);
  if (!low) return null;
  const tone = quota.remaining <= ZERO_AT ? styles.pctErr : styles.pctWarn;
  const meta = quotaMeta(quota, now);
  return (
    <span
      className={`${styles.lowQuota} ${tone}`}
      title={quotaTitle(VENDOR_NAME[props.provider], quota, now)}
    >
      {meta ? `${quota.remaining}% · ${meta}` : `${quota.remaining}%`}
    </span>
  );
}

/** 一个额度一行：名称 | 剩余条 | 百分比 | 重置倒计时，各家同列对齐。 */
function QuotaRow(props: { bucket: QuotaBucket; now: number }) {
  const { bucket: b, now } = props;
  const rem = normalizeQuotaPercent(b.remaining_percent);
  const tone = rem === null || rem > LOW_AT ? "" : rem <= ZERO_AT ? styles.pctErr : styles.pctWarn;
  return (
    <div className={styles.row}>
      <span className={styles.label} title={b.label}>
        {b.label}
      </span>
      {rem === null ? (
        <span className={styles.detail}>{b.detail ?? "暂不适用"}</span>
      ) : (
        <>
          <span className={styles.meterWrap}>
            <ProgressBar
              percent={rem}
              variant="thin"
              tone="remaining"
              warnAt={LOW_AT}
              errAt={ZERO_AT}
            />
          </span>
          <span className={`${styles.pct} ${tone}`}>
            {rem > 0 && isBurnPaceFast(b, now) ? (
              <span className={styles.paceWarn}>偏快</span>
            ) : null}
            {rem}%
          </span>
          <span className={styles.reset}>{formatResetIn(b.resets_at, now)}</span>
          {b.detail ? <span className={styles.detail}>{b.detail}</span> : null}
        </>
      )}
    </div>
  );
}

export function QuotaPopover() {
  const quotas = useMesh((s) => s.quotas);
  const { online, loading, reload } = useQuotaLoader({ onlyWhenEmpty: false });
  const now = useNow(30_000);
  const list = quotas
    .filter((q) => q.provider !== "mock" || quotas.length === 1)
    .sort((a, b) => MAIN_PROVIDERS.indexOf(a.provider) - MAIN_PROVIDERS.indexOf(b.provider));

  return (
    <section className={styles.wrap} aria-label="官方额度">
      <div className={styles.head}>
        <span className={styles.headTitle}>官方额度</span>
        <IconButton
          size="sm"
          title={loading ? "刷新中…" : "刷新"}
          disabled={!online || loading}
          onClick={() => void reload()}
        >
          <Icon name="refresh" size={13} spin={loading} />
        </IconButton>
      </div>
      {list.length === 0 ? (
        <div className={styles.empty}>
          {loading ? "正在读取各 Agent 官方额度…" : "暂无额度数据"}
        </div>
      ) : (
        list.map((q) => (
          <div key={q.provider}>
            <div className={styles.itemHead}>
              <VendorMark kind={q.provider} />
              <span className={styles.vendor}>{VENDOR_NAME[q.provider]}</span>
              {q.plan_label &&
              q.plan_label.trim().toLowerCase() !== VENDOR_NAME[q.provider].toLowerCase() ? (
                <span className={styles.plan}>{q.plan_label}</span>
              ) : null}
              {q.stale && q.logged_in ? (
                <span className={styles.staleHint}>
                  {q.checked_at ? `上次 ${clock(q.checked_at)}` : "上次同步"}
                </span>
              ) : null}
            </div>
            {q.buckets.length > 0 ? (
              q.buckets.map((b, idx) => (
                <QuotaRow key={`${b.id ?? b.label}:${idx}`} bucket={b} now={now} />
              ))
            ) : (
              <div className={styles.fallback}>{fallbackSummary(q)}</div>
            )}
          </div>
        ))
      )}
    </section>
  );
}

const MAIN_PROVIDERS: readonly ProviderKind[] = ["codex", "agy", "claude"];
const WEEK_DURATION_MINS = 10_080;
const FIVE_HOUR_DURATION_MINS = 300;
const MONTH_MIN_MINS = 28 * 1_440;
const MONTH_MAX_MINS = 31 * 1_440;
const WEEKLY_ID_RE = /(?:^|[_-])(?:7d|seven_day|weekly)(?:$|[_-])/i;
const WEEKLY_LABEL_RE = /(?:7\s*天|周额度|每周|weekly|\b7d\b)/i;
const FIVE_HOUR_ID_RE = /(?:^|[_-])(?:5h|five_hour)(?:$|[_-])/i;
const FIVE_HOUR_LABEL_RE = /(?:5\s*小时|five\s*hour|\b5h\b)/i;
const MONTHLY_ID_RE = /(?:^|[_-])monthly(?:$|[_-])/i;
const MONTHLY_LABEL_RE = /(?:本月|每月|月度|30\s*天|monthly)/i;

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

function quotaPeriod(b: QuotaBucket): string | null {
  const mins = b.window_duration_mins;
  if (typeof mins === "number" && Number.isFinite(mins) && mins > 0) {
    if (mins >= MONTH_MIN_MINS && mins <= MONTH_MAX_MINS) return "本月";
    if (mins >= 1_440 && mins % 1_440 === 0) return `${mins / 1_440}天`;
    if (mins >= 60 && mins % 60 === 0) return `${mins / 60}小时`;
    if (mins > 1_440) return `${Math.round(mins / 1_440)}天`;
    if (mins > 60) return `${Math.round(mins / 60)}小时`;
    return `${Math.round(mins)}分`;
  }
  if (isFiveHourBucket(b)) return "5小时";
  if (isWeeklyBucket(b)) return "7天";
  if ((b.id && MONTHLY_ID_RE.test(b.id)) || MONTHLY_LABEL_RE.test(b.label)) return "本月";
  return null;
}

/** 总览看 5 小时窗与 7 天窗；两者都没有的套餐（如纯月度）看其余窗口。 */
function pickStripBuckets(buckets: readonly QuotaBucket[]): readonly QuotaBucket[] {
  const known = buckets.filter((b) => b.remaining_percent !== null);
  const windows = known.filter((b) => isWeeklyBucket(b) || isFiveHourBucket(b));
  if (windows.length > 0) return windows;
  return known.filter((b) => b.id !== "monthly_spend");
}

export interface TightQuota {
  remaining: number;
  label: string;
  period: string | null;
  resetsAt: number | null;
}

/** 一家厂商显示的额度：同一池内取最紧的窗口；有总额度看总额度，只有互相独立的模型池时看剩余最多的一池。 */
function tightestQuota(buckets: readonly QuotaBucket[]): TightQuota | null {
  const byScope = new Map<string, TightQuota>();
  for (const b of pickStripBuckets(buckets)) {
    const remaining = normalizeQuotaPercent(b.remaining_percent);
    if (remaining === null) continue;
    const scope = b.scope ?? "global";
    const prev = byScope.get(scope);
    if (!prev || remaining < prev.remaining) {
      byScope.set(scope, {
        remaining,
        label: b.label,
        period: quotaPeriod(b),
        resetsAt: b.resets_at,
      });
    }
  }
  const pools = [...byScope.values()].sort((a, b) => b.remaining - a.remaining);
  return byScope.get("global") ?? pools[0] ?? null;
}

export function providerQuota(q: ProviderQuota | undefined): TightQuota | null {
  return q && (q.logged_in || q.stale) ? tightestQuota(q.buckets) : null;
}

/** 额度周期与刷新倒计时，如「7天 · 3d后」「5小时 · 2h后」；缺哪项就不写哪项。 */
export function quotaMeta(quota: TightQuota, now: number): string {
  const rel =
    quota.resetsAt !== null && quota.resetsAt > now ? relCompact(now, quota.resetsAt) : null;
  const reset = rel && rel !== "—" ? rel : null;
  if (quota.period && reset) return `${quota.period} · ${reset}后`;
  if (quota.period) return quota.period;
  if (reset) return `${reset}后刷新`;
  return "";
}

/** 悬停提示：厂商全称、额度项全称、剩余百分比与具体刷新时刻。 */
export function quotaTitle(vendor: string, quota: TightQuota, now: number): string {
  const base = `${vendor} ${quota.label}剩余 ${quota.remaining}%`;
  if (quota.resetsAt !== null && quota.resetsAt > now) {
    const at = dayLabel(quota.resetsAt, now);
    if (at !== "—") return `${base} · ${at} 刷新`;
  }
  return base;
}

/** 提炼三家主厂商（Codex / Antigravity / Claude）的额度。 */
export function summarizeQuotaStrip(quotas: readonly ProviderQuota[]) {
  const onlyMock = quotas.length === 1 && quotas[0]?.provider === "mock";
  const targets: readonly ProviderKind[] = onlyMock ? ["mock"] : MAIN_PROVIDERS;
  return targets.map((provider) => ({
    provider,
    quota: providerQuota(quotas.find((x) => x.provider === provider)),
    label: VENDOR_NAME[provider],
  }));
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
  const now = useNow(entries.some((e) => e.quota?.resetsAt != null) ? 30_000 : null);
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
              const quota = entry.quota;
              const meta = quota ? quotaMeta(quota, now) : "";
              const toneCls = !quota
                ? styles.pctMuted
                : quota.remaining <= ZERO_AT
                  ? styles.pctErr
                  : quota.remaining <= LOW_AT
                    ? styles.pctWarn
                    : "";
              return (
                <span
                  key={entry.provider}
                  className={styles.cell}
                  title={quota ? quotaTitle(entry.label, quota, now) : `${entry.label} 暂无额度`}
                >
                  <span className={styles.cellTop}>
                    <VendorMark kind={entry.provider} />
                    <span className={`${styles.stripPct} ${toneCls}`}>
                      {quota ? `${quota.remaining}%` : "—"}
                    </span>
                  </span>
                  <span className={styles.meterWrap}>
                    <ProgressBar
                      percent={quota?.remaining ?? 0}
                      variant="thin"
                      warnAt={LOW_AT}
                      tone="remaining"
                    />
                  </span>
                  {meta ? <span className={styles.cellMeta}>{meta}</span> : null}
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
            <QuotaPopover />
          </div>
        </Popover>
      ) : null}
    </div>
  );
});

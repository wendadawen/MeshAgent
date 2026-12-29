// 官方额度三厂商总览卡：主页并排展示 Codex / Antigravity / Claude 的周额度剩余百分比与迷你进度条，点击展开含 5 小时窗口的完整明细。

import { memo, useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { VendorMark } from "../../components/Icon";
import { ProgressBar } from "../../components/controls";
import { Popover, useNarrowSheet } from "../../components/overlays";
import { normalizeQuotaPercent, VENDOR_NAME } from "../../lib/format";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ProviderKind, ProviderQuota, QuotaBucket } from "../../state/types";
import { useDismiss } from "../hooks";
import { QuotaPopover } from "./QuotaPopover";
import { useQuotaLoader } from "./useQuotaLoader";
import styles from "./QuotaStrip.module.css";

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
  // 仅当账号本身无周额度（如纯月度套餐）时兜底展示长周期桶，绝不用 5 小时短期窗口或额外付费桶顶替。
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

/** 提炼三家主厂商（Codex / Antigravity / Claude）的周额度最小剩余百分比（排除 5 小时窗口）；无周额度或未登录仍占位保持三栏整齐。 */
export function summarizeQuotaStrip(quotas: readonly ProviderQuota[]): StripEntry[] {
  const onlyMock = quotas.length === 1 && quotas[0]?.provider === "mock";
  const targets: readonly ProviderKind[] = onlyMock ? ["mock"] : MAIN_PROVIDERS;
  const byProvider = new Map<ProviderKind, ProviderQuota>();
  for (const q of quotas) byProvider.set(q.provider, q);

  return targets.map((provider) => {
    const q = byProvider.get(provider);
    let minPct: number | null = null;
    if (q && (q.logged_in || q.stale)) {
      for (const b of pickStripBuckets(q.buckets)) {
        const pct = normalizeQuotaPercent(b.remaining_percent);
        if (pct === null) continue;
        if (minPct === null || pct < minPct) minPct = pct;
      }
    }
    return {
      provider,
      remaining: minPct,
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

export const QuotaStrip = memo(function QuotaStrip(props: { narrow?: boolean }) {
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
    <div
      ref={anchorRef}
      className={props.narrow ? `${styles.wrap} ${styles.wrapNarrow}` : styles.wrap}
    >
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
                      : styles.pct;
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
          placement={props.narrow ? "below-start" : "above-start"}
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

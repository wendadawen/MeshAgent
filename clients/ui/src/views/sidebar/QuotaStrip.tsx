// 官方额度三厂商总览卡：始终并排展示 Codex / Antigravity / Claude 剩余百分比与迷你进度条，点击展开完整明细。

import { memo, useCallback, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { ProgressBar } from "../../components/controls";
import { Popover } from "../../components/overlays";
import { VENDOR_NAME } from "../../state/format";
import { useMesh } from "../../state/store";
import type { ProviderKind, ProviderQuota } from "../../state/types";
import { QuotaPopover } from "../chat/QuotaPopover";
import { useQuotaLoader } from "../chat/useQuotaLoader";
import { useDismiss } from "../hooks";
import styles from "./QuotaStrip.module.css";

const MAIN_PROVIDERS: readonly ProviderKind[] = ["codex", "agy", "claude"];

const SHORT_NAME: Record<ProviderKind, string> = {
  codex: "Codex",
  agy: "Agy",
  claude: "Claude",
  mock: "Mock",
};

export interface StripEntry {
  provider: ProviderKind;
  remaining: number | null;
  label: string;
  shortLabel: string;
}

/** 提炼三家主厂商（Codex / Antigravity / Claude）的最小剩余额度；无快照或未登录的厂商仍占位保持三栏整齐。 */
export function summarizeQuotaStrip(quotas: readonly ProviderQuota[]): StripEntry[] {
  const onlyMock = quotas.length === 1 && quotas[0]?.provider === "mock";
  const targets: readonly ProviderKind[] = onlyMock ? ["mock"] : MAIN_PROVIDERS;
  const byProvider = new Map<ProviderKind, ProviderQuota>();
  for (const q of quotas) byProvider.set(q.provider, q);

  return targets.map((provider) => {
    const q = byProvider.get(provider);
    let minPct: number | null = null;
    if (q && (q.logged_in || q.stale)) {
      for (const b of q.buckets) {
        if (b.remaining_percent === null) continue;
        if (minPct === null || b.remaining_percent < minPct) minPct = b.remaining_percent;
      }
    }
    return {
      provider,
      remaining: minPct,
      label: VENDOR_NAME[provider],
      shortLabel: SHORT_NAME[provider],
    };
  });
}

export const QuotaStrip = memo(function QuotaStrip(props: { narrow?: boolean }) {
  const quotas = useMesh((s) => s.quotas);
  const currentProvider = useMesh((s) => {
    const active = s.sessions.find((x) => x.id === s.activeId);
    return active?.provider ?? s.providers.find((p) => p.available)?.kind ?? "codex";
  });
  const currentModel = useMesh((s) => {
    const active = s.sessions.find((x) => x.id === s.activeId);
    return active?.model ?? "";
  });
  const { online, loading, reload } = useQuotaLoader({ onlyWhenEmpty: true });
  const [open, setOpen] = useState(false);
  const anchorRef = useRef<HTMLDivElement>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss(anchorRef, open, close);

  const entries = useMemo(() => summarizeQuotaStrip(quotas), [quotas]);
  if (!online && quotas.length === 0) return null;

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
                      ? `${entry.label} 剩余 ${entry.remaining}%`
                      : `${entry.label} 暂无官方额度`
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
        <button
          type="button"
          className={styles.refreshBtn}
          disabled={!online || loading}
          title="刷新官方额度"
          aria-label="刷新官方额度"
          onClick={() => void reload()}
        >
          <Icon name="refresh" size={13} spin={loading} />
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
          <QuotaPopover
            currentProvider={currentProvider}
            currentModel={currentModel}
            onClose={close}
          />
        </Popover>
      ) : null}
    </div>
  );
});

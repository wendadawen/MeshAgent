// 侧栏底部官方额度速览条：常驻展示各已登录厂商剩余百分比，点击展开完整额度明细，不占对话区空间。

import { memo, useCallback, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Popover } from "../../components/overlays";
import { VENDOR_NAME } from "../../state/format";
import { useMesh } from "../../state/store";
import type { ProviderKind, ProviderQuota } from "../../state/types";
import { QuotaPopover } from "../chat/QuotaPopover";
import { useQuotaLoader } from "../chat/useQuotaLoader";
import { useDismiss } from "../hooks";
import styles from "./QuotaStrip.module.css";

const VENDOR_ORDER: Record<ProviderKind, number> = {
  codex: 0,
  agy: 1,
  claude: 2,
  mock: 3,
};

interface StripEntry {
  provider: ProviderKind;
  remaining: number | null;
  label: string;
}

/** 从各厂商官方额度快照提炼单行最小剩余百分比（跳过 mock 除非仅剩 mock）。 */
export function summarizeQuotaStrip(quotas: readonly ProviderQuota[]): StripEntry[] {
  const real = quotas.filter((q) => q.provider !== "mock" || quotas.length === 1);
  const items: StripEntry[] = [];
  for (const q of real) {
    if (!q.logged_in && !q.stale) continue;
    let minPct: number | null = null;
    for (const b of q.buckets) {
      if (b.remaining_percent === null) continue;
      if (minPct === null || b.remaining_percent < minPct) minPct = b.remaining_percent;
    }
    if (minPct === null && !q.logged_in) continue;
    items.push({
      provider: q.provider,
      remaining: minPct,
      label: VENDOR_NAME[q.provider],
    });
  }
  return items.sort((a, b) => VENDOR_ORDER[a.provider] - VENDOR_ORDER[b.provider]);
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
  const hasEntries = entries.length > 0;
  if (!online && !hasEntries) return null;

  return (
    <div
      ref={anchorRef}
      className={props.narrow ? `${styles.wrap} ${styles.wrapNarrow}` : styles.wrap}
    >
      <div className={styles.bar}>
        <button
          type="button"
          className={open ? `${styles.trigger} ${styles.triggerOn}` : styles.trigger}
          aria-expanded={open}
          title="查看各厂商官方剩余额度"
          onClick={() => setOpen((v) => !v)}
        >
          {hasEntries ? (
            <span className={styles.items}>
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
                    className={styles.pill}
                    title={
                      entry.remaining !== null
                        ? `${entry.label} 剩余 ${entry.remaining}%`
                        : `${entry.label} 暂无官方额度`
                    }
                  >
                    <VendorMark kind={entry.provider} />
                    <span className={toneCls}>
                      {entry.remaining !== null ? `${entry.remaining}%` : "—"}
                    </span>
                  </span>
                );
              })}
            </span>
          ) : (
            <span className={styles.placeholder}>
              <Icon name="spark" size={12} />
              <span>{loading ? "读取官方额度…" : "官方额度"}</span>
            </span>
          )}
        </button>
        <button
          type="button"
          className={styles.refreshBtn}
          disabled={!online || loading}
          title="刷新官方额度"
          aria-label="刷新官方额度"
          onClick={() => void reload()}
        >
          <Icon name="refresh" size={12} spin={loading} />
        </button>
      </div>
      {open ? (
        <Popover
          placement="above-start"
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

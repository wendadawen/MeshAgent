// 官方额度页面：仅展示各厂商官方实时额度（剩余百分比、官方余额、重置倒计时与不可用状态）。

import { VendorMark } from "../../components/Icon";
import { QuotaBuckets } from "../../components/QuotaBuckets";
import { Button, Tag } from "../../components/controls";
import { clock, formatResetIn, VENDOR_NAME } from "../../state/format";
import { useMesh } from "../../state/store";
import type { ProviderQuota } from "../../state/types";
import { isBurnPaceFast } from "../chat/QuotaPopover";
import { useQuotaLoader } from "../chat/useQuotaLoader";
import { useNow } from "../hooks";
import { Card, EmptyRow, Group, Value } from "./parts";
import styles from "./UsagePage.module.css";

function emptyHint(q: ProviderQuota): string {
  if (q.stale && !q.logged_in) {
    return q.checked_at ? `同步失败 · 上次同步 ${clock(q.checked_at)}` : "同步失败，稍后重试";
  }
  if (!q.logged_in) return "未登录";
  if (q.provider === "claude") return "首轮对话后同步";
  return "暂无官方额度";
}

export function UsagePage() {
  const quotas = useMesh((s) => s.quotas);
  const { online, loading, reload } = useQuotaLoader({ onlyWhenEmpty: false });
  const now = useNow(30_000);

  const list = quotas.filter((q) => q.provider !== "mock" || quotas.length === 1);

  return (
    <>
      <Group
        title="实时额度"
        extra={
          <Button size="xs" disabled={!online || loading} onClick={() => void reload()}>
            {loading ? "刷新中…" : "刷新"}
          </Button>
        }
      />
      {list.length === 0 ? (
        <Card>
          <EmptyRow>{loading ? "正在读取各 Agent 官方额度…" : "暂无额度数据"}</EmptyRow>
        </Card>
      ) : (
        <div className={styles.stack}>
          {list.map((q) => {
            const official = q.buckets;
            return (
              <div key={q.provider} className={styles.card}>
                <div className={styles.head}>
                  <VendorMark kind={q.provider} size="tile" />
                  <span className={styles.title}>
                    {VENDOR_NAME[q.provider]}
                    {q.plan_label ? <Tag>{q.plan_label}</Tag> : null}
                  </span>
                  <Value tone={q.logged_in ? "ok" : "off"}>
                    {q.stale && q.logged_in
                      ? q.checked_at
                        ? `上次同步 ${clock(q.checked_at)}`
                        : "上次同步"
                      : q.stale
                        ? "同步失败"
                        : q.logged_in
                          ? "已登录"
                          : "未登录"}
                  </Value>
                </div>
                {official.length > 0 ? (
                  <QuotaBuckets
                    variant="page"
                    zeroAt={0}
                    lowAt={20}
                    items={official.map((b, idx) => ({
                      key: b.id ?? `${b.label}-${idx}`,
                      label: b.label,
                      remainingPercent: b.remaining_percent,
                      resetText: formatResetIn(b.resets_at, now),
                      detail: b.detail ?? null,
                      paceWarn: isBurnPaceFast(b, now),
                    }))}
                  />
                ) : (
                  <div className={styles.note}>{emptyHint(q)}</div>
                )}
              </div>
            );
          })}
        </div>
      )}
    </>
  );
}

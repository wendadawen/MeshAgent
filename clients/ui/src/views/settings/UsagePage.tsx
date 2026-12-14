// 官方额度页面：仅展示各厂商官方实时额度（剩余百分比、官方余额、重置倒计时与不可用状态）。

import { useCallback, useEffect, useRef, useState } from "react";
import { VendorMark } from "../../components/Icon";
import { QuotaBuckets } from "../../components/QuotaBuckets";
import { Button, Tag } from "../../components/controls";
import { formatResetIn, VENDOR_NAME } from "../../state/format";
import { refreshQuotas } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import type { ProviderQuota } from "../../state/types";
import { useNow } from "../hooks";
import { Card, EmptyRow, Group, Value } from "./parts";
import styles from "./UsagePage.module.css";

function emptyHint(q: ProviderQuota): string {
  if (!q.logged_in) return "未登录";
  if (q.provider === "claude") return "首轮对话后同步";
  return "暂无官方额度";
}

export function UsagePage() {
  const quotas = useMesh((s) => s.quotas);
  const online = useMesh((s) => s.connection.state === "connected");
  const [loading, setLoading] = useState(false);
  const reqSeqRef = useRef(0);
  const now = useNow(30_000);

  const reload = useCallback(async () => {
    if (useMesh.getState().connection.state !== "connected") return;
    const seq = (reqSeqRef.current += 1);
    setLoading(true);
    try {
      await refreshQuotas();
    } finally {
      if (reqSeqRef.current === seq) setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (online) {
      void reload();
    } else {
      reqSeqRef.current += 1;
      setLoading(false);
    }
    return () => {
      reqSeqRef.current += 1;
    };
  }, [online, reload]);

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
                    {q.logged_in ? "已登录" : "未登录"}
                  </Value>
                </div>
                {official.length > 0 ? (
                  <QuotaBuckets
                    variant="page"
                    zeroAt={0}
                    lowAt={20}
                    items={official.map((b, idx) => ({
                      key: `${b.label}-${idx}`,
                      label: b.label,
                      remainingPercent: b.remaining_percent,
                      resetText: formatResetIn(b.resets_at, now),
                      detail: b.detail ?? null,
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

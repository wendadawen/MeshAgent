// 「用量与额度」主页面：实时官方剩余额度（进度条 + 重置倒计时）与 Hub 本机近 5 小时 / 近 7 天真实用量汇总。

import { useEffect, useRef, useState } from "react";
import { VendorMark } from "../../components/Icon";
import { Button, ProgressBar, Tag } from "../../components/controls";
import { selectSession } from "../../state/actions";
import {
  formatResetIn,
  formatUsd,
  quotaWindowLabel,
  tokens,
  VENDOR_NAME,
} from "../../state/format";
import { loadSessionUsageRanking, refreshQuotas } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import type { ProviderQuota, QuotaBucket, SessionUsageRank } from "../../state/types";
import { useNow } from "../hooks";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import styles from "./UsagePage.module.css";

function emptyHint(q: ProviderQuota): string {
  if (!q.logged_in) return "本机 CLI 尚未登录，登录后点击右上角刷新即可读取额度。";
  if (q.provider === "claude") {
    return "发送一轮 Claude 对话后将自动捕获官方 5 小时 / 7 天限额快照；下方实时累计本机 token 与费用。";
  }
  if (q.provider === "cursor") {
    return "未检测到本机 Cursor IDE 登录态或上游暂未返回账期额度；已展示官方套餐与本机统计。";
  }
  return "官方 CLI 暂未返回剩余百分比；下方展示本机真实用量统计。";
}

function pctClass(rem: number): string | undefined {
  if (rem <= 0) return styles.pctZero;
  if (rem <= 20) return styles.pctLow;
  return styles.pct;
}

function localDetail(b: QuotaBucket): string {
  if (b.turns === 0) return "0 轮";
  const cost = b.cost_usd_micros > 0 ? ` · ${formatUsd(b.cost_usd_micros)}` : "";
  if (!b.has_token_usage) return `${b.turns} 轮 · 未上报 Token${cost}`;
  const cache = b.cache_read_tokens > 0 ? `（含 ${tokens(b.cache_read_tokens)} 缓存）` : "";
  return `${b.turns} 轮 · ${tokens(b.input_tokens)} 入${cache} / ${tokens(b.output_tokens)} 出${cost}`;
}

export function UsagePage() {
  const quotas = useMesh((s) => s.quotas);
  const sessions = useMesh((s) => s.sessions);
  const online = useMesh((s) => s.connection.state === "connected");
  const [loading, setLoading] = useState(false);
  const [ranking, setRanking] = useState<SessionUsageRank[]>([]);
  const reqSeqRef = useRef(0);
  const now = useNow(30_000);

  const reload = async () => {
    if (!online) return;
    const seq = (reqSeqRef.current += 1);
    setLoading(true);
    try {
      const [, rankItems] = await Promise.all([refreshQuotas(), loadSessionUsageRanking(7, 15)]);
      if (reqSeqRef.current === seq) setRanking(rankItems);
    } finally {
      if (reqSeqRef.current === seq) setLoading(false);
    }
  };

  useEffect(() => {
    if (online) void reload();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [online]);

  const list = quotas.filter((q) => q.provider !== "mock" || quotas.length === 1);

  let totalCostMicros = 0;
  let totalTokens7d = 0;
  let totalTurns7d = 0;
  for (const q of list) {
    const b7 = q.buckets.find((b) => b.source === "local_stats" && b.window === "days7");
    if (!b7) continue;
    totalCostMicros += b7.cost_usd_micros;
    totalTokens7d += b7.input_tokens + b7.output_tokens;
    totalTurns7d += b7.turns;
  }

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
            const official = q.buckets.filter((b) => b.source === "official");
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
                  <div className={styles.buckets}>
                    {official.map((b) => {
                      const reset = formatResetIn(b.resets_at, now);
                      return (
                        <div key={b.label} className={styles.bucket}>
                          <div className={styles.bucketTop}>
                            <span className={styles.bucketName}>{b.label}</span>
                            <span className={styles.bucketMeta}>
                              {b.remaining_percent !== null ? (
                                <span className={pctClass(b.remaining_percent)}>
                                  剩余 {b.remaining_percent}%
                                </span>
                              ) : (
                                <span className={styles.reset}>暂不适用</span>
                              )}
                              {reset ? <span className={styles.reset}>{reset}</span> : null}
                            </span>
                          </div>
                          {b.remaining_percent !== null ? (
                            <ProgressBar
                              percent={b.remaining_percent}
                              variant="meter"
                              tone="remaining"
                              warnAt={20}
                            />
                          ) : null}
                          {b.detail ? <div className={styles.detail}>{b.detail}</div> : null}
                        </div>
                      );
                    })}
                  </div>
                ) : (
                  <div className={styles.note}>{emptyHint(q)}</div>
                )}
              </div>
            );
          })}
        </div>
      )}

      <Group title="本机近 7 天汇总" />
      <div className={styles.kpis}>
        <div className={styles.kpi}>
          <small>已上报费用</small>
          <b>{formatUsd(totalCostMicros)}</b>
          <span>{totalCostMicros > 0 ? "来自厂商账单上报" : "暂无费用上报"}</span>
        </div>
        <div className={styles.kpi}>
          <small>Tokens</small>
          <b>{totalTokens7d > 0 ? tokens(totalTokens7d) : "—"}</b>
          <span>{totalTurns7d > 0 ? `${totalTurns7d} 轮（入 + 出）` : "近 7 天无对话"}</span>
        </div>
        <div className={styles.kpi}>
          <small>会话</small>
          <b>{sessions.filter((x) => !x.side_of).length}</b>
          <span>当前 Hub</span>
        </div>
      </div>

      <Group title="按 Agent 本地统计" />
      <Card>
        {list.length === 0 ? (
          <EmptyRow>暂无本地统计</EmptyRow>
        ) : (
          list.map((q) => {
            const locals = q.buckets.filter((b) => b.source === "local_stats");
            return (
              <Row
                key={q.provider}
                icon={<VendorMark kind={q.provider} />}
                label={VENDOR_NAME[q.provider]}
                sub={
                  locals.length > 0
                    ? locals.map((b) => {
                        const title = b.window ? quotaWindowLabel(b.window) : b.label;
                        return (
                          <div key={b.window ?? b.label} className={styles.localLine}>
                            {title}：{localDetail(b)}
                          </div>
                        );
                      })
                    : "暂无统计"
                }
              />
            );
          })
        )}
      </Card>

      <Group title="会话用量排行（近 7 天）" />
      <Card>
        {ranking.length === 0 ? (
          <EmptyRow>{loading ? "正在加载会话排行…" : "近 7 天暂无会话用量记录"}</EmptyRow>
        ) : (
          ranking.map((item, idx) => {
            const totalTok = item.input_tokens + item.output_tokens;
            const summary = [
              `${item.turns} 轮`,
              totalTok > 0 ? `${tokens(totalTok)} tok` : null,
              item.cost_usd_micros > 0 ? formatUsd(item.cost_usd_micros) : null,
            ]
              .filter(Boolean)
              .join(" · ");
            return (
              <button
                key={item.session_id}
                type="button"
                className={styles.rankRow}
                onClick={() => selectSession(item.session_id)}
              >
                <span className={styles.rankIndex}>{idx + 1}</span>
                <VendorMark kind={item.provider} />
                <span className={styles.rankBody}>
                  <span className={styles.rankTitle}>{item.title || "未命名会话"}</span>
                  <span className={styles.rankSub}>
                    {item.model} · {summary}
                  </span>
                </span>
                <span className={styles.rankMetric}>
                  {item.cost_usd_micros > 0
                    ? formatUsd(item.cost_usd_micros)
                    : totalTok > 0
                      ? tokens(totalTok)
                      : `${item.turns} 轮`}
                </span>
              </button>
            );
          })
        )}
      </Card>
    </>
  );
}

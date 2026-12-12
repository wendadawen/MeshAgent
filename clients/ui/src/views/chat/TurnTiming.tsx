// 单轮性能摘要与可展开详情：紧凑展示 TTFT、TPOT、TPS、Token 与观测口径，不做仪表盘。

import { useState } from "react";
import { Icon } from "../../components/Icon";
import { formatTokRate, tokens } from "../../state/format";
import {
  calcTurnTiming,
  formatLatencyMs,
  formatTpot,
  formatTtft,
  type TpotMetric,
  type TpsMetric,
  type TtftMetric,
} from "../../state/timing";
import type { TurnEntry } from "../../state/types";
import styles from "./TurnTiming.module.css";

function ttftBadge(ttft: TtftMetric): { text: string; cls: string } {
  if (ttft.quality === "observed") {
    return {
      text: ttft.firstOutputKind === "think" ? "首思考 · 观测" : "首正文 · 观测",
      cls: styles.badgeObserved ?? "",
    };
  }
  if (ttft.quality === "estimated") {
    return { text: "估计", cls: styles.badgeEstimated ?? "" };
  }
  return { text: "未知", cls: styles.badgeUnknown ?? "" };
}

function qualityBadge(quality: TpotMetric["quality"] | TpsMetric["quality"]): {
  text: string;
  cls: string;
} {
  if (quality === "derived") return { text: "推算", cls: styles.badgeObserved ?? "" };
  if (quality === "estimated") return { text: "估算", cls: styles.badgeEstimated ?? "" };
  return { text: "未知", cls: styles.badgeUnknown ?? "" };
}

function formatUsageLine(turn: TurnEntry, totalEstTokens: number): string {
  const u = turn.usage;
  if (!u) {
    return totalEstTokens >= 1
      ? `Token 未上报 · 流式估算 ~${Math.round(totalEstTokens)} tok`
      : "Token 未上报";
  }
  const parts = [`输入 ${tokens(u.input_tokens)}`];
  if (u.cache_read_tokens > 0) parts.push(`缓存命中 ${tokens(u.cache_read_tokens)}`);
  if (u.cache_creation_tokens > 0) parts.push(`缓存写入 ${tokens(u.cache_creation_tokens)}`);
  parts.push(`输出 ${tokens(u.output_tokens)}`);
  return parts.join(" · ");
}

function formatDurationLine(
  turn: TurnEntry,
  durations: ReturnType<typeof calcTurnTiming>["durations"],
): string {
  const parts = [`执行 ${formatLatencyMs(durations.totalMs)}`];
  if (durations.toolExecMs > 0) {
    parts.push(`模型 ${formatLatencyMs(durations.llmMs)}`);
    parts.push(`工具 ${formatLatencyMs(durations.toolExecMs)} (${durations.toolCount} 次)`);
  }
  if (durations.streamMs > 0) {
    parts.push(`流式 ${formatLatencyMs(durations.streamMs)}`);
  }
  if (durations.waitMs > 0) {
    parts.push(`人工等待 ${formatLatencyMs(durations.waitMs)}`);
  }
  if (turn.state === "stopped") parts.push("已打断");
  return parts.join(" · ");
}

export function TurnTiming(props: { turn: TurnEntry }) {
  const { turn } = props;
  const [open, setOpen] = useState(false);
  const summary = calcTurnTiming(turn);
  const { ttft, tpot, tps, durations } = summary;
  const ttftText = formatTtft(ttft);
  const tpotText = formatTpot(tpot);
  const tpsText = tps.rate !== null ? formatTokRate(tps.rate, tps.quality === "estimated") : "未知";
  const ttftTag = ttftBadge(ttft);
  const tpotTag = qualityBadge(tpot.quality);
  const tpsTag = qualityBadge(tps.quality);

  const ttftDetail =
    ttft.firstTextMs !== null
      ? `首正文 ${ttft.firstTextEstimated ? "~" : ""}${formatLatencyMs(ttft.firstTextMs)} · ${ttft.note}`
      : ttft.note;
  const tpotDetail =
    tpot.tokensUsed !== null
      ? `流式 ${formatLatencyMs(tpot.streamMs)} / ${tpot.quality === "estimated" ? "~" : ""}${tpot.tokensUsed} tok · ${tpot.note}`
      : tpot.note;
  const tpsDetail =
    tps.quality === "derived"
      ? `按上报输出量与模型活跃耗时 ${formatLatencyMs(durations.llmMs)} 计算`
      : tps.quality === "estimated"
        ? `按有效流式区间 ${formatLatencyMs(durations.streamMs)} 与估算增量计算`
        : "缺少足够输出量或有效时长";

  return (
    <>
      <button
        type="button"
        className={`${styles.trigger} ${open ? styles.triggerOpen : ""}`}
        aria-expanded={open}
        aria-label={`性能明细：TTFT ${ttftText}，TPOT ${tpotText}`}
        onClick={() => setOpen((v) => !v)}
      >
        <span>
          TTFT {ttftText} · TPOT {tpotText}
        </span>
        <Icon name={open ? "chevD" : "chevR"} size={11} />
      </button>
      {open ? (
        <div className={styles.panel} role="region" aria-label="本轮性能详情">
          <div className={styles.rows}>
            <div className={styles.row}>
              <span className={styles.head}>
                <span className={styles.label}>TTFT</span>
                <span className={styles.val}>{ttftText}</span>
                <span className={`${styles.badge} ${ttftTag.cls}`}>{ttftTag.text}</span>
              </span>
              <span className={styles.note}>{ttftDetail}</span>
            </div>
            <div className={styles.row}>
              <span className={styles.head}>
                <span className={styles.label}>TPOT</span>
                <span className={styles.val}>{tpotText}</span>
                <span className={`${styles.badge} ${tpotTag.cls}`}>{tpotTag.text}</span>
              </span>
              <span className={styles.note}>{tpotDetail}</span>
            </div>
            <div className={styles.row}>
              <span className={styles.head}>
                <span className={styles.label}>TPS</span>
                <span className={styles.val}>{tpsText}</span>
                <span className={`${styles.badge} ${tpsTag.cls}`}>{tpsTag.text}</span>
              </span>
              <span className={styles.note}>{tpsDetail}</span>
            </div>
          </div>
          <div className={styles.meta}>
            <div>{formatUsageLine(turn, summary.totalEstTokens)}</div>
            <div>{formatDurationLine(turn, durations)}</div>
          </div>
          <div className={styles.scope}>
            口径：基于事件流时间戳与轮次汇总观测，非服务端实测；未上报逐次推理边界，不按思考切换或工具间隔拆分独立请求。
          </div>
        </div>
      ) : null}
    </>
  );
}
